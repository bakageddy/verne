//! The comparison views: the dump open against a baseline (an earlier dump of the same
//! application), as `verne diff` and Eclipse MAT's "Compare Snapshots" do.
//!
//! - Histogram difference: per class (or package, loader, superclass), both dumps' objects and
//!   bytes and current minus baseline; a name filter and "changed only".
//! - Dominator tree difference: the top of both dominator trees grouped by class and matched
//!   by class path, three levels deep, each expandable.
//! - Thread difference: threads matched by name, their retained sizes.
//!
//! Row actions act on the dump open (its class, or the object of a node that retains most).
//! Owned lists and their bounds: the histogram difference keeps one row per group of either
//! dump (the classes, tens of thousands at most); the dominator difference at most
//! [`DOM_LIMIT`] nodes per parent over [`DOM_DEPTH`] levels; the thread difference one row
//! per thread name.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{App, Entity, SharedString, Window};
use verne_engine::{
    DiffOptions, DiffSort, DomDiffOptions, HeapView, HistogramGrouping, Pattern, Presence,
    ThreadNames, classes_named, dominator_diff, histogram_diff, thread_diff, thread_name,
    thread_objects,
};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, signed_count, signed_size};
use crate::records::{Kids, Name, ObjCol, Rec, Records, Val};
use crate::ui::body::{AnyBody, DumpState};
use crate::ui::registry::Arg;
use crate::ui::style::Kind;
use crate::ui::views::Figure;
use crate::ui::views::summary::{Built, DiffAsk, DiffKind, open_diff};
use crate::ui::vtable::{ColumnSpec, Target};

/// Levels of the dominator difference listed.
pub(crate) const DOM_DEPTH: u32 = 3;
/// Nodes listed per parent, largest growth first.
pub(crate) const DOM_LIMIT: usize = 25;

/// The histogram difference's groupings, in the order of its switch.
pub(crate) const GROUPINGS: [&str; 4] = ["Classes", "Packages", "Class loaders", "Superclasses"];

fn grouping(mode: usize) -> HistogramGrouping {
    match mode {
        1 => HistogramGrouping::Package,
        2 => HistogramGrouping::ClassLoader,
        3 => HistogramGrouping::Superclass,
        _ => HistogramGrouping::Class,
    }
}

pub(crate) fn open_histogram_diff(
    s: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_diff(
        s,
        "Comparing the histograms",
        DiffKind::Histogram,
        &GROUPINGS,
        true,
        window,
        cx,
    )
}

pub(crate) fn open_dominator_diff(
    s: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_diff(
        s,
        "Comparing the dominator trees",
        DiffKind::Dominators,
        &[],
        false,
        window,
        cx,
    )
}

pub(crate) fn open_thread_diff(
    s: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_diff(
        s,
        "Comparing the threads",
        DiffKind::Threads,
        &[],
        false,
        window,
        cx,
    )
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The figures comparing one total.
fn totals(label: &str, base: u64, cur: u64, as_bytes: bool) -> Figure {
    let d = i64::try_from(cur).unwrap_or(i64::MAX) - i64::try_from(base).unwrap_or(i64::MAX);
    let (b, c, delta) = if as_bytes {
        (bytes(base), bytes(cur), signed_size(d))
    } else {
        (group_digits(base), group_digits(cur), signed_count(d))
    };
    Figure::new(label.to_owned(), delta, format!("{b} \u{2192} {c}"))
}

/// Both dumps' histograms, group by group.
#[allow(clippy::too_many_lines)] // the rows, the columns and the figures
pub(crate) fn build_histogram_diff(
    base: &Arc<Heap>,
    cur: &Arc<Heap>,
    ask: &DiffAsk,
) -> Result<Built, String> {
    let filter = if ask.filter.is_empty() {
        None
    } else {
        Some(Pattern::find(&ask.filter).map_err(|e| format!("Not a regular expression: {e}"))?)
    };
    let g = grouping(ask.mode);
    let bv = base.session.index().map_err(err)?;
    let cv = cur.session.index().map_err(err)?;
    {
        {
            let d = histogram_diff(
                &bv,
                &cv,
                &DiffOptions {
                    grouping: g,
                    sort: DiffSort::Shallow,
                    filter: filter.as_ref(),
                    retained: true,
                    changed_only: ask.changed_only,
                    ..DiffOptions::default()
                },
            )
            .map_err(err)?;
            let side = |s: Option<verne_engine::DiffSide>,
                        f: fn(&verne_engine::DiffSide) -> u64| {
                s.as_ref().map_or(0, f)
            };
            let recs = d
                .rows
                .iter()
                .map(|r| {
                    // Class rows act on the dump open's class of that name.
                    let target = (g == HistogramGrouping::Class && r.current.is_some())
                        .then(|| classes_named(&cv, r.label, false).first().copied())
                        .flatten()
                        .map(|c| Target {
                            object: c,
                            class: Some(c),
                        });
                    let mut vals = vec![
                        Val::Num(side(r.baseline, |s| s.objects)),
                        Val::Num(side(r.current, |s| s.objects)),
                        Val::Delta(r.objects_delta),
                        Val::Bytes(side(r.baseline, |s| s.shallow_bytes)),
                        Val::Bytes(side(r.current, |s| s.shallow_bytes)),
                        Val::DeltaBytes(r.shallow_delta),
                    ];
                    if d.retained {
                        vals.push(Val::MaybeDelta(r.retained_delta));
                    }
                    // New sorts above any growth, gone below any.
                    vals.push(match (r.baseline, r.shallow_growth_percent) {
                        (None, _) => Val::Ranked(Some(i128::MAX), "new".into()),
                        (_, _) if r.current.is_none() => {
                            Val::Ranked(Some(i128::MIN), "gone".into())
                        }
                        (_, Some(p)) => {
                            Val::Ranked(Some(growth_order(p)), format!("{p:+.1}%").into())
                        }
                        (_, None) => Val::Ranked(None, SharedString::default()),
                    });
                    let label: SharedString = if r.label.is_empty() {
                        "(no package)".into()
                    } else {
                        r.label.to_owned().into()
                    };
                    Rec::new(
                        Name::Text(label),
                        (g != HistogramGrouping::Package).then_some(Kind::Class),
                        vals,
                    )
                    .target(target)
                })
                .collect();
            let first = match g {
                HistogramGrouping::Package => "Package",
                HistogramGrouping::ClassLoader => "Class loader",
                HistogramGrouping::Superclass | HistogramGrouping::Class => "Class",
            };
            let mut cols = vec![
                ColumnSpec::name(first, 360.),
                ColumnSpec::number("Baseline objects", 130.),
                ColumnSpec::number("Objects", 120.),
                ColumnSpec::number("\u{394} objects", 120.),
                ColumnSpec::number("Baseline shallow", 140.),
                ColumnSpec::number("Shallow", 130.),
                ColumnSpec::number("\u{394} shallow", 130.),
            ];
            if d.retained {
                cols.push(ColumnSpec::number("\u{394} retained", 140.));
            }
            cols.push(ColumnSpec::number("Growth", 90.));
            let figures = vec![
                totals("Groups", d.baseline.groups, d.current.groups, false),
                totals("Objects", d.baseline.objects, d.current.objects, false),
                totals(
                    "Shallow",
                    d.baseline.shallow_bytes,
                    d.current.shallow_bytes,
                    true,
                ),
            ];
            let status = format!(
                "{} of {} groups{}{}, {} objects, largest growth in shallow bytes first",
                group_digits(d.rows.len() as u64),
                group_digits(d.groups),
                if ask.changed_only {
                    " that changed"
                } else {
                    ""
                },
                if filter.is_some() {
                    " matching the filter"
                } else {
                    ""
                },
                d.objects_counted
            );
            // The engine's order: largest growth in shallow bytes first.
            let records = Records::list(cur.clone(), cols, recs, 0).by(6, true);
            Ok(Built::new(records, status).figures(figures))
        }
    }
}

/// A growth in percent as the integer it sorts by (thousandths of a percent).
#[allow(clippy::cast_possible_truncation)] // a percent, far inside i64
fn growth_order(p: f64) -> i128 {
    i128::from((p * 1e3).round() as i64)
}

/// The top of both dominator trees by class path.
pub(crate) fn build_dominator_diff(
    base: &Arc<Heap>,
    cur: &Arc<Heap>,
    _: &DiffAsk,
) -> Result<Built, String> {
    let bv = base.session.index().map_err(err)?;
    let cv = cur.session.index().map_err(err)?;
    if bv.full.is_none() || cv.full.is_none() {
        return Err("Both dumps need their dominators: wait for them to be computed".into());
    }
    let bh = HeapView::from_view(&bv).map_err(err)?;
    let ch = HeapView::from_view(&cv).map_err(err)?;
    {
        {
            let d = dominator_diff(
                &bh,
                &ch,
                &DomDiffOptions {
                    depth: DOM_DEPTH,
                    limit: DOM_LIMIT,
                },
            );
            let mut kids: Vec<Vec<u32>> = vec![Vec::new(); d.nodes.len()];
            let mut top = Vec::new();
            for (i, n) in d.nodes.iter().enumerate() {
                let i = u32::try_from(i).unwrap_or(u32::MAX);
                match n
                    .parent
                    .and_then(|p| kids.get_mut(usize::try_from(p).ok()?))
                {
                    Some(k) => k.push(i),
                    None => top.push(i),
                }
            }
            let recs = d
                .nodes
                .iter()
                .zip(kids)
                .map(|(n, k)| {
                    let side =
                        |s: Option<verne_engine::DomSide>, f: fn(&verne_engine::DomSide) -> u64| {
                            s.as_ref().map_or(0, f)
                        };
                    let target = n.current.map(|s| target_of(&cv, s.largest));
                    let rec = Rec::new(
                        Name::Text(n.label.to_owned().into()),
                        Some(Kind::Class),
                        vec![
                            Val::Bytes(side(n.baseline, |s| s.retained_bytes)),
                            Val::Bytes(side(n.current, |s| s.retained_bytes)),
                            Val::DeltaBytes(n.retained_delta),
                            Val::Num(side(n.baseline, |s| s.objects)),
                            Val::Num(side(n.current, |s| s.objects)),
                            Val::Delta(n.objects_delta),
                        ],
                    )
                    .target(target);
                    if k.is_empty() {
                        rec
                    } else {
                        rec.kids(Kids::Recs(k.into()))
                    }
                })
                .collect();
            let cols = vec![
                ColumnSpec::name("Class path", 380.),
                ColumnSpec::number("Baseline retained", 150.),
                ColumnSpec::number("Retained", 140.),
                ColumnSpec::number("\u{394} retained", 140.),
                ColumnSpec::number("Baseline objects", 130.),
                ColumnSpec::number("Objects", 120.),
                ColumnSpec::number("\u{394} objects", 120.),
            ];
            let figures = vec![
                totals(
                    "Reachable",
                    d.baseline_reachable_bytes,
                    d.current_reachable_bytes,
                    true,
                ),
                totals(
                    "Top-level objects",
                    d.baseline_top_level,
                    d.current_top_level,
                    false,
                ),
            ];
            let status = format!(
                "The dominator trees grouped by class, {DOM_DEPTH} levels, at most {DOM_LIMIT} per parent, largest growth first"
            );
            let n = cols.len() - 1;
            // The engine's order: largest growth in retained bytes first.
            let records =
                Records::new(cur.clone(), cols, vec![ObjCol::Blank; n], recs, top, 0).by(3, true);
            Ok(Built::new(records, status).figures(figures))
        }
    }
}

/// Object `id` of the dump open as a row target.
fn target_of(v: &verne_index::HeapView<'_>, id: u32) -> Target {
    Target {
        object: id,
        class: v.class_of(id),
    }
}

/// The names of a dump's threads.
fn names(q: &verne_engine::Query<'_, '_>) -> Result<ThreadNames, String> {
    // With the full stage only (the thread roots' retained sizes).
    let h = q.heap.as_ref().ok_or("no dominators")?;
    ThreadNames::resolve(&thread_objects(h), |t| thread_name(&q.objects, t)).map_err(err)
}

/// Both dumps' threads matched by name.
pub(crate) fn build_thread_diff(
    base: &Arc<Heap>,
    cur: &Arc<Heap>,
    _: &DiffAsk,
) -> Result<Built, String> {
    let bn = base.with(names).map_err(err)??;
    let cn = cur.with(names).map_err(err)??;
    let bv = base.session.index().map_err(err)?;
    let cv = cur.session.index().map_err(err)?;
    let bh = HeapView::from_view(&bv).map_err(err)?;
    let ch = HeapView::from_view(&cv).map_err(err)?;
    {
        {
            let d = thread_diff(&bh, &bn, &ch, &cn);
            let recs = d
                .rows
                .iter()
                .map(|r| {
                    let side =
                        |s: Option<verne_engine::ThreadSide>,
                         f: fn(&verne_engine::ThreadSide) -> u64| {
                            s.as_ref().map_or(0, f)
                        };
                    let presence = match r.presence {
                        Presence::Both => "in both",
                        Presence::New => "new",
                        Presence::Gone => "gone",
                    };
                    Rec::new(
                        Name::Text(r.name.unwrap_or("(no name)").to_owned().into()),
                        Some(Kind::Thread),
                        vec![
                            Val::Text(presence.into()),
                            Val::Num(side(r.baseline, |s| s.threads)),
                            Val::Num(side(r.current, |s| s.threads)),
                            Val::Bytes(side(r.baseline, |s| s.retained_bytes)),
                            Val::Bytes(side(r.current, |s| s.retained_bytes)),
                            Val::DeltaBytes(r.retained_delta),
                        ],
                    )
                    .target(r.current.map(|s| target_of(&cv, s.largest)))
                })
                .collect();
            let cols = vec![
                ColumnSpec::name("Thread", 340.),
                ColumnSpec::text("Where", 90.),
                ColumnSpec::number("Baseline threads", 130.),
                ColumnSpec::number("Threads", 100.),
                ColumnSpec::number("Baseline retained", 150.),
                ColumnSpec::number("Retained", 130.),
                ColumnSpec::number("\u{394} retained", 140.),
            ];
            let figures = vec![
                totals("Threads", d.baseline_threads, d.current_threads, false),
                Figure::new("In both", group_digits(d.matched), "names"),
                Figure::new("New", group_digits(d.new), "names"),
                Figure::new("Gone", group_digits(d.gone), "names"),
            ];
            let status =
                "Threads matched by name, largest growth in retained size first".to_owned();
            // The engine's order: largest growth in retained bytes first.
            let records = Records::list(cur.clone(), cols, recs, 0).by(6, true);
            Ok(Built::new(records, status).figures(figures))
        }
    }
}

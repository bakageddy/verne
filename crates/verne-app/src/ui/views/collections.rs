//! The collections and arrays views (Eclipse MAT's collection queries): two summary views with
//! a mode switch each, over the whole heap or over one class's instances.
//!
//! - Collections: grouped by size, by fill ratio (with the bytes the empty slots take), and
//!   maps by collision ratio.
//! - Arrays: grouped by length and size, object arrays by fill ratio, and primitive arrays that
//!   hold one value throughout.
//!
//! Rows are buckets, bounded by the distinct sizes (or by `segments` ratio buckets), not by the
//! object count; a bucket lists no objects in this version.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{App, Entity, SharedString, Window};
use verne_engine::{
    CollectionCounts, CollectionScope, ObjectSet, Ratios, array_fill_ratio, arrays_by_size,
    collection_fill_ratio, collections_by_size, constant_arrays, map_collision_ratio,
};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits};
use crate::open::query_threads;
use crate::records::{Name, Rec, Records, Val};
use crate::ui::body::{AnyBody, DumpState};
use crate::ui::registry::Arg;
use crate::ui::views::Figure;
use crate::ui::views::summaries::members;
use crate::ui::views::summary::{Built, SummaryKind, open_modes};
use crate::ui::vtable::ColumnSpec;

/// Buckets per unit of a ratio (MAT's default).
pub(crate) const SEGMENTS: u32 = 5;

/// The collections view's modes, in order.
pub(crate) const COLLECTION_MODES: [&str; 3] = ["By size", "Fill ratio", "Map collisions"];
/// The arrays view's modes, in order.
pub(crate) const ARRAY_MODES: [&str; 3] = ["By size", "Fill ratio", "Constant values"];

pub(crate) fn open_collections(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_modes(
        s,
        arg,
        "Reading the collections",
        SummaryKind::Collections,
        &COLLECTION_MODES,
        cx,
    )
}

pub(crate) fn open_arrays(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_modes(
        s,
        arg,
        "Reading the arrays",
        SummaryKind::Arrays,
        &ARRAY_MODES,
        cx,
    )
}

/// A bucket's bound as MAT prints it (at most five decimals), `> upper` for the overflow.
pub(crate) fn bound(v: f64, upper: f64) -> String {
    if v.to_bits() == f64::MAX.to_bits() {
        return format!("> {upper}");
    }
    let t = format!("{v:.5}");
    t.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// What a set was made of, for the status line.
fn scope_words(heap: &Heap, arg: Arg, set: Option<&ObjectSet>) -> String {
    match (arg, set) {
        (Arg::Class(c), Some(s)) => format!(
            "the {} instances of {}",
            group_digits(s.len()),
            heap.class_name(c)
        ),
        (Arg::Object(_), Some(_)) => "one object".to_owned(),
        _ if heap.has_full() => "the reachable heap".to_owned(),
        _ => "every object (reachable or not, until the dominators are computed)".to_owned(),
    }
}

/// Runs `f` over the heap or over the set `arg` stands for.
fn over<T>(
    heap: &Arc<Heap>,
    arg: Arg,
    f: impl FnOnce(&verne_engine::Query<'_, '_>, CollectionScope<'_>) -> Result<T, String>,
) -> Result<(T, String), String> {
    heap.with(|q| {
        let set = match arg {
            Arg::None => None,
            a => Some(members(q.index, a)?),
        };
        let scope = set
            .as_ref()
            .map_or(CollectionScope::Heap, CollectionScope::Set);
        let words = scope_words(heap, arg, set.as_ref());
        f(q, scope).map(|t| (t, words))
    })
    .map_err(|e| e.to_string())?
}

fn counts_figures(c: &CollectionCounts) -> Vec<Figure> {
    vec![
        Figure::new("Collections read", group_digits(c.collections), ""),
        Figure::new(
            "Unknown layouts",
            group_digits(c.unknown_layout),
            "known classes this JDK's fields do not match",
        ),
        Figure::new("Skipped", group_digits(c.skipped), "no content to read"),
    ]
}

fn ratio_columns(title: &'static str, wasted: bool) -> Vec<ColumnSpec> {
    let mut cols = vec![
        ColumnSpec::text(title, 160.).flexible(),
        ColumnSpec::number("Objects", 130.),
        ColumnSpec::number("Shallow bytes", 160.),
    ];
    if wasted {
        cols.push(ColumnSpec::number("Wasted bytes", 160.));
    }
    cols.push(ColumnSpec::share("% of shallow", 160.));
    cols
}

/// One row per bucket, in ascending bound (the engine's order).
fn ratio_records(heap: &Arc<Heap>, r: &Ratios, title: &'static str, wasted: bool) -> Records {
    let total: u64 = r.rows.iter().map(|x| x.shallow_bytes).sum();
    let recs = r
        .rows
        .iter()
        .map(|x| {
            let mut vals = vec![Val::Num(x.objects), Val::Bytes(x.shallow_bytes)];
            if wasted {
                vals.push(Val::Bytes(x.wasted_bytes.unwrap_or(0)));
            }
            vals.push(Val::Share(x.shallow_bytes));
            Rec::new(Name::Text(bound(x.upper, r.upper_bound).into()), None, vals)
                .order(ratio_order(x.upper))
        })
        .collect();
    Records::list(heap.clone(), ratio_columns(title, wasted), recs, total).by(0, false)
}

/// A bucket's bound as the integer its name column sorts by (millionths).
#[allow(clippy::cast_possible_truncation)] // bounds are ratios, far inside i64
fn ratio_order(upper: f64) -> i128 {
    i128::from((upper * 1e6).round() as i64)
}

fn wasted_sum(r: &Ratios) -> u64 {
    r.rows.iter().filter_map(|x| x.wasted_bytes).sum()
}

/// The collections view: mode 0 by size, 1 by fill ratio, 2 maps by collision ratio.
pub(crate) fn build_collections(heap: &Arc<Heap>, arg: Arg, mode: usize) -> Result<Built, String> {
    let threads = query_threads();
    match mode {
        0 => {
            let (r, words) = over(heap, arg, |q, scope| {
                collections_by_size(&q.objects, scope, threads).map_err(|e| e.to_string())
            })?;
            let total: u64 = r.rows.iter().map(|x| x.shallow_bytes).sum();
            let recs = r
                .rows
                .iter()
                .map(|x| {
                    Rec::new(
                        Name::Text(SharedString::from(x.size.to_string())),
                        None,
                        vec![
                            Val::Num(x.objects),
                            Val::Bytes(x.shallow_bytes),
                            Val::Share(x.shallow_bytes),
                        ],
                    )
                    .order(i128::from(x.size))
                })
                .collect();
            let cols = vec![
                ColumnSpec::text("Size (elements or entries)", 200.).flexible(),
                ColumnSpec::number("Objects", 130.),
                ColumnSpec::number("Shallow bytes", 160.),
                ColumnSpec::share("% of shallow", 160.),
            ];
            let mut figures = counts_figures(&r.counts);
            figures.insert(
                1,
                Figure::new(
                    "Empty",
                    group_digits(r.empty_objects),
                    format!("{} shallow", bytes(r.empty_shallow_bytes)),
                ),
            );
            let status = format!(
                "{} sizes of the collections of {words}, most shallow bytes first",
                group_digits(r.rows.len() as u64)
            );
            let records = Records::list(heap.clone(), cols, recs, total).by(2, true);
            Ok(Built::new(records, status).figures(figures))
        }
        1 => {
            let (r, words) = over(heap, arg, |q, scope| {
                collection_fill_ratio(&q.objects, scope, SEGMENTS, threads)
                    .map_err(|e| e.to_string())
            })?;
            let mut figures = counts_figures(&r.counts);
            figures.insert(
                1,
                Figure::new("Wasted", bytes(wasted_sum(&r)), "capacity no element uses"),
            );
            let status = format!(
                "Fill ratio (size against capacity) of {} collections of {words}, in buckets of 1/{SEGMENTS} up to {}",
                group_digits(r.bucketed),
                r.upper_bound
            );
            Ok(
                Built::new(ratio_records(heap, &r, "Fill ratio up to", true), status)
                    .figures(figures),
            )
        }
        _ => {
            let (r, words) = over(heap, arg, |q, scope| {
                map_collision_ratio(&q.objects, scope, SEGMENTS, threads).map_err(|e| e.to_string())
            })?;
            let mut figures = counts_figures(&r.counts);
            figures.insert(1, Figure::new("Maps", group_digits(r.bucketed), "bucketed"));
            let status = format!(
                "Share of entries of {} maps of {words} that collide in their bucket, in buckets of 1/{SEGMENTS}",
                group_digits(r.bucketed)
            );
            Ok(Built::new(
                ratio_records(heap, &r, "Collision ratio up to", false),
                status,
            )
            .figures(figures))
        }
    }
}

/// The arrays view: mode 0 by length and size, 1 object arrays by fill ratio, 2 primitive
/// arrays with one value throughout.
#[allow(clippy::too_many_lines)] // one arm per mode, in the order of the switch
pub(crate) fn build_arrays(heap: &Arc<Heap>, arg: Arg, mode: usize) -> Result<Built, String> {
    let threads = query_threads();
    match mode {
        0 => {
            let (r, words) = over(heap, arg, |q, scope| {
                arrays_by_size(&q.objects, scope, threads).map_err(|e| e.to_string())
            })?;
            let total: u64 = r.rows.iter().map(|x| x.shallow_bytes).sum();
            let recs = r
                .rows
                .iter()
                .map(|x| {
                    Rec::new(
                        Name::Text(SharedString::from(group_digits(x.length))),
                        None,
                        vec![
                            Val::Bytes(x.instance_bytes),
                            Val::Num(x.objects),
                            Val::Bytes(x.shallow_bytes),
                            Val::Share(x.shallow_bytes),
                        ],
                    )
                    .order(i128::from(x.length))
                })
                .collect();
            let cols = vec![
                ColumnSpec::text("Length", 160.).flexible(),
                ColumnSpec::number("Bytes of one", 130.),
                ColumnSpec::number("Objects", 130.),
                ColumnSpec::number("Shallow bytes", 160.),
                ColumnSpec::share("% of shallow", 160.),
            ];
            let figures = vec![
                Figure::new("Arrays read", group_digits(r.counts.arrays), ""),
                Figure::new(
                    "Groups",
                    group_digits(r.rows.len() as u64),
                    "by length and size",
                ),
                Figure::new("Shallow", bytes(total), ""),
                Figure::new(
                    "Without elements",
                    group_digits(r.counts.without_data),
                    "primitive arrays written without their data",
                ),
            ];
            let status = format!("Arrays of {words} by length and size, most shallow bytes first");
            let records = Records::list(heap.clone(), cols, recs, total).by(3, true);
            Ok(Built::new(records, status).figures(figures))
        }
        1 => {
            let (r, words) = over(heap, arg, |q, scope| {
                array_fill_ratio(&q.objects, scope, SEGMENTS, threads).map_err(|e| e.to_string())
            })?;
            let figures = vec![
                Figure::new("Object arrays", group_digits(r.counts.collections), ""),
                Figure::new("Wasted", bytes(wasted_sum(&r)), "slots holding null"),
            ];
            let status = format!(
                "Fill ratio (non-null slots against length) of the object arrays of {words}, in buckets of 1/{SEGMENTS}"
            );
            Ok(
                Built::new(ratio_records(heap, &r, "Fill ratio up to", true), status)
                    .figures(figures),
            )
        }
        _ => {
            let (r, words) = over(heap, arg, |q, scope| {
                constant_arrays(&q.objects, scope, threads).map_err(|e| e.to_string())
            })?;
            let total: u64 = r.rows.iter().map(|x| x.shallow_bytes).sum();
            let recs = r
                .rows
                .iter()
                .map(|x| {
                    Rec::new(
                        Name::Text(SharedString::from(x.element)),
                        None,
                        vec![
                            Val::Num(x.length),
                            Val::Text(crate::inspector::primitive_text(x.value).into()),
                            Val::Num(x.objects),
                            Val::Bytes(x.shallow_bytes),
                            Val::Share(x.shallow_bytes),
                        ],
                    )
                })
                .collect();
            let cols = vec![
                ColumnSpec::text("Element type", 140.).flexible(),
                ColumnSpec::number("Length", 110.),
                ColumnSpec::mono("Value", 160.),
                ColumnSpec::number("Objects", 120.),
                ColumnSpec::number("Shallow bytes", 150.),
                ColumnSpec::share("% of shallow", 150.),
            ];
            let figures = vec![
                Figure::new("Primitive arrays", group_digits(r.counts.arrays), ""),
                Figure::new(
                    "Looked at",
                    group_digits(r.candidates),
                    "more than one element",
                ),
                Figure::new(
                    "Constant",
                    group_digits(r.rows.iter().map(|x| x.objects).sum()),
                    format!("{} shallow", bytes(total)),
                ),
                Figure::new(
                    "Without elements",
                    group_digits(r.counts.without_data),
                    "written without their data",
                ),
            ];
            let status = format!(
                "Primitive arrays of {words} whose elements all hold one value, most shallow bytes first"
            );
            let records = Records::list(heap.clone(), cols, recs, total).by(4, true);
            Ok(Built::new(records, status).figures(figures))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bound;

    #[test]
    fn bounds_print_as_mat_does() {
        assert_eq!(bound(0.399_999_999_999_999_9, 1.0), "0.4");
        assert_eq!(bound(0.0, 1.0), "0");
        assert_eq!(bound(1.0, 1.0), "1");
        assert_eq!(bound(f64::MAX, 5.0), "> 5");
    }
}

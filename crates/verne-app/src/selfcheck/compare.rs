//! The comparison views, when the run names a baseline (`VERNE_APP_SELFCHECK_BASELINE`, the
//! earlier dump of a pair): the baseline is opened as a user would from the menu, the
//! comparison group appears in the sidebar, and each comparison view is opened, scrolled,
//! sorted and its rows counted against the engine's own difference; closing the baseline
//! takes the group and its tabs away.

use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::{Context, Entity, Window};
use serde_json::json;
use verne_engine::{
    DiffOptions, DiffSort, DomDiffOptions, HeapView, dominator_diff, histogram_diff,
};

use super::{Phase, SelfCheck, round3};
use crate::ui::body::AnyTable as _;
use crate::ui::main_view::MainView;
use crate::ui::registry::{self, Arg, Group, ViewKind};
use crate::ui::shell::Shell;
use crate::ui::views::compare::{DOM_DEPTH, DOM_LIMIT};
use crate::ui::views::summary::SummaryView;

/// The baseline dump of the run.
pub(super) const BASELINE_ENV: &str = "VERNE_APP_SELFCHECK_BASELINE";

pub(super) fn baseline() -> Option<PathBuf> {
    std::env::var_os(BASELINE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

const VIEWS: [ViewKind; 3] = [
    ViewKind::HistogramDiff,
    ViewKind::DominatorDiff,
    ViewKind::ThreadDiff,
];

#[derive(Default)]
pub(super) struct State {
    step: u32,
    view: usize,
    since: u64,
    asked: Option<Instant>,
    times: Vec<(String, f64)>,
}

impl SelfCheck {
    fn cs_step(&mut self, step: u32) {
        self.cs.step = step;
        self.cs.since = self.n;
        // Each step's wait is timed from its start.
        self.phase_start = Instant::now();
    }

    /// The engine's row count for comparison view `kind` (the rows the view lists).
    fn cs_want(m: &Entity<MainView>, kind: ViewKind, cx: &gpui_kit::App) -> Result<u64, String> {
        let cur = m.read(cx).heap(cx);
        let base = m
            .read(cx)
            .state
            .read(cx)
            .baseline
            .clone()
            .ok_or("no baseline")?;
        let e = |e: &dyn std::fmt::Display| e.to_string();
        let bv = base.session.index().map_err(|x| e(&x))?;
        let cv = cur.session.index().map_err(|x| e(&x))?;
        Ok(match kind {
            ViewKind::HistogramDiff => histogram_diff(
                &bv,
                &cv,
                &DiffOptions {
                    sort: DiffSort::Shallow,
                    retained: true,
                    changed_only: true,
                    ..DiffOptions::default()
                },
            )
            .map_err(|x| e(&x))?
            .rows
            .len() as u64,
            ViewKind::DominatorDiff => {
                let bh = HeapView::from_view(&bv).map_err(|x| e(&x))?;
                let ch = HeapView::from_view(&cv).map_err(|x| e(&x))?;
                let d = dominator_diff(
                    &bh,
                    &ch,
                    &DomDiffOptions {
                        depth: DOM_DEPTH,
                        limit: DOM_LIMIT,
                    },
                );
                d.nodes.len() as u64
            }
            _ => {
                let bh = HeapView::from_view(&bv).map_err(|x| e(&x))?;
                let ch = HeapView::from_view(&cv).map_err(|x| e(&x))?;
                let names = |h: &crate::adapter::Heap| {
                    h.with(|q| {
                        let hv = q.heap.as_ref()?;
                        verne_engine::ThreadNames::resolve(&verne_engine::thread_objects(hv), |t| {
                            verne_engine::thread_name(&q.objects, t)
                        })
                        .ok()
                    })
                    .ok()
                    .flatten()
                };
                let (bn, cn) = (names(&base).ok_or("names")?, names(&cur).ok_or("names")?);
                verne_engine::thread_diff(&bh, &bn, &ch, &cn).rows.len() as u64
            }
        })
    }

    /// One step of the comparison checks.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn compare(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(path) = baseline() else {
            self.next(Phase::HistGroups);
            return;
        };
        match self.cs.step {
            0 => {
                let before = m.read(cx).comparing(cx);
                let listed = registry::sidebar(false).any(|s| s.group == Some(Group::Comparison));
                self.check(
                    "compare_views_hidden_without_a_baseline",
                    !before && !listed,
                    String::new(),
                );
                self.cs.asked = Some(Instant::now());
                m.update(cx, |v, cx| v.open_baseline(path, window, cx));
                self.cs_step(1);
            }
            1 => {
                let (ready, error) = m
                    .read(cx)
                    .baseline
                    .as_ref()
                    .map_or((false, None), |b| (b.ready, b.error.clone()));
                if let Some(e) = error {
                    self.check("compare_baseline_opens", false, e.to_string());
                    self.next(Phase::HistGroups);
                    return;
                }
                if !ready {
                    if self.timed_out("compare_baseline_opens") {
                        self.next(Phase::HistGroups);
                    }
                    return;
                }
                let ms = self
                    .cs
                    .asked
                    .map_or(0.0, |a| round3(a.elapsed().as_secs_f64() * 1e3));
                self.field("compare_baseline_open_ms", json!(ms));
                let listed = registry::sidebar(m.read(cx).comparing(cx))
                    .filter(|s| s.group == Some(Group::Comparison))
                    .count();
                self.check(
                    "compare_baseline_opens_and_lists_the_comparison_views",
                    listed == VIEWS.len(),
                    format!("{listed} views listed, opened in {ms} ms"),
                );
                self.cs_step(2);
            }
            2 => {
                let Some(&kind) = VIEWS.get(self.cs.view) else {
                    self.cs_step(6);
                    return;
                };
                self.cs.asked = Some(Instant::now());
                m.update(cx, |v, cx| {
                    v.open_view(kind, Arg::None, window, cx);
                });
                self.cs_step(3);
            }
            3 => {
                let kind = VIEWS[self.cs.view];
                let label = format!("{kind:?}").to_lowercase();
                let view = m.read(cx).body_for::<SummaryView>(kind, Arg::None);
                let table = view.and_then(|v| v.read(cx).table_entity().cloned());
                let Some(t) = table else {
                    if self.timed_out(&format!("compare_{label}_shows_rows")) {
                        self.cs.view += 1;
                        self.cs_step(2);
                    }
                    return;
                };
                let ms = self
                    .cs
                    .asked
                    .map_or(0.0, |a| round3(a.elapsed().as_secs_f64() * 1e3));
                self.cs.times.push((label.clone(), ms));
                let rows = t.read(cx).model.source().len() as u64;
                let want = Self::cs_want(m, kind, cx);
                self.check(
                    &format!("compare_{label}_matches_the_engine"),
                    want.as_ref().is_ok_and(|w| *w == rows),
                    format!("{rows} rows in {ms} ms; engine {want:?}"),
                );
                t.set_fraction(1.0, cx);
                let cols = t.columns(cx);
                t.header_click(cols.saturating_sub(2), cx);
                self.cs_step(4);
            }
            4 if self.n < self.cs.since + 3 => {}
            4 => {
                let kind = VIEWS[self.cs.view];
                let label = format!("{kind:?}").to_lowercase();
                let t = m.read(cx).table_of(kind, cx);
                let sorted = t.as_ref().and_then(|t| t.sort(cx));
                self.check(
                    &format!("compare_{label}_scrolls_and_sorts"),
                    sorted.is_some(),
                    format!("sort {sorted:?}"),
                );
                if kind == ViewKind::DominatorDiff {
                    self.cs_step(5);
                    return;
                }
                self.cs.view += 1;
                self.cs_step(2);
            }
            // A dominator node expands to its class path's next level (over a few frames).
            5 => {
                let t = m.read(cx).table_of(ViewKind::DominatorDiff, cx);
                let before = t.as_ref().map_or(0, |t| t.count(cx));
                let expanded = t.as_ref().is_some_and(|t| t.expand_first(cx));
                if expanded || before == 0 || self.timed_out("compare_dominatordiff_expands_a_node")
                {
                    let after = t.as_ref().map_or(0, |t| t.count(cx));
                    self.check(
                        "compare_dominatordiff_expands_a_node",
                        expanded || before == 0,
                        format!("{after} rows shown"),
                    );
                    self.cs.view += 1;
                    self.cs_step(2);
                }
            }
            6 => {
                m.update(cx, |v, cx| v.close_baseline(window, cx));
                let mv = m.read(cx);
                let tabs = mv
                    .tabs
                    .iter()
                    .filter(|t| registry::spec(t.kind).group == Some(Group::Comparison))
                    .count();
                self.check(
                    "compare_closing_the_baseline_removes_its_views",
                    tabs == 0 && !mv.comparing(cx) && mv.baseline.is_none(),
                    format!("{tabs} comparison tabs left"),
                );
                let times = json!(
                    self.cs
                        .times
                        .iter()
                        .map(|(k, v)| json!([k, v]))
                        .collect::<Vec<_>>()
                );
                self.field("compare_views_ms", times);
                self.cs = State::default();
                self.next(Phase::HistGroups);
            }
            _ => {}
        }
    }
}

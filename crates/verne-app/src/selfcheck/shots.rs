//! `verne-app --shots <fixture>`: a scripted tour of every view and state, for screenshots
//! (`just app-shots`, fixture g1 only). At each stop the app prints
//! `SHOT <name> <x> <y> <w> <h>` (the window's area on the screen, in pixels) and waits for a
//! line on stdin, which the capturing script sends once it has the image; then the other theme,
//! then the next stop. With `--theme <id>` every stop is captured once, in that theme. Nothing
//! is timed by sleeping. The run ends with the usual JSON object.

use std::sync::atomic::{AtomicUsize, Ordering};

use gpui_kit::{App, Context, Window};

use super::{Phase, SelfCheck};
use super::{TAB_DOMINATORS, TAB_HISTOGRAM, TAB_LEAKS, TAB_OVERVIEW, TAB_THREADS};
use crate::out;
use crate::platform::Scripted;
use crate::ui::main_view::MainView;
use crate::ui::registry::{Arg, Group, Takes, VIEWS, ViewKind, spec};
use crate::ui::views::overview::{OverviewView, Section};
use crate::ui::views::strings::FindView;
use crate::ui::views::summary::SummaryView;

use crate::ui::object_panel::PanelTab;
use crate::ui::shell::{Screen, Shell};
use crate::ui::style::{self, Choice};

/// Lines read from stdin: one per capture done.
static ACKS: AtomicUsize = AtomicUsize::new(0);

/// Reads the capturing script's acknowledgements.
pub(super) fn listen() {
    let _ = std::thread::Builder::new()
        .name("shots-stdin".into())
        .spawn(|| {
            let mut line = String::new();
            while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
                ACKS.fetch_add(1, Ordering::AcqRel);
                line.clear();
            }
        });
}

/// The fixed stops, in order; the registry's other views follow "leak-report".
const STOPS: [&str; 22] = [
    "start",
    "indexing",
    "graph-stage-histogram",
    "graph-stage-dominator-tree-waiting",
    "overview",
    "overview-narrow",
    "overview-section-open",
    "histogram",
    "histogram-by-package",
    "dominator-tree",
    "instances",
    "panel-outgoing",
    "panel-incoming",
    "panel-paths",
    "panel-paths-with-weak",
    "panel-fields",
    "threads",
    "leak-report",
    "wide-histogram",
    "wide-dominator-tree",
    "start-with-recents",
    "error-unreadable",
];

/// Stops after the registry's views: a search's results, a collection's contents.
const MORE: [&str; 3] = [
    "find-strings-results",
    "collections-map-collisions",
    "panel-contents",
];

/// Stops of the SQL view after its empty one: a result (sorted, with nulls), an error.
#[cfg(feature = "sql")]
const SQL_STOPS: [&str; 2] = ["sql-result", "sql-error"];

/// A result with an id column, nulls and a sort, over the fixture's classes.
#[cfg(feature = "sql")]
const SQL_RESULT: &str = "SELECT c.id, c.name, c.superclass_id, count(o.id) AS objects,\n       sum(o.shallow_size) AS bytes\nFROM classes c LEFT JOIN objects o ON o.class_id = c.id\nGROUP BY c.id, c.name, c.superclass_id\nORDER BY bytes DESC NULLS LAST";

/// Stops with the run's baseline open (`VERNE_APP_SELFCHECK_BASELINE`, the pair's g1).
const COMPARE: [&str; 4] = [
    "compare-histogram",
    "compare-histogram-by-package",
    "compare-dominator-tree",
    "compare-threads",
];

/// The wide window size of the "wide-" stops (the usual one is 1280 x 820).
const WIDE: (f32, f32) = (1560., 960.);

/// The views the fixed stops show; every other view of the registry gets a stop of its own.
const SHOWN: [ViewKind; 6] = [
    ViewKind::Overview,
    ViewKind::Histogram,
    ViewKind::Dominators,
    ViewKind::Instances,
    ViewKind::Threads,
    ViewKind::LeakReport,
];

/// A stop of the tour: a fixed one, or a registry view opened (for the histogram's largest
/// class when it takes an argument) with its first row expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Fixed(&'static str),
    View(ViewKind),
}

/// Every stop, in order.
fn stops() -> Vec<Stop> {
    let mut v = Vec::with_capacity(STOPS.len() + VIEWS.len());
    for s in STOPS {
        v.push(Stop::Fixed(s));
        if s == "leak-report" {
            // The comparison views have stops of their own, with a baseline open.
            v.extend(
                VIEWS
                    .iter()
                    .filter(|x| !SHOWN.contains(&x.kind) && x.group != Some(Group::Comparison))
                    .map(|x| Stop::View(x.kind)),
            );
            v.extend(MORE.map(Stop::Fixed));
            #[cfg(feature = "sql")]
            v.extend(SQL_STOPS.map(Stop::Fixed));
            if super::compare::baseline().is_some() {
                v.extend(COMPARE.map(Stop::Fixed));
            }
        }
    }
    v
}

impl Stop {
    fn name(self) -> String {
        match self {
            Self::Fixed(s) => s.to_owned(),
            Self::View(k) => spec(k).title.to_ascii_lowercase().replace(' ', "-"),
        }
    }
}

/// Frames a stop is drawn before it is captured (rows formatted in the background land).
const SETTLE_FRAMES: u64 = 6;

#[derive(Debug, Default)]
pub(super) struct Tour {
    stop: usize,
    /// 0 set up, 1 wait ready, 2 settle, 3 wait ack (first theme), 4 settle, 5 wait ack.
    sub: u8,
    since: u64,
    printed: usize,
    entered: bool,
}

fn main_view(shell: &Shell) -> Option<gpui_kit::Entity<MainView>> {
    match &shell.screen {
        Screen::Ready(v) => Some(v.clone()),
        _ => None,
    }
}

/// The theme every stop is captured in, when the tour was given one.
fn shots_theme(cx: &App) -> Option<Choice> {
    cx.try_global::<Scripted>().and_then(|s| s.shots_theme)
}

/// Switches between the app's own dark and light themes.
fn flip(window: &Window, cx: &mut App) {
    let other = if style::pal(cx).dark {
        style::VERNE_LIGHT
    } else {
        style::VERNE_DARK
    };
    style::apply_theme(Choice::Named(other), window.appearance(), cx);
}

fn gates(
    cx: &App,
) -> (
    Option<std::sync::Arc<crate::open::Gate>>,
    Option<std::sync::Arc<crate::open::Gate>>,
) {
    cx.try_global::<Scripted>()
        .map_or((None, None), |s| (s.hold_graph.clone(), s.gate.clone()))
}

impl SelfCheck {
    /// One frame of the tour.
    #[allow(clippy::too_many_lines)] // one arm per stop
    pub(super) fn tour(&mut self, shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
        let all = stops();
        let single = shots_theme(cx).is_some();
        let Some(&stop) = all.get(self.tour.stop) else {
            self.check(
                "shots_taken",
                self.tour.printed == if single { 1 } else { 2 } * all.len(),
                format!("{}", self.tour.printed),
            );
            self.next(Phase::Done);
            return;
        };
        let name = stop.name();
        let name = name.as_str();
        let main = main_view(shell);
        if !self.tour.entered {
            self.tour.entered = true;
            self.tour.since = self.n;
            match stop {
                Stop::Fixed(n) => Self::enter(n, shell, main.as_ref(), window, cx),
                Stop::View(k) => Self::enter_view(k, main.as_ref(), window, cx),
            }
            return;
        }
        let ready = match stop {
            Stop::Fixed(n) => Self::ready(n, shell, main.as_ref(), cx),
            Stop::View(k) => Self::view_ready(k, main.as_ref(), cx),
        };
        let frames = self.n.saturating_sub(self.tour.since);
        match self.tour.sub {
            0 => {
                if ready {
                    self.tour.sub = 2;
                    self.tour.since = self.n;
                } else if self.timed_out(&format!("shot_{name}_ready")) {
                    self.leave(name, main.as_ref(), cx);
                }
            }
            2 | 4 if frames < SETTLE_FRAMES => {}
            2 | 4 => {
                let theme = if single {
                    style::current_theme(cx).id
                } else if style::pal(cx).dark {
                    "dark"
                } else {
                    "light"
                };
                let b = window.bounds();
                let s = window.scale_factor();
                let px = |v: gpui_kit::Pixels| (f32::from(v) * s).round();
                out::line(&format!(
                    "SHOT {:02}-{name}-{theme} {} {} {} {}",
                    self.tour.stop,
                    px(b.origin.x),
                    px(b.origin.y),
                    px(b.size.width),
                    px(b.size.height)
                ));
                self.tour.printed += 1;
                self.tour.sub += 1;
            }
            3 | 5 if ACKS.load(Ordering::Acquire) < self.tour.printed => {}
            3 if single => self.leave(name, main.as_ref(), cx),
            3 => {
                flip(window, cx);
                self.tour.sub = 4;
                self.tour.since = self.n;
            }
            _ => {
                flip(window, cx);
                self.leave(name, main.as_ref(), cx);
            }
        }
        self.phase_start = if self.tour.sub == 0 {
            self.phase_start
        } else {
            std::time::Instant::now()
        };
    }

    fn leave(
        &mut self,
        name: &str,
        main: Option<&gpui_kit::Entity<MainView>>,
        cx: &mut Context<Shell>,
    ) {
        let (hold, gate) = gates(cx);
        match name {
            "histogram-by-package" => {
                if let Some(h) = main.and_then(|m| m.read(cx).histogram()) {
                    h.update(cx, |v, cx| {
                        v.set_grouping(verne_engine::HistogramGrouping::Class, cx);
                    });
                }
            }
            "overview-section-open" => {
                if let Some(o) = main.and_then(|m| m.read(cx).body_of::<OverviewView>(TAB_OVERVIEW))
                {
                    o.update(cx, |o, cx| o.toggle(Section::Dump, cx));
                }
            }
            "indexing" => {
                if let Some(g) = hold {
                    g.release();
                }
            }
            "graph-stage-dominator-tree-waiting" => {
                if let Some(g) = gate {
                    g.release();
                }
            }
            _ => {}
        }
        self.tour = Tour {
            stop: self.tour.stop + 1,
            printed: self.tour.printed,
            ..Tour::default()
        };
        self.phase_start = std::time::Instant::now();
    }

    #[allow(clippy::too_many_lines)] // one arm per stop
    fn enter(
        name: &str,
        shell: &mut Shell,
        main: Option<&gpui_kit::Entity<MainView>>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let dump = cx
            .try_global::<Scripted>()
            .and_then(|s| s.dialog_answer.clone());
        let tab = |m: Option<&gpui_kit::Entity<MainView>>,
                   t: crate::ui::registry::ViewKind,
                   window: &mut Window,
                   cx: &mut Context<Shell>| {
            if let Some(m) = m {
                m.update(cx, |v, cx| v.set_tab(t, window, cx));
            }
        };
        let panel =
            |m: Option<&gpui_kit::Entity<MainView>>, t: PanelTab, cx: &mut Context<Shell>| {
                if let Some(m) = m {
                    let p = m.read(cx).panel.clone();
                    p.update(cx, |p, cx| p.set_tab(t, cx));
                }
            };
        match name {
            "indexing" => {
                if let Some(d) = dump {
                    shell.open(d, window, cx);
                }
            }
            "graph-stage-histogram" | "histogram" => tab(main, TAB_HISTOGRAM, window, cx),
            "graph-stage-dominator-tree-waiting" | "wide-dominator-tree" => {
                tab(main, TAB_DOMINATORS, window, cx);
            }
            "overview" | "overview-narrow" | "overview-section-open" => {
                let (w, h) = match name {
                    "overview" => (1600., 1000.),
                    "overview-narrow" => (860., 900.),
                    _ => (1280., 820.),
                };
                window.resize(gpui_kit::size(gpui_kit::px(w), gpui_kit::px(h)));
                tab(main, TAB_OVERVIEW, window, cx);
                if name == "overview-section-open"
                    && let Some(o) =
                        main.and_then(|m| m.read(cx).body_of::<OverviewView>(TAB_OVERVIEW))
                {
                    o.update(cx, |o, cx| {
                        if !o.is_open(Section::Dump) {
                            o.toggle(Section::Dump, cx);
                        }
                    });
                }
            }
            "histogram-by-package" => {
                if let Some(h) = main.and_then(|m| m.read(cx).histogram()) {
                    h.update(cx, |v, cx| {
                        v.set_grouping(verne_engine::HistogramGrouping::Package, cx);
                    });
                }
            }
            "dominator-tree" => {
                tab(main, TAB_DOMINATORS, window, cx);
                if let Some(d) = main.and_then(|m| m.read(cx).dom_table(cx)) {
                    d.update(cx, |t, cx| {
                        t.toggle(0, cx);
                        t.select(1, cx);
                    });
                }
            }
            "instances" => {
                if let Some(m) = main {
                    let class = m
                        .read(cx)
                        .hist_table(cx)
                        .and_then(|h| h.read(cx).model.source().class_at(0));
                    if let Some(c) = class {
                        m.update(cx, |v, cx| v.list_instances(c, window, cx));
                    }
                }
            }
            "panel-outgoing" => panel(main, PanelTab::Outgoing, cx),
            "panel-incoming" => panel(main, PanelTab::Incoming, cx),
            "panel-paths" => panel(main, PanelTab::Path, cx),
            "panel-paths-with-weak" => {
                if let Some(m) = main {
                    let p = m.read(cx).panel.clone();
                    p.update(cx, |p, cx| p.set_include_weak(true, cx));
                }
            }
            "panel-fields" => panel(main, PanelTab::Fields, cx),
            "find-strings-results" => {
                if let Some(m) = main {
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::FindStrings, Arg::None, window, cx);
                    });
                    if let Some(f) = m
                        .read(cx)
                        .body_for::<FindView>(ViewKind::FindStrings, Arg::None)
                    {
                        f.update(cx, |f, cx| {
                            f.input
                                .update(cx, |i, cx| i.set_value("java\\.util", window, cx));
                            f.search("java\\.util".into(), cx);
                        });
                    }
                }
            }
            "collections-map-collisions" => {
                if let Some(m) = main {
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::Collections, Arg::None, window, cx);
                    });
                    if let Some(c) = m
                        .read(cx)
                        .body_for::<SummaryView>(ViewKind::Collections, Arg::None)
                    {
                        c.update(cx, |c, cx| c.set_mode(2, cx));
                    }
                }
            }
            "panel-contents" => {
                if let Some(m) = main {
                    let heap = m.read(cx).heap(cx);
                    let class = heap
                        .with(|q| {
                            verne_engine::classes_named(q.index, "java.util.HashMap", false)
                                .first()
                                .copied()
                        })
                        .ok()
                        .flatten();
                    let map = class.and_then(|c| super::data::pick_map(&heap, c).map(|x| (c, x.0)));
                    if let Some((c, id)) = map {
                        m.update(cx, |v, cx| {
                            v.open_view(ViewKind::Instances, Arg::Class(c), window, cx);
                            v.panel.update(cx, |p, cx| {
                                p.show(id, cx);
                                p.set_tab(PanelTab::Contents, cx);
                            });
                        });
                    }
                }
            }
            #[cfg(feature = "sql")]
            "sql-result" | "sql-error" => {
                if let Some(m) = main {
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::Sql, Arg::None, window, cx)
                    });
                    let text = if name == "sql-result" {
                        SQL_RESULT
                    } else {
                        "SELECT name, count(*) FROM classes GROUP BY nmae"
                    };
                    if let Some(v) = m
                        .read(cx)
                        .body_for::<crate::ui::views::sql::SqlView>(ViewKind::Sql, Arg::None)
                    {
                        v.update(cx, |v, cx| {
                            v.set_text(text, window, cx);
                            v.run(cx);
                        });
                    }
                }
            }
            "compare-histogram" => {
                if let (Some(m), Some(b)) = (main, super::compare::baseline()) {
                    m.update(cx, |v, cx| v.open_baseline(b, window, cx));
                }
            }
            "compare-histogram-by-package" => {
                if let Some(v) = main.and_then(|m| {
                    m.read(cx)
                        .body_for::<SummaryView>(ViewKind::HistogramDiff, Arg::None)
                }) {
                    v.update(cx, |v, cx| v.set_mode(1, cx));
                }
            }
            "compare-dominator-tree" => tab(main, ViewKind::DominatorDiff, window, cx),
            "compare-threads" => tab(main, ViewKind::ThreadDiff, window, cx),
            "threads" => tab(main, TAB_THREADS, window, cx),
            "leak-report" => tab(main, TAB_LEAKS, window, cx),
            "wide-histogram" => {
                window.resize(gpui_kit::size(gpui_kit::px(WIDE.0), gpui_kit::px(WIDE.1)));
                tab(main, TAB_HISTOGRAM, window, cx);
            }
            "start-with-recents" => {
                window.resize(gpui_kit::size(gpui_kit::px(1280.), gpui_kit::px(820.)));
                shell.go_start(None, cx);
            }
            "error-unreadable" => {
                window.resize(gpui_kit::size(gpui_kit::px(1280.), gpui_kit::px(820.)));
                let copy = super::scratch_dir("shots-copy").map(|d| d.join("header-only.hprof"));
                if let (Some(d), Some(c)) = (dump, copy) {
                    let ok = std::fs::read(&d)
                        .and_then(|b| std::fs::write(&c, b.get(..10).unwrap_or_default()))
                        .is_ok();
                    if ok {
                        shell.open(c, window, cx);
                    }
                }
            }
            _ => {}
        }
    }

    fn enter_view(
        kind: ViewKind,
        main: Option<&gpui_kit::Entity<MainView>>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(m) = main else { return };
        let arg = if matches!(
            spec(kind).takes,
            Takes::Nothing | Takes::OptionalClass | Takes::OptionalObject
        ) {
            Arg::None
        } else {
            m.read(cx)
                .hist_table(cx)
                .and_then(|h| h.read(cx).model.source().class_at(0))
                .map_or(Arg::None, Arg::Class)
        };
        m.update(cx, |v, cx| v.open_view(kind, arg, window, cx));
    }

    /// The view is there with its first rows; the first expandable row is expanded once.
    fn view_ready(
        kind: ViewKind,
        main: Option<&gpui_kit::Entity<MainView>>,
        cx: &mut Context<Shell>,
    ) -> bool {
        let Some(m) = main else { return false };
        let mv = m.read(cx);
        if mv.active_kind() != Some(kind) || mv.active_waiting(cx) {
            return false;
        }
        let Some(t) = mv.active_table(cx) else {
            return true;
        };
        t.expand_first(cx)
    }

    fn ready(
        name: &str,
        shell: &Shell,
        main: Option<&gpui_kit::Entity<MainView>>,
        cx: &mut Context<Shell>,
    ) -> bool {
        let summary_done = |kind: ViewKind, cx: &mut Context<Shell>| {
            let t = main
                .and_then(|m| m.read(cx).body_for::<SummaryView>(kind, Arg::None))
                .and_then(|v| v.read(cx).table_entity().cloned());
            match t {
                Some(t) => {
                    use crate::ui::body::AnyTable as _;
                    t.expand_first(cx);
                    true
                }
                None => false,
            }
        };
        match name {
            "compare-histogram" | "compare-histogram-by-package" => {
                return main.is_some_and(|m| m.read(cx).comparing(cx))
                    && summary_done(ViewKind::HistogramDiff, cx);
            }
            "compare-dominator-tree" => return summary_done(ViewKind::DominatorDiff, cx),
            "compare-threads" => return summary_done(ViewKind::ThreadDiff, cx),
            "collections-map-collisions" => return summary_done(ViewKind::Collections, cx),
            #[cfg(feature = "sql")]
            "sql-result" | "sql-error" => {
                return main
                    .and_then(|m| {
                        m.read(cx)
                            .body_for::<crate::ui::views::sql::SqlView>(ViewKind::Sql, Arg::None)
                    })
                    .is_some_and(|v| !v.read(cx).running() && v.read(cx).table_entity().is_some());
            }
            _ => {}
        }
        let mv = main.map(|m| m.read(cx));
        let full = mv.is_some_and(|m| m.heap(cx).has_full() && m.queries_pending(cx) == 0);
        match name {
            "find-strings-results" => mv.is_some_and(|m| {
                m.body_for::<FindView>(ViewKind::FindStrings, Arg::None)
                    .is_some_and(|f| f.read(cx).table_entity().is_some())
            }),
            "panel-contents" => mv.is_some_and(|m| m.panel.read(cx).contents.is_some()),
            "start" => shell.open_button.get().is_some(),
            "start-with-recents" => {
                shell.recents.is_some() && !shell.recent_rows.borrow().is_empty()
            }
            "indexing" => shell.showed_indexing,
            "graph-stage-histogram" | "graph-stage-dominator-tree-waiting" => {
                mv.is_some_and(|m| m.queries_pending(cx) == 0)
            }
            "overview" | "overview-narrow" | "overview-section-open" => {
                full && mv.is_some_and(|m| {
                    m.body_of::<OverviewView>(TAB_OVERVIEW)
                        .is_some_and(|o| o.read(cx).pie().is_some() && o.read(cx).jvm.is_some())
                })
            }
            "histogram" | "histogram-by-package" | "wide-histogram" => full,
            "dominator-tree" | "wide-dominator-tree" => {
                full && mv
                    .and_then(|m| m.dom_table(cx))
                    .is_some_and(|d| d.read(cx).model.pending == 0)
            }
            "instances" => {
                let ok = full
                    && mv.is_some_and(|m| m.inst_table(cx).is_some() && !m.instances_pending(cx));
                if ok
                    && let Some(t) = mv.and_then(|m| m.inst_table(cx))
                    && t.read(cx).selected.is_none()
                {
                    t.update(cx, |t, cx| t.select(0, cx));
                }
                ok
            }
            "panel-outgoing" | "panel-incoming" => {
                mv.is_some_and(|m| m.panel.read(cx).subject.is_some())
            }
            "panel-paths" | "panel-paths-with-weak" => mv.is_some_and(|m| {
                let p = m.panel.read(cx);
                p.path_pending.is_none()
                    && p.path
                        .as_ref()
                        .is_some_and(|t| !t.read(cx).model.revealing())
            }),
            "panel-fields" => mv.is_some_and(|m| m.panel.read(cx).fields.is_some()),
            "threads" => mv.is_some_and(|m| m.threads_table(cx).is_some()),
            "leak-report" => mv.is_some_and(|m| {
                m.leak_view()
                    .is_some_and(|l| l.read(cx).table.busy().is_none())
            }),
            "error-unreadable" => matches!(shell.screen, Screen::Failed { .. }),
            _ => true,
        }
    }
}

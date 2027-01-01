//! `verne-app --shots <fixture>`: a scripted tour of every view and state, for screenshots
//! (`just app-shots`, fixture g1 only). At each stop the app prints
//! `SHOT <name> <x> <y> <w> <h>` (the window's area on the screen, in pixels) and waits for a
//! line on stdin, which the capturing script sends once it has the image; then the other theme,
//! then the next stop. Nothing is timed by sleeping. The run ends with the usual JSON object.

use std::sync::atomic::{AtomicUsize, Ordering};

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Context, Window};

use super::{Phase, SelfCheck};
use super::{TAB_DOMINATORS, TAB_HISTOGRAM, TAB_LEAKS, TAB_OVERVIEW, TAB_THREADS};
use crate::out;
use crate::platform::Scripted;
use crate::ui::main_view::MainView;

use crate::ui::object_panel::PanelTab;
use crate::ui::shell::{Screen, Shell};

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

/// The stops, in order.
const STOPS: [&str; 16] = [
    "start",
    "indexing",
    "graph-stage-histogram",
    "graph-stage-dominator-tree-waiting",
    "overview",
    "histogram",
    "dominator-tree",
    "instances",
    "panel-outgoing",
    "panel-incoming",
    "panel-paths",
    "panel-paths-with-weak",
    "panel-fields",
    "threads",
    "leak-report",
    "error-unreadable",
];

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
        let Some(&name) = STOPS.get(self.tour.stop) else {
            self.check(
                "shots_taken",
                self.tour.printed == 2 * STOPS.len(),
                format!("{}", self.tour.printed),
            );
            self.next(Phase::Done);
            return;
        };
        let main = main_view(shell);
        if !self.tour.entered {
            self.tour.entered = true;
            self.tour.since = self.n;
            Self::enter(name, shell, main.as_ref(), window, cx);
            return;
        }
        let ready = Self::ready(name, shell, main.as_ref(), cx);
        let frames = self.n.saturating_sub(self.tour.since);
        match self.tour.sub {
            0 => {
                if ready {
                    self.tour.sub = 2;
                    self.tour.since = self.n;
                } else if self.timed_out(&format!("shot_{name}_ready")) {
                    self.leave(name, cx);
                }
            }
            2 | 4 if frames < SETTLE_FRAMES => {}
            2 | 4 => {
                let theme = if cx.theme().mode.is_dark() {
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
            3 => {
                let mode = if cx.theme().mode.is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                Theme::change(mode, Some(window), cx);
                self.tour.sub = 4;
                self.tour.since = self.n;
            }
            _ => {
                let mode = if cx.theme().mode.is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                Theme::change(mode, Some(window), cx);
                self.leave(name, cx);
            }
        }
        self.phase_start = if self.tour.sub == 0 {
            self.phase_start
        } else {
            std::time::Instant::now()
        };
    }

    fn leave(&mut self, name: &str, cx: &mut Context<Shell>) {
        let (hold, gate) = gates(cx);
        match name {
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
            "graph-stage-dominator-tree-waiting" => tab(main, TAB_DOMINATORS, window, cx),
            "overview" => tab(main, TAB_OVERVIEW, window, cx),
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
            "threads" => tab(main, TAB_THREADS, window, cx),
            "leak-report" => tab(main, TAB_LEAKS, window, cx),
            "error-unreadable" => {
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

    fn ready(
        name: &str,
        shell: &Shell,
        main: Option<&gpui_kit::Entity<MainView>>,
        cx: &mut Context<Shell>,
    ) -> bool {
        let mv = main.map(|m| m.read(cx));
        let full = mv.is_some_and(|m| m.heap(cx).has_full() && m.queries_pending(cx) == 0);
        match name {
            "start" => shell.open_button.get().is_some(),
            "indexing" => shell.showed_indexing,
            "graph-stage-histogram" | "graph-stage-dominator-tree-waiting" => {
                mv.is_some_and(|m| m.queries_pending(cx) == 0)
            }
            "overview" | "histogram" => full,
            "dominator-tree" => {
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

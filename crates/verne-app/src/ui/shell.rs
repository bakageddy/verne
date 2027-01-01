//! The root view: the start screen, opening a dump (the indexing screen only when an index
//! stage is being built), the main window, and what went wrong.
//!
//! Opening runs in two steps off the UI thread ([`crate::open`]): the graph stage, after which
//! the main window shows the overview and the histogram; then the full stage, whose steps the
//! main window shows where views wait for it, and which it swaps in when done. An index that
//! is already there opens without any indexing screen.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Pixels, Render, SharedString, Styled as _, Window,
    actions, canvas, div, px,
};

use crate::adapter::Heap;
use crate::format::{bytes, seconds};
use crate::metrics::FrameClock;
use crate::open::{self, Failure, Progress, Request, SharedProgress};
use crate::platform;
use crate::selfcheck::SelfCheck;
use crate::ui::main_view::MainView;

actions!(shell, [OpenDump]);

/// Key bindings of the start screen (context `Shell`).
pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-o", OpenDump, Some("Shell")),
        KeyBinding::new("cmd-o", OpenDump, Some("Shell")),
    ]);
}

/// Exit status after the dump changed while it was indexed (as `verne`'s for a changed dump).
pub(crate) const EXIT_DUMP_CHANGED: i32 = 3;
/// How often a window waiting for a locked index tries again.
const LOCK_RETRY: Duration = Duration::from_millis(500);
/// How often the main window's note of the full stage's step is refreshed.
const STEP_POLL: Duration = Duration::from_millis(200);

/// The graph stage being opened.
pub(crate) struct Indexing {
    pub path: PathBuf,
    pub started: Instant,
    pub progress: SharedProgress,
}

pub(crate) enum Screen {
    Start {
        error: Option<SharedString>,
    },
    /// Blank until an index stage starts being built; then the indexing screen.
    Indexing(Indexing),
    Ready(Entity<MainView>),
    Failed {
        path: PathBuf,
        failure: Failure,
        /// Waiting for a locked index: trying again every [`LOCK_RETRY`].
        waiting: bool,
    },
}

pub(crate) struct Shell {
    pub screen: Screen,
    pub clock: Rc<RefCell<FrameClock>>,
    pub selfcheck: Option<SelfCheck>,
    /// When the graph stage became ready (since process start).
    pub index_ready: Option<Duration>,
    /// When the full stage became ready (since process start).
    pub full_ready: Option<Duration>,
    /// Whether an indexing screen was shown for this dump.
    pub showed_indexing: bool,
    pub started: Instant,
    /// Where the start screen's open button was last painted (the self-check clicks it).
    pub open_button: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Where the failure screen's button was last painted.
    pub failure_button: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Bumped per dump opened: results for an older one are dropped.
    generation: u64,
}

impl Shell {
    pub(crate) fn new(started: Instant, selfcheck: Option<SelfCheck>) -> Self {
        Self {
            screen: Screen::Start { error: None },
            clock: Rc::new(RefCell::new(FrameClock::new(started))),
            selfcheck,
            index_ready: None,
            full_ready: None,
            showed_indexing: false,
            started,
            open_button: Rc::default(),
            failure_button: Rc::default(),
            generation: 0,
        }
    }

    /// The request for `path`, with the self-check's hooks when it runs.
    fn request(path: PathBuf, cx: &App) -> Request {
        let mut req = Request::new(path);
        if let Some(s) = cx.try_global::<platform::Scripted>() {
            req.gate.clone_from(&s.gate);
            req.hold_graph.clone_from(&s.hold_graph);
            req.root.clone_from(&s.index_root);
            req.fake_change = s.fake_change.replace(false);
        }
        req
    }

    /// Opens `path`: the graph stage off the UI thread, then the full stage.
    pub(crate) fn open(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let req = Self::request(path, cx);
        self.start(req, window, cx);
    }

    fn start(&mut self, req: Request, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.index_ready = None;
        self.full_ready = None;
        self.showed_indexing = false;
        let progress: SharedProgress = Arc::new(Mutex::new(Progress::default()));
        let p = progress.clone();
        let r = req.clone();
        let work = platform::background(cx, move || open::open_graph(&r, &p));
        self.screen = Screen::Indexing(Indexing {
            path: req.path.clone(),
            started: req.asked,
            progress,
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match res {
                    Ok(heap) => this.graph_ready(req, heap, window, cx),
                    Err(e) => this.failed(req, &e, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn failed(&mut self, req: Request, e: &anyhow::Error, cx: &mut Context<Self>) {
        let failure = Failure::of(e);
        let waiting = matches!(
            (&self.screen, &failure),
            (Screen::Failed { waiting: true, .. }, Failure::Locked { .. })
        );
        self.screen = Screen::Failed {
            path: req.path,
            failure,
            waiting,
        };
        cx.notify();
    }

    fn graph_ready(
        &mut self,
        req: Request,
        heap: Heap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.index_ready = Some(self.started.elapsed());
        let heap = Arc::new(heap);
        let full = heap.has_full();
        if full {
            self.full_ready = self.index_ready;
        }
        let view = cx.new(|cx| MainView::new(heap.clone(), window, cx));
        self.screen = Screen::Ready(view.clone());
        if !full {
            self.build_full(req, heap, view, window, cx);
        }
    }

    /// Builds the full stage in the background, tells the main window its steps, then swaps it
    /// in.
    fn build_full(
        &mut self,
        req: Request,
        graph: Arc<Heap>,
        view: Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let progress: SharedProgress = Arc::new(Mutex::new(Progress::default()));
        let (p, r) = (progress.clone(), req.clone());
        let work = platform::background(cx, move || open::open_full(&r, &graph, &p));
        let done = Rc::new(Cell::new(false));
        // The step running, for the views that wait.
        {
            let (view, done, progress) = (view.clone(), done.clone(), progress.clone());
            cx.spawn_in(window, async move |_, cx| {
                while !done.get() {
                    let step = Progress::current(&progress)
                        .map(|(s, _)| SharedString::from(s.replace('_', " ")));
                    view.update(cx, |v, cx| v.set_full_step(step, cx));
                    cx.background_executor().timer(STEP_POLL).await;
                }
            })
            .detach();
        }
        cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            done.set(true);
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match res {
                    Ok(full) => {
                        this.full_ready = Some(this.started.elapsed());
                        let full = Arc::new(full);
                        view.update(cx, |v, cx| v.set_full(full, window, cx));
                    }
                    Err(e) => match Failure::of(&e) {
                        f @ Failure::Changed(_) => {
                            this.screen = Screen::Failed {
                                path: req.path,
                                failure: f,
                                waiting: false,
                            };
                        }
                        _ => view.update(cx, |v, cx| {
                            v.set_full_error(format!("{e:#}").into(), cx);
                        }),
                    },
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Waits for a locked index: tries again every [`LOCK_RETRY`] until it opens or fails
    /// otherwise.
    pub(crate) fn wait_for_lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Failed { path, waiting, .. } = &mut self.screen else {
            return;
        };
        *waiting = true;
        let path = path.clone();
        let req = Self::request(path, cx);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(LOCK_RETRY).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if matches!(this.screen, Screen::Failed { waiting: true, .. }) {
                    this.retry(req, window, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens again after a locked index (keeps waiting if it is still locked).
    fn retry(&mut self, req: Request, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let progress: SharedProgress = Arc::new(Mutex::new(Progress::default()));
        let (p, r) = (progress.clone(), req.clone());
        let work = platform::background(cx, move || open::open_graph(&r, &p));
        cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match res {
                    Ok(heap) => this.graph_ready(req, heap, window, cx),
                    Err(e) => {
                        this.failed(req, &e, cx);
                        if matches!(this.screen, Screen::Failed { waiting: true, .. }) {
                            this.wait_for_lock(window, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The failure screen's button.
    pub(crate) fn dismiss_failure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Failed { failure, .. } = &self.screen else {
            return;
        };
        match failure {
            Failure::Changed(_) => platform::quit_with(cx, EXIT_DUMP_CHANGED),
            Failure::Locked { .. } => self.wait_for_lock(window, cx),
            Failure::Unreadable(_) => {
                self.screen = Screen::Start { error: None };
                cx.notify();
            }
        }
    }

    /// Asks for a dump with the file dialog, then opens it.
    pub(crate) fn pick(window: &mut Window, cx: &mut Context<Self>) {
        let picked = platform::pick_dump(cx);
        cx.spawn_in(window, async move |this, cx| {
            let res = picked.await;
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok(Some(path)) => this.open(path, window, cx),
                Ok(None) => {}
                Err(e) => {
                    this.screen = Screen::Start {
                        error: Some(format!("Cannot open the file dialog: {e:#}").into()),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn render_start(
        error: Option<&SharedString>,
        button: Rc<Cell<Option<Bounds<Pixels>>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .child(div().text_2xl().child("verne"))
            .child(
                div().text_color(theme.muted_foreground).child(
                    "Open a JVM heap dump (.hprof) to see its histogram and dominator tree.",
                ),
            )
            .child(
                div().on_prepaint(move |b, _, _| button.set(Some(b))).child(
                    Button::new("open")
                        .primary()
                        .label("Open heap dump\u{2026}")
                        .on_click(cx.listener(|_, _, window, cx| Self::pick(window, cx))),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Ctrl+O, or run: verne-app <dump.hprof>"),
            )
            .children(error.map(|e| div().text_color(theme.danger).child(e.clone())))
            .into_any_element()
    }

    fn render_failed(
        path: &std::path::Path,
        failure: &Failure,
        waiting: bool,
        button: Rc<Cell<Option<Bounds<Pixels>>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (title, detail, label): (&str, String, &str) = match failure {
            Failure::Locked { dir, holder } => (
                "The index is being written by another process",
                format!(
                    "{}{}. It opens here when that process is done.",
                    dir.display(),
                    holder
                        .as_ref()
                        .map_or_else(String::new, |h| format!(" (held by {h})"))
                ),
                if waiting {
                    "Waiting\u{2026}"
                } else {
                    "Wait for it"
                },
            ),
            Failure::Changed(what) => (
                "The dump changed while it was being indexed",
                format!(
                    "The file was modified or truncated ({what}); its index was thrown away. \
                     Open it again once it is complete."
                ),
                "Quit",
            ),
            Failure::Unreadable(e) => ("The dump cannot be read", e.clone(), "Open another dump"),
        };
        let click = cx.listener(|this, _, window, cx| this.dismiss_failure(window, cx));
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .p_8()
            .child(
                div()
                    .text_xl()
                    .text_color(theme.danger)
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(path.display().to_string()),
            )
            .child(div().max_w(px(900.)).text_sm().child(detail))
            .child(
                div().on_prepaint(move |b, _, _| button.set(Some(b))).child(
                    Button::new("failure")
                        .primary()
                        .label(label)
                        .when(!waiting, |b| b.on_click(click)),
                ),
            )
            .into_any_element()
    }

    fn render_indexing(ix: &Indexing, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let now = Instant::now();
        let stages: Vec<(&'static str, Instant)> = ix
            .progress
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.stages.clone());
        let mono = theme.mono_font_family.clone();
        let rows = stages.iter().enumerate().map(|(i, &(name, start))| {
            let (end, running) = match stages.get(i + 1) {
                Some(&(_, next)) => (next, false),
                None => (now, true),
            };
            let label = if name == "done" {
                "done".to_owned()
            } else {
                name.replace('_', " ")
            };
            h_flex()
                .gap_4()
                .when(running, |d| d.text_color(theme.primary))
                .child(div().w(px(220.)).child(label))
                .child(
                    div()
                        .w(px(100.))
                        .flex()
                        .justify_end()
                        .font_family(mono.clone())
                        .child(if name == "done" {
                            String::new()
                        } else {
                            seconds((end - start).as_secs_f64())
                        }),
                )
        });
        v_flex()
            .size_full()
            .p_8()
            .gap_2()
            .child(div().text_xl().child("Indexing"))
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(ix.path.display().to_string()),
            )
            .child(div().text_sm().child(format!(
                "elapsed {}   memory {}",
                seconds(ix.started.elapsed().as_secs_f64()),
                crate::metrics::rss_bytes().map_or_else(|| "n/a".into(), bytes)
            )))
            .child(v_flex().mt_4().gap_1().text_sm().children(rows))
            .into_any_element()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clock.borrow_mut().render_start();
        if self.clock.borrow().frames == 1 {
            // After the first frame, so the warm-up does not hold the text system's lock
            // while that frame lays out.
            crate::ui::style::warm_fonts(cx);
        }
        if let Some(mut sc) = self.selfcheck.take() {
            sc.on_frame(self, window, cx);
            self.selfcheck = Some(sc);
            window.request_animation_frame();
        }
        let theme = cx.theme().clone();
        let content = match &self.screen {
            Screen::Start { error } => {
                let error = error.clone();
                Self::render_start(error.as_ref(), self.open_button.clone(), cx)
            }
            Screen::Indexing(ix) => {
                // Keep the clock and the stage list moving.
                window.request_animation_frame();
                let building = ix.progress.lock().is_ok_and(|g| !g.stages.is_empty());
                if building {
                    self.showed_indexing = true;
                    Self::render_indexing(ix, cx)
                } else {
                    // Opening an index that is there takes milliseconds: draw nothing rather
                    // than flash a screen.
                    div().size_full().into_any_element()
                }
            }
            Screen::Ready(view) => view.clone().into_any_element(),
            Screen::Failed {
                path,
                failure,
                waiting,
            } => {
                let (path, failure, waiting) = (path.clone(), failure.clone(), *waiting);
                Self::render_failed(&path, &failure, waiting, self.failure_button.clone(), cx)
            }
        };
        let clock = self.clock.clone();
        v_flex()
            .size_full()
            .key_context("Shell")
            .on_action(cx.listener(|this, _: &OpenDump, window, cx| {
                if matches!(this.screen, Screen::Start { .. }) {
                    Self::pick(window, cx);
                }
            }))
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(div().flex_1().min_h_0().child(content))
            // Last child: its paint runs after everything above has painted.
            .child(
                canvas(
                    {
                        let clock = clock.clone();
                        move |_, _, _| clock.borrow_mut().layout_end()
                    },
                    move |_, (), _, _| clock.borrow_mut().paint_end(),
                )
                .size_0(),
            )
    }
}

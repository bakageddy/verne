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
use std::time::Duration;
use web_time::Instant;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _,
    button::{Button, ButtonVariants as _},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, actions, canvas, div, px,
};

use crate::adapter::Heap;

use crate::metrics::FrameClock;
use crate::open::{self, Failure, Progress, Request, SharedProgress};
use crate::platform;
use crate::selfcheck::SelfCheck;
use crate::ui::main_view::MainView;
use crate::ui::start::{Recent, RecentRows, render_indexing, render_start};
#[cfg(not(target_family = "wasm"))]
use crate::ui::start::{recents, recents_root};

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
    /// Stops the build of the dump opened last (its graph or full stage).
    building: Option<verne_index::Cancel>,
    /// The start screen's recent dumps: `None` until read (after the start screen shows).
    pub recents: Option<Vec<Recent>>,
    // No recent list in the browser.
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    recents_loading: bool,
    /// Where the recent rows were painted.
    pub recent_rows: RecentRows,
}

/// An open under way: started before the window (see [`Shell::begin`]).
pub(crate) struct Pending {
    req: Request,
    progress: SharedProgress,
    work: gpui_kit::Task<anyhow::Result<Heap>>,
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
            building: None,
            recents: None,
            recents_loading: false,
            recent_rows: Rc::default(),
        }
    }

    /// The request for `path`, with the self-check's hooks when it runs.
    pub(crate) fn request(path: PathBuf, cx: &App) -> Request {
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
        let pending = Self::begin(req, cx);
        self.adopt(pending, window, cx);
    }

    /// Starts opening `req` off the UI thread. `main` calls it before the window exists, so
    /// that reading an existing index overlaps creating the window and its first frame.
    pub(crate) fn begin(req: Request, cx: &App) -> Pending {
        let progress: SharedProgress = Arc::new(Mutex::new(Progress::default()));
        let p = progress.clone();
        let r = req.clone();
        let work = platform::background(cx, move || open::open_graph(&r, &p));
        Pending {
            req,
            progress,
            work,
        }
    }

    /// Shows the indexing screen for an open [`Shell::begin`] started, then the dump.
    pub(crate) fn adopt(&mut self, pending: Pending, window: &mut Window, cx: &mut Context<Self>) {
        let Pending {
            req,
            progress,
            work,
        } = pending;
        self.stop_building();
        self.building = Some(req.cancel.clone());
        self.generation += 1;
        let generation = self.generation;
        self.index_ready = None;
        self.full_ready = None;
        self.showed_indexing = false;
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
        let recent: Vec<std::path::PathBuf> = self
            .recents
            .iter()
            .flatten()
            .map(|r| r.path.clone())
            .collect();
        let view = cx.new(|cx| {
            let mut v = MainView::new(heap.clone(), window, cx);
            v.recent_dumps = recent;
            v
        });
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
        self.stop_building();
        self.building = Some(req.cancel.clone());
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

    /// Reads the recent dumps in the background, once per visit of the start screen.
    #[cfg(not(target_family = "wasm"))]
    fn load_recents(&mut self, cx: &mut Context<Self>) {
        if self.recents_loading || self.recents.is_some() {
            return;
        }
        let Some(root) = recents_root(cx) else {
            self.recents = Some(Vec::new());
            return;
        };
        self.recents_loading = true;
        let work = platform::background(cx, move || recents(&root));
        cx.spawn(async move |this, cx| {
            let list = work.await;
            let _ = this.update(cx, |this, cx| {
                this.recents_loading = false;
                this.recents = Some(list);
                cx.notify();
            });
        })
        .detach();
    }

    /// The recent dumps come from index folders, which the browser does not have.
    #[cfg(target_family = "wasm")]
    fn load_recents(&mut self, _: &mut Context<Self>) {
        self.recents = Some(Vec::new());
    }

    /// Back to the start screen from the indexing screen: the build stops (within a step of
    /// the dominator computation at worst) and leaves no partial index.
    pub(crate) fn cancel_indexing(&mut self, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::Indexing(_)) {
            self.stop_building();
            self.generation += 1;
            self.go_start(None, cx);
        }
    }

    /// Stops the build under way, if any (a finished one ignores it).
    fn stop_building(&mut self) {
        if let Some(c) = self.building.take() {
            c.cancel();
        }
    }

    /// Shows the start screen, with its recent list read again.
    pub(crate) fn go_start(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        // A dump closed while its full stage builds: that build stops too.
        self.stop_building();
        self.screen = Screen::Start { error };
        self.recents = None;
        cx.notify();
    }

    /// The failure screen's button.
    pub(crate) fn dismiss_failure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Failed { failure, .. } = &self.screen else {
            return;
        };
        match failure {
            Failure::Changed(_) => platform::quit_with(cx, EXIT_DUMP_CHANGED),
            Failure::Locked { .. } => self.wait_for_lock(window, cx),
            Failure::Unreadable(_) => self.go_start(None, cx),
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
                    this.go_start(
                        Some(format!("Cannot open the file dialog: {e:#}").into()),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn render_failed(
        path: &std::path::Path,
        failure: &Failure,
        waiting: bool,
        button: Rc<Cell<Option<Bounds<Pixels>>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
        let p = crate::ui::style::pal(cx);
        let whole = path.display().to_string();
        crate::ui::style::centred_state(
            crate::ui::style::StateTone::Failed,
            title,
            Some(detail.into()),
            None,
            p,
        )
        .child(
            div()
                .id("failed-path")
                .max_w(px(crate::ui::style::MEASURE))
                .text_size(px(crate::ui::style::TEXT_SM))
                .text_color(p.text_faint)
                .child(crate::ui::style::middle_ellipsis(&whole, 80))
                .tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(whole.clone()).build(w, cx)
                }),
        )
        .child(
            div()
                .mt(px(crate::ui::style::sp::M))
                .on_prepaint(move |b, _, _| button.set(Some(b)))
                .child(
                    Button::new("failure")
                        .primary()
                        .label(label)
                        .when(!waiting, |b| b.on_click(click)),
                ),
        )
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
        if matches!(self.screen, Screen::Ready(_)) {
            // The overview, the first view, draws from counts the open already read.
            crate::metrics::report_startup_once("overview_frame_started");
        }
        let theme = cx.theme().clone();
        let content = match &self.screen {
            Screen::Start { error } => {
                let error = error.clone();
                self.load_recents(cx);
                let recents = self.recents.clone();
                render_start(
                    error.as_ref(),
                    self.open_button.clone(),
                    recents.as_deref(),
                    &self.recent_rows,
                    cx,
                )
            }
            Screen::Indexing(ix) => {
                // Keep the clock and the stage list moving.
                window.request_animation_frame();
                let building = ix.progress.lock().is_ok_and(|g| !g.stages.is_empty());
                if building {
                    self.showed_indexing = true;
                    render_indexing(ix, cx)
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
                if !matches!(this.screen, Screen::Indexing(_)) {
                    Self::pick(window, cx);
                }
            }))
            // A dump dropped on the window opens (the first one, when several are).
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.paths().first()
                    && !matches!(this.screen, Screen::Indexing(_))
                {
                    this.open(path.clone(), window, cx);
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

//! The root view: the start screen, the indexing screen, then the main window.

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
    IntoElement, KeyBinding, ParentElement as _, Pixels, Render, SharedString, Styled as _, Task,
    Window, actions, canvas, div, px,
};

use crate::adapter::{self, Heap, RunInfo};
use crate::format::{bytes, seconds};
use crate::metrics::FrameClock;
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

/// Stage starts reported by the indexing thread.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub stages: Vec<(&'static str, Instant)>,
}

pub(crate) struct Indexing {
    pub path: PathBuf,
    pub started: Instant,
    pub progress: Arc<Mutex<Progress>>,
}

pub(crate) enum Screen {
    Start { error: Option<SharedString> },
    Indexing(Indexing),
    Ready(Entity<MainView>),
}

pub(crate) struct Shell {
    pub screen: Screen,
    pub clock: Rc<RefCell<FrameClock>>,
    pub selfcheck: Option<SelfCheck>,
    /// When the index became ready (since process start).
    pub index_ready: Option<Duration>,
    pub started: Instant,
    /// Where the start screen's open button was last painted (the self-check clicks it).
    pub open_button: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Shell {
    pub(crate) fn new(started: Instant, selfcheck: Option<SelfCheck>) -> Self {
        Self {
            screen: Screen::Start { error: None },
            clock: Rc::new(RefCell::new(FrameClock::new(started))),
            selfcheck,
            index_ready: None,
            started,
            open_button: Rc::default(),
        }
    }

    /// Indexes `path` off the UI thread and shows the stages as they complete.
    pub(crate) fn open(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let p = progress.clone();
        let run = RunInfo {
            path: path.clone(),
            ..RunInfo::default()
        };
        let work = platform::background(cx, move || -> anyhow::Result<Heap> {
            let src = platform::open_dump(&run.path)?;
            adapter::index_dump(src, run, &mut |stage| {
                if let Ok(mut g) = p.lock() {
                    g.stages.push((stage, Instant::now()));
                }
            })
        });
        self.screen = Screen::Indexing(Indexing {
            path,
            started: Instant::now(),
            progress,
        });
        Self::await_index(work, window, cx);
        cx.notify();
    }

    fn await_index(work: Task<anyhow::Result<Heap>>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(heap) => {
                        this.index_ready = Some(this.started.elapsed());
                        let heap = Arc::new(heap);
                        let view = cx.new(|cx| MainView::new(heap, window, cx));
                        this.screen = Screen::Ready(view);
                    }
                    Err(e) => {
                        this.screen = Screen::Start {
                            error: Some(format!("Indexing failed: {e:#}").into()),
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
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
                Self::render_indexing(ix, cx)
            }
            Screen::Ready(view) => view.clone().into_any_element(),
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

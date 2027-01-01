//! The main window once a dump is indexed: tabs for the overview, the class histogram and the
//! dominator tree.

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::{
    ActiveTheme as _,
    button::Button,
    h_flex,
    input::{Input, InputEvent, InputState},
    tab::{Tab, TabBar},
    theme::{Theme, ThemeMode},
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px,
};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, seconds};
use crate::metrics;
use crate::platform;
use crate::sources::{Dominators, HistCol, HistQuery, Histogram};
use crate::ui::paged::PagedModel;
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, TableEvent, VTable};

pub(crate) type HistTable = VTable<PagedModel<Histogram>>;
pub(crate) type DomTable = VTable<TreeModel<Dominators>>;

pub(crate) const TAB_OVERVIEW: usize = 0;
pub(crate) const TAB_HISTOGRAM: usize = 1;
pub(crate) const TAB_DOMINATORS: usize = 2;
pub(crate) const TAB_LEAKS: usize = 3;

pub(crate) struct MainView {
    pub heap: Arc<Heap>,
    pub tab: usize,
    pub hist: Entity<HistTable>,
    pub dom: Entity<DomTable>,
    pub filter: Entity<InputState>,
    pub query: HistQuery,
    /// Bumped per query; results of older queries are dropped.
    query_gen: u64,
    /// Queries sent and not back yet.
    pub queries_pending: usize,
    retained: Option<Arc<[u64]>>,
    pub retained_seconds: Option<f64>,
    /// The leak report's lines once built, or why it failed.
    pub leak: Option<Result<Vec<SharedString>, SharedString>>,
    pub leak_seconds: Option<f64>,
    _subs: Vec<Subscription>,
}

impl MainView {
    pub(crate) fn new(heap: Arc<Heap>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = HistQuery::default();
        let first = Arc::new(Histogram::build(heap.clone(), None, &query));
        let hist = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(first), cx);
            t.sort = Some((2, true));
            t
        });
        let dom = cx.new(|cx| {
            VTable::new(
                TreeModel::new(Arc::new(Dominators { heap: heap.clone() })),
                cx,
            )
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter class names"));
        let subs = vec![
            cx.subscribe(&hist, |this: &mut Self, _, e: &TableEvent, cx| match *e {
                TableEvent::Sort { col, descending } => {
                    this.query.sort = HistCol::from_index(col);
                    this.query.descending = descending;
                    this.requery(Anchor::Top, cx);
                }
            }),
            cx.subscribe_in(
                &filter,
                window,
                |this: &mut Self, state, e: &InputEvent, _, cx| {
                    if matches!(e, InputEvent::Change) {
                        let value = state.read(cx).value().to_string();
                        if value != this.query.filter {
                            this.query.filter = value;
                            this.requery(Anchor::Top, cx);
                        }
                    }
                },
            ),
        ];
        let mut this = Self {
            heap,
            tab: TAB_OVERVIEW,
            hist,
            dom,
            filter,
            query,
            query_gen: 0,
            queries_pending: 0,
            retained: None,
            retained_seconds: None,
            leak: None,
            leak_seconds: None,
            _subs: subs,
        };
        this.compute_retained(cx);
        this.compute_leak_report(cx);
        this
    }

    /// Computes the histogram's retained column in the background, then shows it.
    fn compute_retained(&mut self, cx: &mut Context<Self>) {
        let heap = self.heap.clone();
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r: Arc<[u64]> = heap.min_retained_by_class().into();
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.retained = Some(r);
                this.retained_seconds = Some(s);
                this.requery(Anchor::Keep, cx);
            });
        })
        .detach();
    }

    /// Builds the leak report in the background.
    fn compute_leak_report(&mut self, cx: &mut Context<Self>) {
        let heap = self.heap.clone();
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let lines = heap
                .leak_report()
                .map(|text| {
                    text.lines()
                        .map(|l| SharedString::from(l.to_owned()))
                        .collect()
                })
                .map_err(|e| SharedString::from(format!("The leak report failed: {e:#}")));
            (lines, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (lines, s) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.leak = Some(lines);
                this.leak_seconds = Some(s);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_leaks(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let body: Vec<AnyElement> = match &self.leak {
            None => vec![
                div()
                    .child("Building the leak report...")
                    .into_any_element(),
            ],
            Some(Err(e)) => vec![
                div()
                    .text_color(theme.danger)
                    .child(e.clone())
                    .into_any_element(),
            ],
            Some(Ok(lines)) => lines
                .iter()
                .map(|l| {
                    div()
                        .whitespace_nowrap()
                        .min_h(px(16.))
                        .child(l.clone())
                        .into_any_element()
                })
                .collect(),
        };
        div()
            .id("leak-report")
            .size_full()
            .overflow_scroll()
            .p_4()
            .text_sm()
            .font_family(theme.mono_font_family.clone())
            .children(body)
            .into_any_element()
    }

    /// Rebuilds the histogram's rows for the current query in the background.
    pub(crate) fn requery(&mut self, anchor: Anchor, cx: &mut Context<Self>) {
        self.query_gen += 1;
        self.queries_pending += 1;
        let generation = self.query_gen;
        let (heap, retained, q) = (self.heap.clone(), self.retained.clone(), self.query.clone());
        let work = platform::background(cx, move || Histogram::build(heap, retained, &q));
        cx.spawn(async move |this, cx| {
            let h = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                this.queries_pending -= 1;
                if generation != this.query_gen {
                    return;
                }
                this.hist.update(cx, |t, cx| {
                    t.mutate(anchor, cx, |m, _| m.set_source(h));
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn histogram_has_retained(&self, cx: &gpui_kit::App) -> bool {
        self.hist.read(cx).model.source().has_retained()
    }

    pub(crate) fn set_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = ix;
        // A table's body height is known after layout; give the new tab the current height so
        // its first frame lays out the right number of rows.
        let vh = self
            .hist
            .read(cx)
            .scroll
            .viewport_h
            .max(self.dom.read(cx).scroll.viewport_h);
        self.hist.update(cx, |t, _| t.scroll.viewport_h = vh);
        self.dom.update(cx, |t, _| t.scroll.viewport_h = vh);
        match ix {
            TAB_HISTOGRAM => self.hist.read(cx).focus.clone().focus(window, cx),
            TAB_DOMINATORS => self.dom.read(cx).focus.clone().focus(window, cx),
            _ => {}
        }
        cx.notify();
    }

    #[allow(clippy::too_many_lines)] // one line per fact, in display order
    fn render_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let h = &self.heap;
        let c = h.counts();
        let line = |k: &str, v: String| {
            h_flex()
                .gap_4()
                .child(
                    div()
                        .w(px(260.))
                        .text_color(theme.muted_foreground)
                        .child(k.to_owned()),
                )
                .child(div().font_family(theme.mono_font_family.clone()).child(v))
        };
        let section = |title: &str| {
            div()
                .mt_4()
                .mb_1()
                .font_weight(gpui_kit::FontWeight::BOLD)
                .child(title.to_owned())
        };
        let mut col = v_flex()
            .p_4()
            .gap_1()
            .text_sm()
            .child(section("Dump"))
            .child(line("File", h.run.path.display().to_string()))
            .child(line(
                "Size",
                format!(
                    "{} ({} bytes)",
                    bytes(h.run.file_bytes),
                    group_digits(h.run.file_bytes)
                ),
            ))
            .child(section("Counts"))
            .child(line("Objects", group_digits(c.objects)))
            .child(line("Classes", group_digits(c.classes)))
            .child(line(
                "References (outbound)",
                group_digits(c.outbound_edges),
            ))
            .child(line(
                "References (inbound, reachable)",
                group_digits(c.inbound_edges),
            ))
            .child(line("GC roots", group_digits(c.gc_roots)))
            .child(line("Reachable objects", group_digits(c.reachable_objects)))
            .child(line(
                "Reachable bytes",
                format!(
                    "{} ({})",
                    group_digits(c.reachable_bytes),
                    bytes(c.reachable_bytes)
                ),
            ))
            .child(line(
                "Unreachable objects",
                group_digits(c.unreachable_objects),
            ))
            .child(line(
                "Unreachable bytes",
                format!(
                    "{} ({})",
                    group_digits(c.unreachable_bytes),
                    bytes(c.unreachable_bytes)
                ),
            ))
            .child(section("Indexing"));
        let mut total = 0.0;
        for (stage, s) in h.stage_times() {
            total += s;
            col = col.child(line(stage, seconds(s)));
        }
        col = col
            .child(line("total", seconds(total)))
            .child(line("threads", c.threads.to_string()))
            .child(line(
                "leak report",
                self.leak_seconds
                    .map_or_else(|| "computing".into(), seconds),
            ))
            .child(line(
                "histogram retained column",
                self.retained_seconds
                    .map_or_else(|| "computing".into(), seconds),
            ))
            .child(section("Memory"))
            .child(line(
                "Peak while indexing",
                h.run.peak_rss.map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Now",
                metrics::rss_bytes().map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Index arrays (estimate)",
                bytes(h.index_bytes_estimate()),
            ));
        div()
            .size_full()
            .overflow_hidden()
            .child(col)
            .into_any_element()
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let dark = theme.mode.is_dark();
        let content: AnyElement = match self.tab {
            TAB_HISTOGRAM => v_flex()
                .size_full()
                .child(
                    h_flex()
                        .p_1()
                        .gap_2()
                        .child(div().w(px(420.)).child(Input::new(&self.filter).cleanable(true)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(
                                    "Objects and bytes include unreachable objects. Retained (min): objects of a class not dominated by another of the same class.",
                                )),
                        ),
                )
                .child(div().flex_1().min_h_0().child(self.hist.clone()))
                .into_any_element(),
            TAB_DOMINATORS => self.dom.clone().into_any_element(),
            TAB_LEAKS => self.render_leaks(cx),
            _ => self.render_overview(cx),
        };
        let _ = window;
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .justify_between()
                    .pr_2()
                    .child(
                        TabBar::new("tabs")
                            .selected_index(self.tab)
                            .child(Tab::new().label("Overview"))
                            .child(Tab::new().label("Histogram"))
                            .child(Tab::new().label("Dominator tree"))
                            .child(Tab::new().label("Leak report"))
                            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                                this.set_tab(*ix, window, cx);
                            })),
                    )
                    .child(
                        Button::new("theme")
                            .label(if dark { "Light theme" } else { "Dark theme" })
                            .on_click(move |_, window, cx| {
                                let mode = if dark {
                                    ThemeMode::Light
                                } else {
                                    ThemeMode::Dark
                                };
                                Theme::change(mode, Some(window), cx);
                            }),
                    ),
            )
            .child(div().flex_1().min_h_0().child(content))
    }
}

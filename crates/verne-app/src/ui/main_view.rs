//! The main window once a dump's graph stage is open: tabs for the overview, the class
//! histogram, the dominator tree, the instances of a class, the threads and the leak report,
//! with the object panel under the tabs that list objects.
//!
//! The window opens on the graph stage (objects, references, classes, roots) and the full stage
//! (dominators, retained sizes, inbound references) is built meanwhile. Views that need it say
//! "computing dominators and retained sizes" with the step running, and fill in when
//! [`MainView::set_full`] brings it, keeping the tab, scroll and selection.
//!
//! "An object" is the unit of navigation: every table reports the object of its rows
//! ([`Target`]), and [`MainView::on_object`] turns an action on it (select, inspect, show in
//! the dominator tree, list its class's instances) into a view change, recorded in a history
//! that Back and Forward walk.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ui::object_panel::NEEDS_FULL;

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, seconds};
use crate::metrics;
use crate::objects::{InstCol, Instances, Lines, ThreadTree, Threads, dominators_of, leak_report};
use crate::platform;
use crate::sources::{Dominators, HistCol, HistQuery, Histogram};
use crate::ui::object_panel::{ObjectPanel, PanelTab};
use crate::ui::paged::PagedModel;
use crate::ui::style::{LABEL_W, PANEL_H};
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, ObjectAction, TableEvent, Target, VTable};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, ElementExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    tab::{Tab, TabBar},
    theme::{Theme, ThemeMode},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Pixels, Render, SharedString, Styled as _,
    Subscription, Window, actions, div, px,
};

pub(crate) type HistTable = VTable<PagedModel<Histogram>>;
pub(crate) type DomTable = VTable<TreeModel<Dominators>>;
pub(crate) type InstTable = VTable<PagedModel<Instances>>;
pub(crate) type ThreadTable = VTable<TreeModel<ThreadTree>>;
pub(crate) type LeakTable = VTable<Lines>;

pub(crate) const TAB_OVERVIEW: usize = 0;
pub(crate) const TAB_HISTOGRAM: usize = 1;
pub(crate) const TAB_DOMINATORS: usize = 2;
pub(crate) const TAB_INSTANCES: usize = 3;
pub(crate) const TAB_THREADS: usize = 4;
pub(crate) const TAB_LEAKS: usize = 5;
const TAB_NAMES: [&str; 6] = [
    "Overview",
    "Histogram",
    "Dominator tree",
    "Instances",
    "Threads",
    "Leak report",
];
/// Selections remembered for Back.
const HISTORY: usize = 1000;
/// How often the overview reads the process's memory.
const MEMORY_EVERY: Duration = Duration::from_secs(2);

/// Resident memory: allocated, of mapped files, and the peak.
#[derive(Clone, Copy, Default)]
pub(crate) struct Memory {
    anon: Option<u64>,
    file: Option<u64>,
    peak: Option<u64>,
}

actions!(
    main_view,
    [
        Back,
        Forward,
        ShowOverview,
        ShowHistogram,
        ShowDominators,
        ShowInstances,
        ShowThreads,
        ShowLeaks,
        PanelOutgoing,
        PanelIncoming,
        PanelPath,
        PanelFields,
        SwitchFocus,
        FocusFilter
    ]
);

/// Key bindings of the main window (context `MainView`).
pub(crate) fn bind_keys(cx: &mut App) {
    let ctx = Some("MainView");
    cx.bind_keys([
        KeyBinding::new("alt-left", Back, ctx),
        KeyBinding::new("alt-right", Forward, ctx),
        KeyBinding::new("ctrl-1", ShowOverview, ctx),
        KeyBinding::new("ctrl-2", ShowHistogram, ctx),
        KeyBinding::new("ctrl-3", ShowDominators, ctx),
        KeyBinding::new("ctrl-4", ShowInstances, ctx),
        KeyBinding::new("ctrl-5", ShowThreads, ctx),
        KeyBinding::new("ctrl-6", ShowLeaks, ctx),
        KeyBinding::new("alt-o", PanelOutgoing, ctx),
        KeyBinding::new("alt-i", PanelIncoming, ctx),
        KeyBinding::new("alt-p", PanelPath, ctx),
        KeyBinding::new("alt-f", PanelFields, ctx),
        KeyBinding::new("f6", SwitchFocus, ctx),
        KeyBinding::new("ctrl-f", FocusFilter, ctx),
    ]);
}

/// Where an object event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum From {
    /// A tab's table: selecting a row shows its object in the panel.
    Main,
    /// The panel's own tables: selecting a row only selects it.
    Panel,
}

pub(crate) struct MainView {
    pub heap: Arc<Heap>,
    pub tab: usize,
    pub hist: Entity<HistTable>,
    /// The dominator tree, once the full stage is there.
    pub dom: Option<Entity<DomTable>>,
    pub filter: Entity<InputState>,
    pub query: HistQuery,
    /// Bumped per query; results of older queries are dropped.
    query_gen: u64,
    /// Queries sent and not back yet.
    pub queries_pending: usize,
    /// The full stage's step running now, while it builds.
    pub full_step: Option<SharedString>,
    /// Why the full stage could not be built.
    pub full_error: Option<SharedString>,
    /// The leak report once built, or why it failed.
    pub leak: Option<Result<Entity<LeakTable>, SharedString>>,
    pub leak_lines: usize,
    pub leak_seconds: Option<f64>,
    /// The process's memory, last read (see `watch_memory`).
    memory: Option<Memory>,
    pub threads: Option<Result<Entity<ThreadTable>, SharedString>>,
    pub threads_seconds: Option<f64>,
    pub instances: Option<Entity<InstTable>>,
    /// The class whose instances are being listed (or re-sorted) in the background.
    pub instances_pending: Option<u32>,
    inst_gen: u64,
    pub panel: Entity<ObjectPanel>,
    /// Objects shown in the panel, oldest first, and the position of the current one.
    pub history: Vec<u32>,
    pub history_pos: usize,
    /// Status line of the tab bar (why an action did nothing, what is computing).
    pub note: SharedString,
    /// Where the theme button was last painted (the self-check clicks it).
    pub theme_button: Rc<Cell<Option<Bounds<Pixels>>>>,
    subs: Vec<Subscription>,
    inst_subs: Vec<Subscription>,
}

impl MainView {
    pub(crate) fn new(heap: Arc<Heap>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = HistQuery::default();
        let first = Arc::new(Histogram::build(heap.clone(), &query));
        let hist = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(first), cx);
            t.sort = Some((2, true));
            t
        });
        let panel = cx.new(|_| ObjectPanel::new(heap.clone()));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter class names"));
        let subs = vec![
            cx.subscribe_in(
                &hist,
                window,
                |this: &mut Self, _, e: &TableEvent, window, cx| match *e {
                    TableEvent::Sort { col, descending } => {
                        this.query.sort = HistCol::from_index(col);
                        this.query.descending = descending;
                        this.requery(Anchor::Top, cx);
                    }
                    TableEvent::Object { action, target } => {
                        this.on_object(From::Main, action, target, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &panel,
                window,
                |this: &mut Self, _, e: &TableEvent, window, cx| {
                    if let TableEvent::Object { action, target } = *e {
                        this.on_object(From::Panel, action, target, window, cx);
                    }
                },
            ),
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
            dom: None,
            filter,
            query,
            query_gen: 0,
            queries_pending: 0,
            full_step: None,
            full_error: None,
            leak: None,
            leak_lines: 0,
            leak_seconds: None,
            memory: None,
            threads: None,
            threads_seconds: None,
            instances: None,
            instances_pending: None,
            inst_gen: 0,
            panel,
            history: Vec::new(),
            history_pos: 0,
            note: SharedString::default(),
            theme_button: Rc::default(),
            subs,
            inst_subs: Vec::new(),
        };
        if this.heap.has_full() {
            this.start_full_views(window, cx);
        }
        Self::watch_memory(window, cx);
        this
    }

    /// Reads the process's memory every two seconds while the overview shows, off the UI
    /// thread: `/proc/self/smaps_rollup` walks every mapping, tens of milliseconds with a large
    /// index mapped, too slow for a frame.
    fn watch_memory(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(overview) = this.update(cx, |this, _| this.tab == TAB_OVERVIEW) else {
                    return;
                };
                if overview {
                    let read = cx
                        .background_executor()
                        .spawn(async { (metrics::rss_split(), metrics::peak_rss_bytes()) });
                    let (split, peak) = read.await;
                    if this
                        .update(cx, |this, cx| {
                            this.memory = Some(Memory {
                                anon: split.map(|s| s.0),
                                file: split.map(|s| s.1),
                                peak,
                            });
                            cx.notify();
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                cx.background_executor().timer(MEMORY_EVERY).await;
            }
        })
        .detach();
    }

    /// Swaps in the full stage: the histogram gains its retained column and reachable counts
    /// (same scroll, same selection), the instance list is listed again keeping its
    /// selection, the panel fills in, and the dominator tree, threads and leak report start.
    pub(crate) fn set_full(
        &mut self,
        heap: Arc<Heap>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.heap = heap.clone();
        self.full_step = None;
        self.requery(Anchor::Keep, cx);
        self.panel.update(cx, |p, cx| p.set_heap(heap.clone(), cx));
        if let Some(t) = &self.instances {
            let class = t.read(cx).model.source().class;
            self.inst_gen += 1;
            let generation = self.inst_gen;
            self.instances_pending = Some(class);
            let work = platform::background(cx, move || Instances::build(heap, class));
            cx.spawn_in(window, async move |this, cx| {
                let list = Arc::new(work.await);
                let _ = this.update_in(cx, |this, window, cx| {
                    if generation != this.inst_gen {
                        return;
                    }
                    this.instances_pending = None;
                    this.set_instances(list, Anchor::Keep, window, cx);
                });
            })
            .detach();
        }
        self.start_full_views(window, cx);
        cx.notify();
    }

    /// The step of the full stage running now (shown where views wait for it).
    pub(crate) fn set_full_step(&mut self, step: Option<SharedString>, cx: &mut Context<Self>) {
        if self.full_step != step {
            self.panel.update(cx, |p, cx| {
                p.full_step.clone_from(&step);
                cx.notify();
            });
            self.full_step = step;
            cx.notify();
        }
    }

    pub(crate) fn set_full_error(&mut self, e: SharedString, cx: &mut Context<Self>) {
        self.full_error = Some(e);
        self.full_step = None;
        cx.notify();
    }

    /// Creates the views that need the full stage.
    fn start_full_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vh = self.hist.read(cx).scroll.viewport_h;
        let dom = cx.new(|cx| {
            let mut t = VTable::new(
                TreeModel::new(Arc::new(Dominators::new(self.heap.clone()))),
                cx,
            );
            t.scroll.viewport_h = vh;
            t
        });
        self.subs.push(cx.subscribe_in(
            &dom,
            window,
            |this: &mut Self, _, e: &TableEvent, window, cx| {
                if let TableEvent::Object { action, target } = *e {
                    this.on_object(From::Main, action, target, window, cx);
                }
            },
        ));
        if self.tab == TAB_DOMINATORS {
            dom.read(cx).focus.clone().focus(window, cx);
        }
        self.dom = Some(dom);
        self.compute_threads(window, cx);
        self.compute_leak_report(window, cx);
    }

    // ---- objects and navigation ----

    /// An action on an object in any table.
    fn on_object(
        &mut self,
        from: From,
        action: ObjectAction,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ObjectAction::Select if from == From::Panel => {}
            ObjectAction::Select | ObjectAction::Inspect => self.inspect(target.object, cx),
            ObjectAction::ShowInDominatorTree => {
                self.show_in_dominator_tree(target.object, window, cx);
            }
            ObjectAction::ListInstances => match target.class {
                Some(c) => self.list_instances(c, window, cx),
                None => self.note = "That object has no class".into(),
            },
            _ => self.note = "Not available yet".into(),
        }
        cx.notify();
    }

    /// Shows `id` in the object panel and records it in the history.
    pub(crate) fn inspect(&mut self, id: u32, cx: &mut Context<Self>) {
        if self.history.get(self.history_pos) != Some(&id) {
            self.history.truncate(self.history_pos + 1);
            self.history.push(id);
            if self.history.len() > HISTORY {
                self.history.remove(0);
            }
            self.history_pos = self.history.len() - 1;
        }
        self.panel.update(cx, |p, cx| p.show(id, cx));
        cx.notify();
    }

    /// The object the panel shows.
    pub(crate) fn current(&self) -> Option<u32> {
        self.history.get(self.history_pos).copied()
    }

    pub(crate) fn back(&mut self, cx: &mut Context<Self>) {
        if self.history_pos > 0 && !self.history.is_empty() {
            self.history_pos -= 1;
            self.go_history(cx);
        }
    }

    pub(crate) fn forward(&mut self, cx: &mut Context<Self>) {
        if self.history_pos + 1 < self.history.len() {
            self.history_pos += 1;
            self.go_history(cx);
        }
    }

    fn go_history(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.current() {
            self.panel.update(cx, |p, cx| p.show(id, cx));
        }
        cx.notify();
    }

    /// Expands the dominator tree down to `id` and selects it.
    pub(crate) fn show_in_dominator_tree(
        &mut self,
        id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.heap.has_full() {
            self.set_tab(TAB_DOMINATORS, window, cx);
            self.note = format!("{NEEDS_FULL}\u{2026}").into();
            return;
        }
        let Some(chain) = dominators_of(&self.heap, id) else {
            self.note = "Not in the dominator tree: the object is unreachable".into();
            return;
        };
        self.set_tab(TAB_DOMINATORS, window, cx);
        if let Some(dom) = &self.dom {
            dom.update(cx, |t, cx| t.reveal(chain, cx));
        }
    }

    /// Lists the instances of `class` in the Instances tab (computed in the background).
    pub(crate) fn list_instances(
        &mut self,
        class: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_tab(TAB_INSTANCES, window, cx);
        let shown = self
            .instances
            .as_ref()
            .map(|t| t.read(cx).model.source().class);
        if shown == Some(class) || self.instances_pending == Some(class) {
            return;
        }
        self.inst_gen += 1;
        let generation = self.inst_gen;
        self.instances_pending = Some(class);
        let heap = self.heap.clone();
        let work = platform::background(cx, move || Instances::build(heap, class));
        cx.spawn_in(window, async move |this, cx| {
            let list = Arc::new(work.await);
            let _ = this.update_in(cx, |this, window, cx| {
                if generation != this.inst_gen {
                    return;
                }
                this.instances_pending = None;
                this.set_instances(list, Anchor::Top, window, cx);
            });
        })
        .detach();
    }

    fn set_instances(
        &mut self,
        list: Arc<Instances>,
        anchor: Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (col, desc) = list.sort;
        let sort_col = col.index();
        let which = if list.full {
            "reachable instances"
        } else {
            "instances (reachable or not; retained sizes follow)"
        };
        let status: SharedString = format!(
            "{} {which} of {}, listed in {}",
            group_digits(list.ids.len() as u64),
            list.class_name(),
            seconds(list.seconds)
        )
        .into();
        if let Some(t) = &self.instances
            && t.read(cx).model.source().class == list.class
        {
            t.update(cx, |t, cx| {
                t.sort = Some((sort_col, desc));
                t.status = status;
                t.mutate(anchor, cx, |m, _| m.set_source(list));
            });
            cx.notify();
            return;
        }
        let vh = self.hist.read(cx).scroll.viewport_h;
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(list), cx);
            t.sort = Some((sort_col, desc));
            t.status = status;
            t.scroll.viewport_h = vh;
            t
        });
        self.inst_subs = vec![cx.subscribe_in(
            &table,
            window,
            |this: &mut Self, t, e: &TableEvent, window, cx| match *e {
                TableEvent::Sort { col, descending } => {
                    let list = t.read(cx).model.source().clone();
                    this.resort_instances(&list, InstCol::from_index(col), descending, window, cx);
                }
                TableEvent::Object { action, target } => {
                    this.on_object(From::Main, action, target, window, cx);
                }
            },
        )];
        if self.tab == TAB_INSTANCES {
            table.read(cx).focus.clone().focus(window, cx);
        }
        self.instances = Some(table);
        cx.notify();
    }

    fn resort_instances(
        &mut self,
        list: &Arc<Instances>,
        col: InstCol,
        descending: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inst_gen += 1;
        let generation = self.inst_gen;
        self.instances_pending = Some(list.class);
        let list = list.clone();
        let work = platform::background(cx, move || list.sorted(col, descending));
        cx.spawn_in(window, async move |this, cx| {
            let list = Arc::new(work.await);
            let _ = this.update_in(cx, |this, window, cx| {
                if generation != this.inst_gen {
                    return;
                }
                this.instances_pending = None;
                this.set_instances(list, Anchor::Top, window, cx);
            });
        })
        .detach();
    }

    // ---- background work ----

    /// Reads every thread with its frames in the background (needs the full stage).
    fn compute_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let heap = self.heap.clone();
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = Threads::build(&heap);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn_in(window, async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.threads_seconds = Some(s);
                this.threads = Some(match r {
                    Ok(threads) => Ok(this.threads_arrived(threads, window, cx)),
                    Err(e) => Err(format!("The threads cannot be read: {e}").into()),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn threads_arrived(
        &mut self,
        threads: Threads,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ThreadTable> {
        let vh = self.hist.read(cx).scroll.viewport_h;
        let src = Arc::new(ThreadTree::new(self.heap.clone(), Arc::new(threads)));
        let table = cx.new(|cx| {
            let mut t = VTable::new(TreeModel::new(src), cx);
            t.scroll.viewport_h = vh;
            t
        });
        self.subs.push(cx.subscribe_in(
            &table,
            window,
            |this: &mut Self, _, e: &TableEvent, window, cx| {
                if let TableEvent::Object { action, target } = *e {
                    this.on_object(From::Main, action, target, window, cx);
                }
            },
        ));
        table
    }

    /// Builds the leak report in the background (needs the full stage).
    fn compute_leak_report(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let heap = self.heap.clone();
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = leak_report(&heap);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn_in(window, async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.leak_seconds = Some(s);
                this.leak = Some(match r {
                    Ok(lines) => {
                        this.leak_lines = lines.len();
                        let vh = this.hist.read(cx).scroll.viewport_h;
                        Ok(cx.new(|cx| {
                            let mut t = VTable::new(Lines { lines }, cx);
                            t.scroll.viewport_h = vh;
                            t
                        }))
                    }
                    Err(e) => Err(format!("The leak report failed: {e}").into()),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Rebuilds the histogram's rows for the current query in the background.
    pub(crate) fn requery(&mut self, anchor: Anchor, cx: &mut Context<Self>) {
        self.query_gen += 1;
        self.queries_pending += 1;
        let generation = self.query_gen;
        let (heap, q) = (self.heap.clone(), self.query.clone());
        let work = platform::background(cx, move || Histogram::build(heap, &q));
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

    // ---- tabs and focus ----

    fn tab_focus(&self, ix: usize, cx: &App) -> Option<gpui_kit::FocusHandle> {
        match ix {
            TAB_HISTOGRAM => Some(self.hist.read(cx).focus.clone()),
            TAB_DOMINATORS => self.dom.as_ref().map(|t| t.read(cx).focus.clone()),
            TAB_INSTANCES => self.instances.as_ref().map(|t| t.read(cx).focus.clone()),
            TAB_THREADS => match &self.threads {
                Some(Ok(t)) => Some(t.read(cx).focus.clone()),
                _ => None,
            },
            TAB_LEAKS => match &self.leak {
                Some(Ok(t)) => Some(t.read(cx).focus.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn set_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = ix;
        self.note = SharedString::default();
        // A table's body height is known after layout; give the new tab the height of the
        // tallest table laid out so far so its first frame lays out the right number of rows.
        let dom_vh = self
            .dom
            .as_ref()
            .map_or(0.0, |d| d.read(cx).scroll.viewport_h);
        let vh = self.hist.read(cx).scroll.viewport_h.max(dom_vh);
        // Only a table not laid out yet takes it: one laid out knows its own body's height.
        self.hist.update(cx, |t, _| {
            if t.scroll.viewport_h <= 0.0 {
                t.scroll.viewport_h = vh;
            }
        });
        if let Some(d) = &self.dom {
            d.update(cx, |t, _| {
                if t.scroll.viewport_h <= 0.0 {
                    t.scroll.viewport_h = vh;
                }
            });
        }
        if let Some(f) = self.tab_focus(ix, cx) {
            f.focus(window, cx);
        }
        cx.notify();
    }

    fn panel_tab(&mut self, tab: PanelTab, window: &mut Window, cx: &mut Context<Self>) {
        self.panel.update(cx, |p, cx| {
            p.set_tab(tab, cx);
            p.focus_table(window, cx);
        });
    }

    /// F6: between the tab's table and the panel's.
    fn switch_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let main = self.tab_focus(self.tab, cx);
        if main
            .as_ref()
            .is_some_and(|f| f.contains_focused(window, cx))
        {
            self.panel.update(cx, |p, cx| p.focus_table(window, cx));
        } else if let Some(f) = main {
            f.focus(window, cx);
        }
    }

    fn shows_panel(&self) -> bool {
        matches!(
            self.tab,
            TAB_HISTOGRAM | TAB_DOMINATORS | TAB_INSTANCES | TAB_THREADS
        )
    }

    // ---- rendering ----

    fn render_placeholder(text: impl Into<SharedString>, cx: &App) -> AnyElement {
        div()
            .size_full()
            .p_4()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text.into())
            .into_any_element()
    }

    /// What a view waiting for the full stage says.
    fn waiting(&self, what: &str, cx: &App) -> AnyElement {
        if let Some(e) = &self.full_error {
            return Self::render_placeholder(
                format!("{what} need the full stage, which failed: {e}"),
                cx,
            );
        }
        let step = self
            .full_step
            .as_ref()
            .map_or_else(String::new, |s| format!(" ({s})"));
        Self::render_placeholder(
            format!("{NEEDS_FULL}{step}\u{2026} {what} appear when they are ready."),
            cx,
        )
    }

    fn render_dominators(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.dom {
            Some(t) => t.clone().into_any_element(),
            None => self.waiting("The dominator tree and retained sizes", cx),
        }
    }

    fn render_leaks(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.leak {
            None if !self.heap.has_full() => self.waiting("The leak report and its suspects", cx),
            None => Self::render_placeholder("Building the leak report\u{2026}", cx),
            Some(Err(e)) => div()
                .p_4()
                .text_color(cx.theme().danger)
                .child(e.clone())
                .into_any_element(),
            Some(Ok(t)) => t.clone().into_any_element(),
        }
    }

    fn render_instances(&self, cx: &mut Context<Self>) -> AnyElement {
        match (&self.instances, self.instances_pending) {
            (Some(t), _) => t.clone().into_any_element(),
            (None, Some(c)) => Self::render_placeholder(
                format!(
                    "Listing the instances of {}\u{2026}",
                    self.heap.class_name(c)
                ),
                cx,
            ),
            (None, None) => Self::render_placeholder(
                "Choose \u{201c}List instances of the class\u{201d} on a histogram row or an \
                 object (Ctrl+I) to list its class's objects here, largest first.",
                cx,
            ),
        }
    }

    fn render_threads(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.threads {
            Some(Ok(t)) => t.clone().into_any_element(),
            Some(Err(e)) => Self::render_placeholder(e.clone(), cx),
            None if !self.heap.has_full() => {
                self.waiting("The threads and what their frames hold", cx)
            }
            None => Self::render_placeholder("Reading the threads and their stacks\u{2026}", cx),
        }
    }

    fn render_histogram(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_1()
                    .gap_2()
                    .child(
                        div()
                            .w(px(420.))
                            .child(Input::new(&self.filter).cleanable(true)),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if self.heap.has_full() {
                            SharedString::from(
                                "Reachable objects only (as MAT). Retained (min): objects of a \
                                 class not dominated by another of the same class.",
                            )
                        } else {
                            let step = self
                                .full_step
                                .as_ref()
                                .map_or_else(String::new, |s| format!(" ({s})"));
                            format!(
                                "All objects, reachable or not. {NEEDS_FULL}{step}\u{2026}: \
                                 reachable counts and retained sizes follow."
                            )
                            .into()
                        },
                    )),
            )
            .child(div().flex_1().min_h_0().child(self.hist.clone()))
            .into_any_element()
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
                        .w(px(LABEL_W))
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
        let pending = || {
            self.full_step
                .as_ref()
                .map_or_else(|| "computing".to_owned(), |s| format!("computing ({s})"))
        };
        let full_count = |v: Option<u64>| v.map_or_else(pending, group_digits);
        let full_bytes = |v: Option<u64>| {
            v.map_or_else(pending, |b| format!("{} ({})", group_digits(b), bytes(b)))
        };
        let stage = if h.has_full() {
            "full (graph, dominators, retained sizes, inbound references)".to_owned()
        } else if let Some(e) = &self.full_error {
            format!("graph; the full stage failed: {e}")
        } else {
            format!("graph; {}", pending())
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
            .child(section("Index"))
            .child(line(
                "Location",
                h.run
                    .index_dir
                    .as_ref()
                    .map_or_else(|| "in memory".into(), |d| d.display().to_string()),
            ))
            .child(line(
                "Size",
                h.run.index_bytes.map_or_else(
                    || "n/a".into(),
                    |b| format!("{} ({} bytes)", bytes(b), group_digits(b)),
                ),
            ))
            .child(line("Stage", stage))
            .child(section("Counts"))
            .child(line("Objects", group_digits(c.objects)))
            .child(line("Classes", group_digits(c.classes)))
            .child(line("Threads", group_digits(c.threads)))
            .child(line("GC roots", group_digits(c.gc_roots)))
            .child(line(
                "References (outbound)",
                group_digits(c.outbound_edges),
            ))
            .child(line(
                "References (inbound, reachable)",
                full_count(c.inbound_edges),
            ))
            .child(line("All bytes", full_bytes(Some(c.total_bytes))))
            .child(line("Reachable objects", full_count(c.reachable_objects)))
            .child(line("Reachable bytes", full_bytes(c.reachable_bytes)))
            .child(line(
                "Unreachable objects",
                full_count(c.unreachable_objects),
            ))
            .child(line("Unreachable bytes", full_bytes(c.unreachable_bytes)))
            .child(section(if h.run.built_graph || h.run.built_full {
                "Indexing (this run)"
            } else {
                "Indexing (when the index was built)"
            }));
        let mut total = 0.0;
        for (stage, s) in h.run.graph_times.iter().chain(&h.run.full_times) {
            total += s;
            col = col.child(line(&stage.replace('_', " "), seconds(*s)));
        }
        let m = self.memory.unwrap_or_default();
        let (anon, file) = (m.anon, m.file);
        col = col
            .child(line("total", seconds(total)))
            .child(line("opened in", seconds(h.run.open_seconds)))
            .child(line(
                "threads",
                self.threads_seconds.map_or_else(pending, seconds),
            ))
            .child(line(
                "leak report",
                self.leak_seconds.map_or_else(pending, seconds),
            ))
            .child(section("Memory"))
            .child(line(
                "Resident, allocated",
                anon.map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Resident, mapped files",
                file.map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Peak resident",
                m.peak.map_or_else(|| "n/a".into(), bytes),
            ));
        div()
            .size_full()
            .overflow_hidden()
            .child(col)
            .into_any_element()
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let dark = theme.mode.is_dark();
        let can_back = self.history_pos > 0;
        let can_forward = self.history_pos + 1 < self.history.len();
        let theme_button = self.theme_button.clone();
        h_flex()
            .justify_between()
            .pr_2()
            .child(
                TabBar::new("tabs")
                    .selected_index(self.tab)
                    .children(TAB_NAMES.map(|n| Tab::new().label(n)))
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.set_tab(*ix, window, cx);
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div().text_xs().text_color(theme.muted_foreground).child(
                            if self
                                .dom
                                .as_ref()
                                .is_some_and(|d| d.read(cx).model.revealing())
                            {
                                "Finding the object in the dominator tree\u{2026}".into()
                            } else {
                                self.note.clone()
                            },
                        ),
                    )
                    .child(
                        Button::new("back")
                            .ghost()
                            .label("\u{2190} Back")
                            .disabled(!can_back)
                            .tooltip("Previous object (Alt+Left)")
                            .on_click(cx.listener(|this, _, _, cx| this.back(cx))),
                    )
                    .child(
                        Button::new("forward")
                            .ghost()
                            .label("Forward \u{2192}")
                            .disabled(!can_forward)
                            .tooltip("Next object (Alt+Right)")
                            .on_click(cx.listener(|this, _, _, cx| this.forward(cx))),
                    )
                    .child(
                        div()
                            .on_prepaint(move |b, _, _| theme_button.set(Some(b)))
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
                    ),
            )
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyElement = match self.tab {
            TAB_HISTOGRAM => self.render_histogram(cx),
            TAB_DOMINATORS => self.render_dominators(cx),
            TAB_INSTANCES => self.render_instances(cx),
            TAB_THREADS => self.render_threads(cx),
            TAB_LEAKS => self.render_leaks(cx),
            _ => self.render_overview(cx),
        };
        let panel = self.shows_panel().then(|| self.panel.clone());
        v_flex()
            .size_full()
            .key_context("MainView")
            .on_action(cx.listener(|this, _: &Back, _, cx| this.back(cx)))
            .on_action(cx.listener(|this, _: &Forward, _, cx| this.forward(cx)))
            .on_action(
                cx.listener(|this, _: &ShowOverview, w, cx| this.set_tab(TAB_OVERVIEW, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowHistogram, w, cx| this.set_tab(TAB_HISTOGRAM, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowDominators, w, cx| this.set_tab(TAB_DOMINATORS, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowInstances, w, cx| this.set_tab(TAB_INSTANCES, w, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowThreads, w, cx| this.set_tab(TAB_THREADS, w, cx)))
            .on_action(cx.listener(|this, _: &ShowLeaks, w, cx| this.set_tab(TAB_LEAKS, w, cx)))
            .on_action(cx.listener(|this, _: &PanelOutgoing, w, cx| {
                this.panel_tab(PanelTab::Outgoing, w, cx);
            }))
            .on_action(cx.listener(|this, _: &PanelIncoming, w, cx| {
                this.panel_tab(PanelTab::Incoming, w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &PanelPath, w, cx| this.panel_tab(PanelTab::Path, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PanelFields, w, cx| this.panel_tab(PanelTab::Fields, w, cx)),
            )
            .on_action(cx.listener(|this, _: &SwitchFocus, w, cx| this.switch_focus(w, cx)))
            .on_action(cx.listener(|this, _: &FocusFilter, w, cx| {
                this.set_tab(TAB_HISTOGRAM, w, cx);
                this.filter.update(cx, |s, cx| s.focus(w, cx));
            }))
            .child(self.render_bar(cx))
            .child(div().flex_1().min_h_0().child(content))
            .when_some(panel, |d, p| {
                d.child(div().h(px(PANEL_H)).flex_shrink_0().child(p))
            })
    }
}

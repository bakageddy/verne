//! The main window once a dump's graph stage is open: the top bar (the dump, back and forward,
//! the go-to box, the settings menu), the sidebar of views, the tabs of the views opened, the
//! object panel under the views that list objects, and the status bar.
//!
//! Every view comes from the registry ([`crate::ui::registry::VIEWS`]): the sidebar lists the
//! registry's views; a tab is a view opened for an argument (nothing, a class, an object);
//! opening a view that is open focuses its tab. A view that needs the full stage opens at
//! once and waits in its tab until [`MainView::set_full`] brings the stage.
//!
//! "An object" is the unit of navigation: every table reports the object of its rows
//! ([`Target`]), and [`MainView::on_object`] turns an action on it (select, inspect, show in
//! the dominator tree, list its class's instances, ...) into a view change. The history
//! records the tabs and the objects shown; Back and Forward walk it across tabs.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, Icon, IconName, Sizable as _, h_flex,
    input::{Input, InputEvent, InputState},
    menu::{PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, DismissEvent, DragMoveEvent, Empty, Entity,
    FocusHandle, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyBinding,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, actions,
    anchored, deferred, div, px,
};

use crate::adapter::Heap;
use crate::data::Data;
use crate::format::{bytes, group_digits};
use crate::platform;
use crate::remote::Ask as _;
use crate::remote::asks::{ClassName, GoItem, GoMatches, ObjectFacts};
use crate::remote::dump::{DumpInfo, GetDumpInfo};
use crate::ui::body::{AnyBody, AnyTable, BodyEvent, DumpState, Memory};
use crate::ui::object_panel::{ClosePanel, NEEDS_FULL, ObjectPanel, PanelTab};
use crate::ui::registry::{self, Arg, Stage, ViewKind, ViewSpec};
use crate::ui::style::{
    self, PANEL_H, PANEL_MIN_H, RADIUS, SIDEBAR_FOLDED_W, SIDEBAR_W, SPLITTER_H, STATUSBAR_H,
    StateTone, TABBAR_H, TEXT_MD, TEXT_SM, TOPBAR_H, VIEW_MIN_H, centred_state, heading, key_cap,
    pal, sp,
};
use crate::ui::views::dominators::{DomTable, DominatorView};
use crate::ui::views::histogram::{HistTable, HistogramView};
use crate::ui::views::instances::{InstTable, InstancesView};
use crate::ui::views::leaks::LeakView;
use crate::ui::views::threads::{ThreadTable, ThreadsView};
use crate::ui::vtable::{ObjectAction, TableEvent, TableModel, Target};

/// Places remembered for Back.
const HISTORY: usize = 1000;
/// How often the status bar reads the process's memory.
const MEMORY_EVERY: Duration = Duration::from_secs(2);
/// How often views computing redraw their elapsed time.
const TICK: Duration = Duration::from_millis(500);

actions!(
    main_view,
    [
        Back,
        Forward,
        CloseTab,
        NextTab,
        PrevTab,
        GoTo,
        ToggleSidebar,
        TogglePanel,
        FocusSidebar,
        SidebarUp,
        SidebarDown,
        SidebarOpen,
        View1,
        View2,
        View3,
        View4,
        View5,
        View6,
        View7,
        View8,
        View9,
        PanelOutgoing,
        PanelIncoming,
        PanelPath,
        PanelFields,
        SwitchFocus,
        FocusFilter,
        ThemeMenu
    ]
);

/// Key bindings of the main window (context `MainView`, the sidebar's `Sidebar`).
pub(crate) fn bind_keys(cx: &mut App) {
    let ctx = Some("MainView");
    cx.bind_keys([
        KeyBinding::new("alt-left", Back, ctx),
        KeyBinding::new("alt-right", Forward, ctx),
        KeyBinding::new("ctrl-w", CloseTab, ctx),
        KeyBinding::new("cmd-w", CloseTab, ctx),
        KeyBinding::new("ctrl-tab", NextTab, ctx),
        KeyBinding::new("ctrl-shift-tab", PrevTab, ctx),
        KeyBinding::new("ctrl-k", GoTo, ctx),
        KeyBinding::new("cmd-k", GoTo, ctx),
        KeyBinding::new("ctrl-b", ToggleSidebar, ctx),
        KeyBinding::new("ctrl-j", TogglePanel, ctx),
        KeyBinding::new("cmd-j", TogglePanel, ctx),
        KeyBinding::new("ctrl-0", FocusSidebar, ctx),
        KeyBinding::new("ctrl-1", View1, ctx),
        KeyBinding::new("ctrl-2", View2, ctx),
        KeyBinding::new("ctrl-3", View3, ctx),
        KeyBinding::new("ctrl-4", View4, ctx),
        KeyBinding::new("ctrl-5", View5, ctx),
        KeyBinding::new("ctrl-6", View6, ctx),
        KeyBinding::new("ctrl-7", View7, ctx),
        KeyBinding::new("ctrl-8", View8, ctx),
        KeyBinding::new("ctrl-9", View9, ctx),
        KeyBinding::new("alt-o", PanelOutgoing, ctx),
        KeyBinding::new("alt-i", PanelIncoming, ctx),
        KeyBinding::new("alt-p", PanelPath, ctx),
        KeyBinding::new("alt-f", PanelFields, ctx),
        KeyBinding::new("f6", SwitchFocus, ctx),
        KeyBinding::new("ctrl-f", FocusFilter, ctx),
        KeyBinding::new("ctrl-shift-t", ThemeMenu, ctx),
        KeyBinding::new("up", SidebarUp, Some("Sidebar")),
        KeyBinding::new("down", SidebarDown, Some("Sidebar")),
        KeyBinding::new("enter", SidebarOpen, Some("Sidebar")),
        KeyBinding::new("space", SidebarOpen, Some("Sidebar")),
    ]);
}

/// Where an object event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum From {
    /// A tab's view: selecting a row shows its object in the panel.
    Main,
    /// The panel's own tables: selecting a row only selects it.
    Panel,
}

/// A place in the history: a tab, and the object the panel showed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    pub kind: ViewKind,
    pub arg: Arg,
    pub object: Option<u32>,
}

/// An open view.
pub(crate) struct Tab {
    /// Stable across reordering (element ids).
    pub id: u64,
    pub kind: ViewKind,
    pub arg: Arg,
    pub title: SharedString,
    /// The view; `None` while it waits for the full stage.
    pub body: Option<Rc<dyn AnyBody>>,
}

#[derive(Clone)]
struct SplitDrag;

pub(crate) struct MainView {
    pub state: Entity<DumpState>,
    pub tabs: Vec<Tab>,
    pub active: Option<usize>,
    next_tab: u64,
    pub panel: Entity<ObjectPanel>,
    /// The panel's height, as the splitter left it.
    pub panel_h: f32,
    /// The dump being opened or open as the baseline of the comparison views.
    pub baseline: Option<Baseline>,
    /// Dumps with an index (the start screen's recent list), offered as baselines.
    pub recent_dumps: Vec<PathBuf>,
    split_start: (Pixels, f32),
    content_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Tabs and objects visited, oldest first, and the position of the current one.
    pub history: Vec<Place>,
    pub history_pos: usize,
    /// Why an action did nothing (the status bar).
    pub note: SharedString,
    pub sidebar_open: bool,
    /// Whether the object panel may show. While it is closed a selection loads nothing into
    /// it (loading reads the dump); an explicit request to see an object opens it. Per window
    /// and per run: not saved in the config file.
    pub panel_open: bool,
    pub sidebar_focus: FocusHandle,
    /// The sidebar row the keys move (an index into [`registry::sidebar`]).
    pub sidebar_sel: usize,
    focus: FocusHandle,
    pub goto: Entity<InputState>,
    pub goto_results: Vec<GoItem>,
    pub goto_sel: usize,
    /// Searches sent and not back yet.
    pub goto_pending: usize,
    goto_gen: u64,
    pub goto_text: String,
    /// Where the theme button was last painted (the self-check clicks it; the theme menu
    /// opens under it from the keyboard).
    pub theme_button: Rc<Cell<Option<Bounds<Pixels>>>>,
    menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    /// Whether the open menu is the theme menu.
    theme_menu: bool,
    /// The tab strip's scroll (the active tab is scrolled into view).
    tab_scroll: gpui_kit::ScrollHandle,
    _subs: Vec<Subscription>,
}

/// A tab's title for an object whose label is `label`.
fn object_title(spec: &ViewSpec, label: &str) -> SharedString {
    if spec.kind == ViewKind::FindStrings {
        format!("Strings like {label}").into()
    } else {
        format!("{} of {label}", spec.title).into()
    }
}

/// The dump the comparison views compare the open one with (an earlier dump, usually).
pub(crate) struct Baseline {
    pub path: PathBuf,
    /// Its stages' steps, as its build reports them (its own progress).
    pub progress: crate::open::SharedProgress,
    cancel: verne_index::Cancel,
    /// Open with both stages.
    pub ready: bool,
    pub error: Option<SharedString>,
}

impl Drop for Baseline {
    /// A baseline let go (closed, replaced, its window's dump closed) stops its build.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl MainView {
    /// The main window of `heap`, read here (or through the `--remote` loopback).
    pub(crate) fn new(heap: Arc<Heap>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let info = GetDumpInfo.answer(&heap);
        let data = Data::of(heap.clone());
        Self::over(heap, data, info, window, cx)
    }

    /// The main window of the dump `info` describes, its views reading through `data`; `heap`
    /// is for the views that still read it directly.
    pub(crate) fn over(
        heap: Arc<Heap>,
        data: Data,
        info: DumpInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let panel = cx.new(|_| ObjectPanel::new(data.clone(), info.has_full));
        let state = cx.new(|_| DumpState {
            heap: heap.clone(),
            data,
            counts: info.counts,
            info,
            full_step: None,
            full_error: None,
            memory: None,
            baseline_open: false,
        });
        let goto = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Go to an object id, an 0x address or a class")
        });
        let subs = vec![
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
                &panel,
                window,
                |this: &mut Self, _, _: &ClosePanel, window, cx| {
                    this.set_panel_open(false, window, cx);
                },
            ),
            cx.subscribe_in(
                &goto,
                window,
                |this: &mut Self, state, e: &InputEvent, window, cx| match e {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        this.search(text, cx);
                    }
                    InputEvent::PressEnter { .. } => this.go_selected(window, cx),
                    _ => {}
                },
            ),
        ];
        let mut this = Self {
            state,
            tabs: Vec::new(),
            active: None,
            next_tab: 0,
            panel,
            panel_h: PANEL_H,
            baseline: None,
            recent_dumps: Vec::new(),
            split_start: (px(0.), PANEL_H),
            content_bounds: Rc::default(),
            history: Vec::new(),
            history_pos: 0,
            note: SharedString::default(),
            sidebar_open: true,
            panel_open: true,
            sidebar_focus: cx.focus_handle(),
            sidebar_sel: 0,
            focus: cx.focus_handle(),
            goto,
            goto_results: Vec::new(),
            goto_sel: 0,
            goto_pending: 0,
            goto_gen: 0,
            goto_text: String::new(),
            theme_button: Rc::default(),
            menu: None,
            theme_menu: false,
            tab_scroll: gpui_kit::ScrollHandle::new(),
            _subs: subs,
        };
        this.open_view(ViewKind::Overview, Arg::None, window, cx);
        if let Some(n) = style::take_theme_note(cx) {
            this.note = n;
        }
        Self::watch_memory(window, cx);
        Self::tick(window, cx);
        this
    }

    /// Whether a baseline is open (the comparison views are listed then).
    pub(crate) fn comparing(&self, cx: &App) -> bool {
        self.state.read(cx).baseline_open
    }

    /// Opens `path` as the baseline: both stages, through the same path as any dump (its index
    /// is built if missing), in the background with its own progress in the top bar.
    pub(crate) fn open_baseline(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_baseline(window, cx);
        let mut req = crate::open::Request::new(path.clone());
        if let Some(s) = cx.try_global::<crate::platform::Scripted>() {
            req.root.clone_from(&s.index_root);
        }
        let progress: crate::open::SharedProgress = Arc::default();
        self.baseline = Some(Baseline {
            path,
            progress: progress.clone(),
            cancel: req.cancel.clone(),
            ready: false,
            error: None,
        });
        let p = progress.clone();
        let work = platform::background(cx, move || crate::open::open_both(&req, &p));
        // The step shown while it opens.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let going = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        this.baseline.as_ref().is_some_and(|b| {
                            Arc::ptr_eq(&b.progress, &progress) && !b.ready && b.error.is_none()
                        })
                    })
                    .unwrap_or(false);
                if !going {
                    break;
                }
            }
        })
        .detach();
        let mine = self.baseline.as_ref().map(|b| b.progress.clone());
        cx.spawn_in(window, async move |this, cx| {
            let res: anyhow::Result<Heap> = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let same = matches!((&this.baseline, &mine), (Some(b), Some(m)) if Arc::ptr_eq(&b.progress, m));
                if !same {
                    return; // closed or replaced meanwhile
                }
                match res {
                    Ok(heap) => {
                        let heap = Arc::new(heap);
                        if let Some(b) = &mut this.baseline {
                            b.ready = true;
                        }
                        this.state.update(cx, |s, cx| {
                            s.data.set_baseline(Some(heap));
                            s.baseline_open = true;
                            cx.notify();
                        });
                        this.open_view(ViewKind::HistogramDiff, Arg::None, window, cx);
                    }
                    Err(e) => {
                        if let Some(b) = &mut this.baseline {
                            b.error = Some(format!("{e:#}").into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Closes the baseline and the comparison views (a build under way stops).
    pub(crate) fn close_baseline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Dropping it stops its build.
        self.baseline = None;
        if self.state.read(cx).baseline_open {
            self.state.update(cx, |s, cx| {
                s.data.set_baseline(None);
                s.baseline_open = false;
                cx.notify();
            });
        }
        while let Some(i) = self
            .tabs
            .iter()
            .position(|t| registry::spec(t.kind).group == Some(registry::Group::Comparison))
        {
            self.close_tab(i, window, cx);
        }
        cx.notify();
    }

    /// Asks for the baseline in the file dialog, then opens it (not in the browser, which has no
    /// local files).
    pub(crate) fn pick_baseline(window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(target_family = "wasm") {
            return;
        }
        let pick = platform::pick_dump(cx);
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Some(path)) = pick.await {
                let _ = this.update_in(cx, |this, window, cx| this.open_baseline(path, window, cx));
            }
        })
        .detach();
    }

    pub(crate) fn heap(&self, cx: &App) -> Arc<Heap> {
        self.state.read(cx).heap.clone()
    }

    /// Whether the open dump has its full stage.
    fn has_full(&self, cx: &App) -> bool {
        self.state.read(cx).info.has_full
    }

    /// Reads the process's memory every two seconds, off the UI thread: `smaps_rollup` walks
    /// every mapping, tens of milliseconds with a large index mapped, too slow for a frame.
    #[cfg(not(target_family = "wasm"))]
    fn watch_memory(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let read = cx.background_executor().spawn(async {
                    (
                        crate::metrics::rss_split(),
                        crate::metrics::peak_rss_bytes(),
                    )
                });
                let (split, peak) = read.await;
                let ok = this.update(cx, |this, cx| {
                    this.state.update(cx, |s, cx| {
                        s.memory = Some(Memory {
                            anon: split.map(|s| s.0),
                            file: split.map(|s| s.1),
                            peak,
                        });
                        cx.notify();
                    });
                });
                if ok.is_err() {
                    return;
                }
                cx.background_executor().timer(MEMORY_EVERY).await;
            }
        })
        .detach();
    }

    /// Asks the worker for its memory every two seconds: it holds the index, and a tab's
    /// memory ends at 4 GiB. A failed ask keeps the last figure; a server that cannot tell
    /// is not asked again.
    #[cfg(target_family = "wasm")]
    fn watch_memory(window: &mut Window, cx: &mut Context<Self>) {
        use crate::remote::dump::GetServerMemory;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(ask) = this.update(cx, |this, cx| {
                    this.state.read(cx).data.ask(GetServerMemory, cx)
                }) else {
                    return;
                };
                match ask.await {
                    Ok(Some(b)) => {
                        let ok = this.update(cx, |this, cx| {
                            this.state.update(cx, |s, cx| {
                                s.memory = Some(Memory {
                                    anon: Some(b),
                                    ..Memory::default()
                                });
                                cx.notify();
                            });
                        });
                        if ok.is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(_) => {}
                }
                cx.background_executor().timer(MEMORY_EVERY).await;
            }
        })
        .detach();
    }

    /// Redraws while something computes, so elapsed times move.
    fn tick(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let ok = this.update(cx, |this, cx| {
                    let building = {
                        let s = this.state.read(cx);
                        !s.info.has_full && s.full_error.is_none()
                    };
                    if building || this.active_busy(cx).is_some() {
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    // ---- the full stage ----

    /// Swaps in the full stage: views waiting for it open, the others fill in (keeping their
    /// scroll and selection), and the panel fills in.
    pub(crate) fn set_full(
        &mut self,
        heap: Arc<Heap>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |s, cx| {
            s.heap = heap.clone();
            s.data = s.data.of_stage(heap.clone());
            s.info = GetDumpInfo.answer(&heap);
            s.counts = s.info.counts;
            s.full_step = None;
            cx.notify();
        });
        let (data, full) = {
            let s = self.state.read(cx);
            (s.data.clone(), s.info.has_full)
        };
        self.panel.update(cx, |p, cx| p.set_heap(data, full, cx));
        for i in 0..self.tabs.len() {
            match self.tabs[i].body.clone() {
                Some(b) => b.set_heap(heap.clone(), window, cx),
                None => self.create_body(i, window, cx),
            }
        }
        if let Some(i) = self.active {
            self.focus_tab(i, window, cx);
        }
        cx.notify();
    }

    /// The step of the full stage running now (shown where views wait for it).
    pub(crate) fn set_full_step(&mut self, step: Option<SharedString>, cx: &mut Context<Self>) {
        if self.state.read(cx).full_step != step {
            self.panel.update(cx, |p, cx| {
                p.full_step.clone_from(&step);
                cx.notify();
            });
            self.state.update(cx, |s, cx| {
                s.full_step = step;
                cx.notify();
            });
            cx.notify();
        }
    }

    pub(crate) fn set_full_error(&mut self, e: SharedString, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.full_error = Some(e);
            s.full_step = None;
            cx.notify();
        });
        cx.notify();
    }

    // ---- tabs ----

    /// The tab of `kind` for `arg`, if open.
    pub(crate) fn tab_of(&self, kind: ViewKind, arg: Arg) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.kind == kind && t.arg == arg)
    }

    /// The active tab's view kind.
    pub(crate) fn active_kind(&self) -> Option<ViewKind> {
        self.active.and_then(|i| self.tabs.get(i)).map(|t| t.kind)
    }

    /// The view of the first tab of `kind`, as its own type.
    pub(crate) fn body_of<V: 'static>(&self, kind: ViewKind) -> Option<Entity<V>> {
        self.tabs.iter().filter(|t| t.kind == kind).find_map(|t| {
            t.body
                .as_ref()?
                .as_any()
                .downcast_ref::<Entity<V>>()
                .cloned()
        })
    }

    /// The view of the tab of `kind` opened for `arg`, as its own type.
    pub(crate) fn body_for<V: 'static>(&self, kind: ViewKind, arg: Arg) -> Option<Entity<V>> {
        let t = self.tabs.get(self.tab_of(kind, arg)?)?;
        t.body
            .as_ref()?
            .as_any()
            .downcast_ref::<Entity<V>>()
            .cloned()
    }

    /// The main table of the first tab of `kind`.
    pub(crate) fn table_of(&self, kind: ViewKind, cx: &App) -> Option<Rc<dyn AnyTable>> {
        self.tabs
            .iter()
            .filter(|t| t.kind == kind)
            .find_map(|t| t.body.as_ref()?.table(cx))
    }

    /// The active tab's main table.
    pub(crate) fn active_table(&self, cx: &App) -> Option<Rc<dyn AnyTable>> {
        let t = self.tabs.get(self.active?)?;
        t.body.as_ref()?.table(cx)
    }

    pub(crate) fn histogram(&self) -> Option<Entity<HistogramView>> {
        self.body_of::<HistogramView>(ViewKind::Histogram)
    }

    fn active_busy(&self, cx: &App) -> Option<SharedString> {
        let t = self.tabs.get(self.active?)?;
        t.body.as_ref()?.busy(cx)
    }

    /// Whether the active view waits for the full stage or computes.
    pub(crate) fn active_waiting(&self, cx: &App) -> bool {
        self.active
            .and_then(|i| self.tabs.get(i))
            .is_some_and(|t| t.body.as_ref().is_none_or(|b| b.busy(cx).is_some()))
    }

    /// Opens `kind` for `arg` (or focuses its tab) and records it in the history.
    pub(crate) fn open_view(
        &mut self,
        kind: ViewKind,
        arg: Arg,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let i = self.show_view(kind, arg, window, cx);
        self.record(Place {
            kind,
            arg,
            object: None,
        });
        i
    }

    /// Shows the tab of `kind` for `arg`, created if needed.
    fn show_view(
        &mut self,
        kind: ViewKind,
        arg: Arg,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let spec = registry::spec(kind);
        let i = if let Some(i) = self.tab_of(kind, arg) {
            i
        } else {
            self.next_tab += 1;
            self.tabs.push(Tab {
                id: self.next_tab,
                kind,
                arg,
                title: spec.title.into(),
                body: None,
            });
            self.title_tab(self.next_tab, spec, arg, cx);
            let i = self.tabs.len() - 1;
            if spec.needs == Stage::Graph || self.has_full(cx) {
                self.create_body(i, window, cx);
            }
            i
        };
        self.note = SharedString::default();
        self.active = Some(i);
        self.tab_scroll.scroll_to_item(i);
        if let Some(s) = registry::sidebar(self.comparing(cx)).position(|s| s.kind == kind) {
            self.sidebar_sel = s;
        }
        self.focus_tab(i, window, cx);
        cx.notify();
        i
    }

    /// Titles tab `id` with the name of its argument (at once with the index in this process).
    fn title_tab(&mut self, id: u64, spec: &'static ViewSpec, arg: Arg, cx: &mut Context<Self>) {
        fn set(this: &mut MainView, id: u64, title: SharedString, cx: &mut Context<MainView>) {
            if let Some(t) = this.tabs.iter_mut().find(|t| t.id == id) {
                t.title = title;
                cx.notify();
            }
        }
        let data = self.state.read(cx).data.clone();
        match arg {
            Arg::None => {}
            Arg::Class(class) => {
                data.ask_then(ClassName { class }, self, cx, move |this, name, cx| {
                    if let Ok(name) = name {
                        set(this, id, format!("{} of {name}", spec.title).into(), cx);
                    }
                });
            }
            Arg::Object(o) => data.ask_then(ObjectFacts { id: o }, self, cx, move |this, f, cx| {
                let label = f.map_or_else(|_| format!("object {o}"), |f| f.label);
                set(this, id, object_title(spec, &label), cx);
            }),
        }
    }

    fn create_body(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(i) else { return };
        let spec = registry::spec(tab.kind);
        // A table's height is known after layout: give a new one the height of a table laid
        // out so far so its first frame lays out the right number of rows.
        let vh = self
            .tabs
            .iter()
            .filter_map(|t| t.body.as_ref()?.table(cx))
            .map(|t| t.viewport_h(cx))
            .fold(0.0, f64::max);
        let body = (spec.open)(&self.state, tab.arg, window, cx);
        if vh > 0.0
            && let Some(t) = body.table(cx)
            && t.viewport_h(cx) <= 0.0
        {
            t.set_viewport_h(vh, cx);
        }
        // Lives as long as the view: closing the tab drops both.
        body.subscribe(window, cx).detach();
        if let Some(tab) = self.tabs.get_mut(i) {
            tab.body = Some(body);
        }
    }

    /// A view's event.
    pub(crate) fn on_body_event(
        &mut self,
        e: BodyEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match e {
            BodyEvent::Object { action, target } => {
                self.on_object(From::Main, action, target, window, cx);
            }
            BodyEvent::Changed => cx.notify(),
            BodyEvent::Open(kind) => {
                self.open_view(kind, Arg::None, window, cx);
            }
            BodyEvent::Compare => Self::pick_baseline(window, cx),
        }
    }

    /// Focuses tab `i`'s table (or the window, for a view without one).
    fn focus_tab(&self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self
            .tabs
            .get(i)
            .and_then(|t| t.body.as_ref())
            .and_then(|b| b.table(cx));
        match table {
            Some(t) => t.focus(cx).focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    pub(crate) fn activate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get(i) {
            let (kind, arg) = (t.kind, t.arg);
            self.open_view(kind, arg, window, cx);
        }
    }

    pub(crate) fn close_tab(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() {
            return;
        }
        self.tabs.remove(i);
        self.active = match self.active {
            _ if self.tabs.is_empty() => None,
            Some(a) if a > i => Some(a - 1),
            Some(a) if a == i => Some(i.min(self.tabs.len() - 1)),
            a => a,
        };
        if let Some(a) = self.active {
            self.focus_tab(a, window, cx);
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.tabs.len();
        if n == 0 {
            return;
        }
        let cur = self.active.unwrap_or(0);
        let next = (cur.cast_signed() + delta)
            .rem_euclid(n.cast_signed())
            .cast_unsigned();
        self.activate(next, window, cx);
    }

    fn open_nth(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = registry::sidebar(self.comparing(cx)).nth(n) {
            self.open_view(s.kind, Arg::None, window, cx);
        }
    }

    // ---- history ----

    fn record(&mut self, p: Place) {
        let cur = self.history.get(self.history_pos).copied();
        match cur {
            Some(c) if c == p => return,
            // A tab opened, then an object shown in it: one place.
            Some(c) if c.kind == p.kind && c.arg == p.arg && c.object.is_none() => {
                self.history[self.history_pos] = p;
                return;
            }
            // Going back to a tab already recorded with an object keeps that object.
            Some(c) if c.kind == p.kind && c.arg == p.arg && p.object.is_none() => return,
            _ => {}
        }
        if !self.history.is_empty() {
            self.history.truncate(self.history_pos + 1);
        }
        self.history.push(p);
        if self.history.len() > HISTORY {
            self.history.remove(0);
        }
        self.history_pos = self.history.len() - 1;
    }

    /// The object the panel shows, as the history has it.
    pub(crate) fn current(&self) -> Option<u32> {
        self.history.get(self.history_pos).and_then(|p| p.object)
    }

    pub(crate) fn can_back(&self) -> bool {
        self.history_pos > 0
    }

    pub(crate) fn can_forward(&self) -> bool {
        self.history_pos + 1 < self.history.len()
    }

    pub(crate) fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_back() {
            self.history_pos -= 1;
            self.go_history(window, cx);
        }
    }

    pub(crate) fn forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_forward() {
            self.history_pos += 1;
            self.go_history(window, cx);
        }
    }

    fn go_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.history.get(self.history_pos).copied() else {
            return;
        };
        self.show_view(p.kind, p.arg, window, cx);
        // A step in the history is not a request to see the object: a closed panel stays
        // closed and empty.
        if let Some(id) = p.object
            && self.panel_open
        {
            self.panel.update(cx, |panel, cx| panel.show(id, cx));
        }
        cx.notify();
    }

    // ---- objects ----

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
            ObjectAction::Select => self.select(target.object, cx),
            ObjectAction::Inspect => self.inspect(target.object, cx),
            ObjectAction::ShowInDominatorTree => {
                self.show_in_dominator_tree(target.object, window, cx);
            }
            ObjectAction::ListInstances => match target.class {
                Some(c) => self.list_instances(c, window, cx),
                None => self.note = "That object has no class".into(),
            },
            ObjectAction::Collections => match target.class {
                Some(class) => {
                    let data = self.state.read(cx).data.clone();
                    data.ask_then_in(
                        ClassName { class },
                        self,
                        window,
                        cx,
                        move |this, name, window, cx| match name {
                            Ok(name) => {
                                // Array classes go to the arrays view, the others to the
                                // collections view.
                                let kind = if name.ends_with("[]") {
                                    ViewKind::Arrays
                                } else {
                                    ViewKind::Collections
                                };
                                this.open_view(kind, Arg::Class(class), window, cx);
                            }
                            Err(e) => this.failed(&e, cx),
                        },
                    );
                }
                None => self.note = "That object has no class".into(),
            },
            ObjectAction::StringsWithText => {
                let (data, id) = (self.state.read(cx).data.clone(), target.object);
                data.ask_then_in(
                    ObjectFacts { id },
                    self,
                    window,
                    cx,
                    move |this, facts, window, cx| match facts {
                        Ok(f) if f.class_name.as_deref() == Some("java.lang.String") => {
                            this.open_view(ViewKind::FindStrings, Arg::Object(id), window, cx);
                        }
                        Ok(_) => {
                            this.note = "That object is not a string".into();
                            cx.notify();
                        }
                        Err(e) => this.failed(&e, cx),
                    },
                );
            }
            ObjectAction::PathsFromRoots => {
                self.inspect(target.object, cx);
                self.panel_tab(PanelTab::Path, window, cx);
            }
            ObjectAction::CopyAddress => {
                let data = self.state.read(cx).data.clone();
                let id = target.object;
                data.ask_then(ObjectFacts { id }, self, cx, |this, facts, cx| {
                    let address = facts.map_or(0, |f| f.address);
                    platform::copy_text(cx, format!("{address:#x}"));
                    this.note = "Copied the address".into();
                    cx.notify();
                });
            }
            ObjectAction::CopyClassName => {
                let data = self.state.read(cx).data.clone();
                match target.class {
                    Some(class) => {
                        data.ask_then(ClassName { class }, self, cx, |this, name, cx| {
                            this.copy_class(name.map(Some), cx);
                        });
                    }
                    None => data.ask_then(
                        ObjectFacts { id: target.object },
                        self,
                        cx,
                        |this, facts, cx| {
                            this.copy_class(facts.map(|f| f.class_name), cx);
                        },
                    ),
                }
            }
            ObjectAction::RetainedSet | ObjectAction::ImmediateDominators => {
                let kind = if action == ObjectAction::RetainedSet {
                    ViewKind::RetainedSet
                } else {
                    ViewKind::ImmediateDominators
                };
                // A class row stands for the class's instances; any other for its object.
                let arg = if target.class == Some(target.object) {
                    Arg::Class(target.object)
                } else {
                    Arg::Object(target.object)
                };
                self.open_view(kind, arg, window, cx);
            }
        }
        cx.notify();
    }

    /// Shows `id` in the object panel, opening it if it is closed (an explicit request to see
    /// the object), and records it in the history.
    pub(crate) fn inspect(&mut self, id: u32, cx: &mut Context<Self>) {
        self.panel_open = true;
        self.select(id, cx);
    }

    /// A row selected: records `id` in the history and shows it in the panel if the panel is
    /// open. A closed panel stays closed and loads nothing.
    fn select(&mut self, id: u32, cx: &mut Context<Self>) {
        if let Some(t) = self.active.and_then(|i| self.tabs.get(i)) {
            let (kind, arg) = (t.kind, t.arg);
            self.record(Place {
                kind,
                arg,
                object: Some(id),
            });
        }
        if self.panel_open {
            self.panel.update(cx, |p, cx| p.show(id, cx));
        }
        cx.notify();
    }

    /// Opens or closes the object panel (Ctrl+J, the top bar's button, the panel's close
    /// button). Opening shows the object selected in the active view, which a closed panel
    /// did not load; with none it keeps what it showed last. Closing moves the focus out of
    /// the panel, to the view's table, so the keys keep working.
    pub(crate) fn set_panel_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if open == self.panel_open {
            return;
        }
        if open {
            self.panel_open = true;
            if let Some(id) = self.selected_object(cx) {
                self.panel.update(cx, |p, cx| p.show(id, cx));
            }
        } else {
            let had_focus = self.panel.read(cx).has_focus(window, cx);
            self.panel_open = false;
            if had_focus {
                match self.active_table(cx).map(|t| t.focus(cx)) {
                    Some(f) => f.focus(window, cx),
                    None => self.focus.focus(window, cx),
                }
            }
        }
        cx.notify();
    }

    /// Copies a class name (`None`: the object has no class).
    fn copy_class(&mut self, name: Result<Option<String>, String>, cx: &mut Context<Self>) {
        match name {
            Ok(Some(name)) => {
                platform::copy_text(cx, name);
                self.note = "Copied the class name".into();
            }
            Ok(None) => self.note = "That object has no class".into(),
            Err(e) => self.note = e.into(),
        }
        cx.notify();
    }

    /// Notes a question the index could not answer.
    fn failed(&mut self, why: &str, cx: &mut Context<Self>) {
        self.note = why.to_owned().into();
        cx.notify();
    }

    /// Opens the dominator tree expanded down to `id`, selected.
    pub(crate) fn show_in_dominator_tree(
        &mut self,
        id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_view(ViewKind::Dominators, Arg::None, window, cx);
        if !self.has_full(cx) {
            self.note = format!("{NEEDS_FULL}\u{2026}").into();
            return;
        }
        let revealed = self
            .body_of::<DominatorView>(ViewKind::Dominators)
            .is_some_and(|d| d.update(cx, |d, cx| d.reveal(id, cx)));
        if !revealed {
            self.note = "Not in the dominator tree: the object is unreachable".into();
        }
    }

    /// Opens the instances of `class` in a tab of their own.
    pub(crate) fn list_instances(
        &mut self,
        class: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_view(ViewKind::Instances, Arg::Class(class), window, cx);
    }

    /// The object the active view stands on: the history's current place when it is in this
    /// view (what an open panel would show, after Back and Forward too, and in views without a
    /// table such as the overview's chart), else the row selected in the view's table.
    fn selected_object(&self, cx: &App) -> Option<u32> {
        let tab = self.active.and_then(|i| self.tabs.get(i))?;
        let here = self
            .history
            .get(self.history_pos)
            .filter(|p| p.kind == tab.kind && p.arg == tab.arg)
            .and_then(|p| p.object);
        here.or_else(|| {
            let t = self.active_table(cx)?;
            t.target(t.selected(cx)?, cx).map(|t| t.object)
        })
    }

    /// Ctrl+J and the top bar's button. Under a view that does not list objects (the button is
    /// disabled there) it does nothing, rather than change a state nothing on screen shows.
    pub(crate) fn toggle_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shows_panel() {
            self.set_panel_open(!self.panel_open, window, cx);
        }
    }

    /// Alt+O, I, P, F: a tab of the panel, opening the panel if it is closed.
    fn panel_tab(&mut self, tab: PanelTab, window: &mut Window, cx: &mut Context<Self>) {
        self.set_panel_open(true, window, cx);
        self.panel.update(cx, |p, cx| {
            p.set_tab(tab, cx);
            p.focus_table(window, cx);
        });
    }

    /// Whether the active view lists objects (and is there: not waiting for the full stage).
    fn shows_panel(&self) -> bool {
        self.active
            .and_then(|i| self.tabs.get(i))
            .is_some_and(|t| t.body.is_some() && registry::spec(t.kind).panel)
    }

    /// Whether the panel is on screen: open, under a view that lists objects, once it has an
    /// object to show (until then the view takes the whole height).
    pub(crate) fn panel_visible(&self, cx: &App) -> bool {
        self.panel_open && self.shows_panel() && self.panel.read(cx).subject.is_some()
    }

    /// F6: the sidebar, the view's table, the panel's table, in turn.
    fn switch_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let main = self.active_table(cx).map(|t| t.focus(cx));
        let in_main = main
            .as_ref()
            .is_some_and(|f| f.contains_focused(window, cx));
        let in_sidebar = self.sidebar_focus.contains_focused(window, cx);
        if in_sidebar {
            match main {
                Some(f) => f.focus(window, cx),
                None => self.focus.focus(window, cx),
            }
        } else if in_main && self.panel_visible(cx) {
            self.panel.update(cx, |p, cx| p.focus_table(window, cx));
        } else {
            self.focus_sidebar(window, cx);
        }
        cx.notify();
    }

    fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.sidebar_focus.focus(window, cx);
        cx.notify();
    }

    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self
            .active
            .and_then(|i| self.tabs.get(i))
            .and_then(|t| t.body.clone());
        if body.is_some_and(|b| b.focus_filter(window, cx)) {
            return;
        }
        self.open_view(ViewKind::Histogram, Arg::None, window, cx);
        if let Some(h) = self.histogram() {
            h.update(cx, |h, cx| {
                crate::ui::body::Body::focus_filter(h, window, cx);
            });
        }
    }

    // ---- go to ----

    /// Looks `text` up in the background: an object id, an address, or class names containing
    /// it (the class table, not the objects).
    pub(crate) fn search(&mut self, text: String, cx: &mut Context<Self>) {
        self.goto_gen += 1;
        let generation = self.goto_gen;
        self.goto_text.clone_from(&text);
        if text.trim().is_empty() {
            self.goto_results.clear();
            cx.notify();
            return;
        }
        self.goto_pending += 1;
        let work = self.state.read(cx).data.ask(GoMatches { text }, cx);
        cx.spawn(async move |this, cx| {
            let found = work.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.goto_pending -= 1;
                if generation == this.goto_gen {
                    this.goto_results = found;
                    this.goto_sel = 0;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Shows `id` in the object panel (opening the histogram when no view shows the panel).
    fn go_to_panel(&mut self, id: u32, window: &mut Window, cx: &mut Context<Self>) {
        if !self.shows_panel() {
            self.open_view(ViewKind::Histogram, Arg::None, window, cx);
        }
        self.inspect(id, cx);
    }

    fn go_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.goto_results.get(self.goto_sel).cloned() else {
            if self.goto_pending == 0 && !self.goto_text.trim().is_empty() {
                self.note = "Nothing matches".into();
                cx.notify();
            }
            return;
        };
        self.go(&item, window, cx);
    }

    /// Opens a go-to match: an object in the dominator tree (or the panel, before the full
    /// stage), a class's instances.
    pub(crate) fn go(&mut self, item: &GoItem, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_results.clear();
        self.goto_text.clear();
        self.goto.update(cx, |s, cx| s.set_value("", window, cx));
        match *item {
            GoItem::Class { id, .. } => self.list_instances(id, window, cx),
            GoItem::Object { id, .. } => {
                if self.has_full(cx) {
                    let data = self.state.read(cx).data.clone();
                    data.ask_then_in(
                        ObjectFacts { id },
                        self,
                        window,
                        cx,
                        move |this, facts, window, cx| {
                            if facts.is_ok_and(|f| f.dominated) {
                                this.show_in_dominator_tree(id, window, cx);
                            } else {
                                this.go_to_panel(id, window, cx);
                            }
                            cx.notify();
                        },
                    );
                } else {
                    self.go_to_panel(id, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn goto_keys(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.goto_results.len();
        match e.keystroke.key.as_str() {
            "down" if n > 0 => self.goto_sel = (self.goto_sel + 1) % n,
            "up" if n > 0 => self.goto_sel = (self.goto_sel + n - 1) % n,
            "escape" => {
                self.goto_results.clear();
                self.goto.update(cx, |s, cx| s.set_value("", window, cx));
                if let Some(a) = self.active {
                    self.focus_tab(a, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ---- theme ----

    /// Puts `choice` in force for the whole window and remembers it in the config file.
    pub(crate) fn set_theme(
        &mut self,
        choice: style::Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        style::apply_theme(choice, window.appearance(), cx);
        if let Err(e) = platform::save_theme(cx, choice.id()) {
            self.note = format!("The theme could not be saved: {e:#}").into();
        }
        cx.notify();
    }

    /// Whether the theme menu is open (the self-check).
    pub(crate) fn theme_menu_open(&self) -> bool {
        self.menu.is_some() && self.theme_menu
    }

    /// The theme menu, at `at` (under the theme button from the keyboard): "Follow system",
    /// then every theme by family, the one asked for checked.
    fn open_theme_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let choice = style::theme_choice(cx);
        let menu = PopupMenu::build(window, cx, move |mut menu, _, _| {
            let item = |menu: PopupMenu, label: &'static str, c: style::Choice| {
                let this = this.clone();
                menu.item(PopupMenuItem::new(label).checked(choice == c).on_click(
                    move |_, window, cx| {
                        let _ = this.update(cx, |t, cx| t.set_theme(c, window, cx));
                    },
                ))
            };
            menu = item(menu, "Follow system", style::Choice::System);
            let mut family = "";
            for (i, t) in style::THEMES.iter().enumerate() {
                if t.family != family {
                    family = t.family;
                    menu = menu
                        .item(PopupMenuItem::separator())
                        .item(PopupMenuItem::label(family));
                }
                menu = item(menu, t.name, style::Choice::Named(i));
            }
            menu.max_h(px(640.))
        });
        self.show_menu(menu, at, true, window, cx);
    }

    /// The theme menu from the keyboard, under the theme button.
    fn theme_menu_from_keys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.theme_button.get().map_or_else(
            || Point::new(window.bounds().size.width - px(240.), px(TOPBAR_H)),
            |b| b.bottom_left(),
        );
        self.open_theme_menu(at, window, cx);
    }

    /// Shows sizes in tables as exact bytes or in binary units: every table formats its rows
    /// again.
    pub(crate) fn set_binary_sizes(&mut self, on: bool, cx: &mut Context<Self>) {
        crate::format::set_binary_sizes(on);
        let tables: Vec<Rc<dyn AnyTable>> = self
            .tabs
            .iter()
            .filter_map(|t| t.body.as_ref()?.table(cx))
            .collect();
        for t in tables {
            t.reformat(cx);
        }
        self.panel.update(cx, ObjectPanel::reformat);
        cx.notify();
    }

    fn open_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let comparing = self.baseline.is_some();
        let run = &self.state.read(cx).info.run;
        let current = run.path.clone();
        let recent: Vec<PathBuf> = self
            .recent_dumps
            .iter()
            .filter(|p| **p != current)
            .cloned()
            .collect();
        let menu = PopupMenu::build(window, cx, move |mut menu, _, _| {
            let this2 = this.clone();
            let this3 = this.clone();
            let this4 = this.clone();
            let this5 = this.clone();
            let binary = crate::format::binary_sizes();
            // The baseline is a local file, which the browser does not have.
            if !cfg!(target_family = "wasm") {
                menu = menu.item(
                    PopupMenuItem::new("Compare with another dump\u{2026}").on_click(
                        move |_, window, cx| {
                            let _ = this4.update(cx, |_, cx| Self::pick_baseline(window, cx));
                        },
                    ),
                );
            }
            for r in recent.iter().take(5) {
                let this = this.clone();
                let path = r.clone();
                let name = path
                    .file_name()
                    .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
                menu = menu.item(PopupMenuItem::new(format!("Compare with {name}")).on_click(
                    move |_, window, cx| {
                        let p = path.clone();
                        let _ = this.update(cx, |t, cx| t.open_baseline(p, window, cx));
                    },
                ));
            }
            if comparing {
                menu = menu.item(PopupMenuItem::new("Close the baseline").on_click(
                    move |_, window, cx| {
                        let _ = this5.update(cx, |t, cx| t.close_baseline(window, cx));
                    },
                ));
            }
            menu.item(PopupMenuItem::separator())
                .item(
                    PopupMenuItem::new("Sizes in binary units (KiB, MiB)")
                        .checked(binary)
                        .on_click(move |_, _, cx| {
                            let _ = this3.update(cx, |t, cx| t.set_binary_sizes(!binary, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new("Fold the sidebar")
                        .checked(false)
                        .on_click(move |_, _, cx| {
                            let _ = this2.update(cx, |t, cx| {
                                t.sidebar_open = !t.sidebar_open;
                                cx.notify();
                            });
                        }),
                )
        });
        self.show_menu(menu, at, false, window, cx);
    }

    fn show_menu(
        &mut self,
        menu: Entity<PopupMenu>,
        at: Point<Pixels>,
        theme: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sub = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
            this.menu = None;
            if let Some(a) = this.active {
                this.focus_tab(a, window, cx);
            }
            cx.notify();
        });
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.menu = Some((menu, at, sub));
        self.theme_menu = theme;
        cx.notify();
    }

    // ---- the views, as the self-check and the shots tour reach them ----

    /// Opens a sidebar view.
    /// Shows the last tab of `kind` opened (for a kind that takes an argument), or opens it.
    pub(crate) fn set_tab(&mut self, kind: ViewKind, window: &mut Window, cx: &mut Context<Self>) {
        let arg = self
            .tabs
            .iter()
            .rev()
            .find(|t| t.kind == kind)
            .map_or(Arg::None, |t| t.arg);
        self.open_view(kind, arg, window, cx);
    }

    pub(crate) fn hist_table(&self, cx: &App) -> Option<Entity<HistTable>> {
        Some(self.histogram()?.read(cx).table.clone())
    }

    pub(crate) fn dom_table(&self, cx: &App) -> Option<Entity<DomTable>> {
        Some(
            self.body_of::<DominatorView>(ViewKind::Dominators)?
                .read(cx)
                .table
                .clone(),
        )
    }

    /// Histogram queries in flight, and one while its table swaps new rows in.
    pub(crate) fn queries_pending(&self, cx: &App) -> usize {
        self.histogram().map_or(0, |h| {
            let h = h.read(cx);
            h.queries_pending + usize::from(TableModel::busy(&h.table.read(cx).model).is_some())
        })
    }

    /// The instance view of the active tab, else the first one open.
    pub(crate) fn instances_view(&self) -> Option<Entity<InstancesView>> {
        let active = self
            .active
            .and_then(|i| self.tabs.get(i))
            .filter(|t| t.kind == ViewKind::Instances)
            .and_then(|t| {
                t.body
                    .as_ref()?
                    .as_any()
                    .downcast_ref::<Entity<InstancesView>>()
                    .cloned()
            });
        active.or_else(|| self.body_of::<InstancesView>(ViewKind::Instances))
    }

    pub(crate) fn inst_table(&self, cx: &App) -> Option<Entity<InstTable>> {
        self.instances_view()?.read(cx).table_entity().cloned()
    }

    /// Whether an instance list is being listed or sorted.
    pub(crate) fn instances_pending(&self, cx: &App) -> bool {
        self.instances_view()
            .is_some_and(|v| v.read(cx).pending.is_some())
    }

    pub(crate) fn threads_table(&self, cx: &App) -> Option<Entity<ThreadTable>> {
        self.body_of::<ThreadsView>(ViewKind::Threads)?
            .read(cx)
            .table
            .done()
            .cloned()
    }

    pub(crate) fn leak_view(&self) -> Option<Entity<LeakView>> {
        self.body_of::<LeakView>(ViewKind::LeakReport)
    }

    // ---- rendering ----

    fn icon_button(
        id: &'static str,
        icon: IconName,
        enabled: bool,
        cx: &App,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let p = pal(cx);
        div()
            .id(id)
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(RADIUS))
            .text_color(if enabled {
                p.text_muted
            } else {
                p.border_strong
            })
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(p.hover).text_color(p.text))
            })
            .child(Icon::new(icon).size(px(16.)))
    }

    #[allow(clippy::too_many_lines)] // the bar's parts, left to right
    /// The baseline in the top bar: its name and its step while it opens, a button to close it.
    fn render_baseline(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let b = self.baseline.as_ref()?;
        let p = pal(cx);
        let name = b
            .path
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        let state: SharedString = match (&b.error, b.ready) {
            (Some(_), _) => "could not be opened".into(),
            (None, true) => "baseline".into(),
            (None, false) => {
                let step = crate::open::Progress::current(&b.progress).map_or_else(
                    || "opening".to_owned(),
                    |(s, t)| format!("{} {:.0} s", s.replace('_', " "), t.elapsed().as_secs_f64()),
                );
                format!("baseline: {step}\u{2026}").into()
            }
        };
        let tip: SharedString = match &b.error {
            Some(e) => format!("{}: {e}", b.path.display()).into(),
            None => format!("Compared with {}", b.path.display()).into(),
        };
        Some(
            h_flex()
                .id("baseline")
                .min_w_0()
                .gap(px(sp::S))
                .px(px(sp::S))
                .py(px(2.))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_muted)
                        .whitespace_nowrap()
                        .child("vs"),
                )
                .child(
                    div()
                        .text_size(px(TEXT_MD))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(name),
                )
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(if b.error.is_some() {
                            p.danger
                        } else {
                            p.text_muted
                        })
                        .whitespace_nowrap()
                        .child(state),
                )
                .child(
                    Self::icon_button("close-baseline", IconName::Close, true, cx)
                        .tooltip(|w, cx| Tooltip::new("Close the baseline").build(w, cx))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_baseline(window, cx)),
                        ),
                )
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx)),
        )
    }

    #[allow(clippy::too_many_lines)] // the bar's parts, in display order
    fn render_topbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = pal(cx);
        let run = &self.state.read(cx).info.run;
        let name = run
            .path
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        let size = bytes(run.file_bytes);
        let full_path: SharedString = run.path.display().to_string().into();
        let theme_button = self.theme_button.clone();
        let dark = pal(cx).dark;
        let results = self.render_goto_results(cx);
        h_flex()
            .h(px(TOPBAR_H))
            .flex_shrink_0()
            .px(px(sp::M))
            .gap(px(sp::S))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .child(
                Self::icon_button(
                    "sidebar-toggle",
                    if self.sidebar_open {
                        IconName::PanelLeftClose
                    } else {
                        IconName::PanelLeftOpen
                    },
                    true,
                    cx,
                )
                .tooltip(|w, cx| Tooltip::new("Fold or unfold the sidebar (Ctrl+B)").build(w, cx))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sidebar_open = !this.sidebar_open;
                    cx.notify();
                })),
            )
            .child(
                Self::icon_button(
                    "panel-toggle",
                    // The kit has no panel-bottom-close: the plain bottom-panel icon stands for
                    // "close" as PanelLeftClose does for the sidebar.
                    if self.panel_open {
                        IconName::PanelBottom
                    } else {
                        IconName::PanelBottomOpen
                    },
                    self.shows_panel(),
                    cx,
                )
                .tooltip(|w, cx| {
                    Tooltip::new("Show or hide the object panel (Ctrl+J)").build(w, cx)
                })
                .on_click(cx.listener(|this, _, window, cx| this.toggle_panel(window, cx))),
            )
            .child(
                h_flex()
                    .id("dump-name")
                    .min_w_0()
                    .gap(px(sp::M))
                    .px(px(sp::S))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(TEXT_MD))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .whitespace_nowrap()
                            .child(size),
                    )
                    .tooltip(move |w, cx| Tooltip::new(full_path.clone()).build(w, cx)),
            )
            .children(self.render_baseline(cx))
            .child(div().w(px(sp::M)))
            .child(
                Self::icon_button("back", IconName::ArrowLeft, self.can_back(), cx)
                    .tooltip(|w, cx| Tooltip::new("Back (Alt+Left)").build(w, cx))
                    .on_click(cx.listener(|this, _, window, cx| this.back(window, cx))),
            )
            .child(
                Self::icon_button("forward", IconName::ArrowRight, self.can_forward(), cx)
                    .tooltip(|w, cx| Tooltip::new("Forward (Alt+Right)").build(w, cx))
                    .on_click(cx.listener(|this, _, window, cx| this.forward(window, cx))),
            )
            .child(
                h_flex().flex_1().justify_center().child(
                    div()
                        .relative()
                        .w(px(440.))
                        .capture_key_down(cx.listener(Self::goto_keys))
                        .child(
                            Input::new(&self.goto)
                                .small()
                                .prefix(
                                    Icon::new(IconName::Search)
                                        .size(px(14.))
                                        .text_color(p.text_faint),
                                )
                                .suffix(key_cap("Ctrl K", p))
                                .cleanable(false),
                        )
                        .children(results),
                ),
            )
            .child(
                div()
                    .on_prepaint(move |b, _, _| theme_button.set(Some(b)))
                    .child(
                        Self::icon_button(
                            "theme",
                            if dark { IconName::Sun } else { IconName::Moon },
                            true,
                            cx,
                        )
                        .tooltip(|w, cx| Tooltip::new("Theme (Ctrl+Shift+T)").build(w, cx))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, e: &MouseDownEvent, window, cx| {
                                // The menu keeps the focus (its keys work at once).
                                cx.stop_propagation();
                                this.open_theme_menu(e.position, window, cx);
                            }),
                        ),
                    ),
            )
            .child(
                Self::icon_button("settings", IconName::Settings, true, cx)
                    .tooltip(|w, cx| Tooltip::new("Comparison and layout").build(w, cx))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, window, cx| {
                            this.open_menu(e.position, window, cx);
                        }),
                    ),
            )
    }

    fn render_goto_results(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.goto_text.trim().is_empty() {
            return None;
        }
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let rows: Vec<AnyElement> = if self.goto_results.is_empty() {
            vec![
                div()
                    .px(px(sp::M))
                    .py(px(sp::S))
                    .text_color(p.text_muted)
                    .child(if self.goto_pending > 0 {
                        "Looking\u{2026}"
                    } else {
                        "No object or class matches"
                    })
                    .into_any_element(),
            ]
        } else {
            self.goto_results
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let (kind, text, hint) = match item {
                        GoItem::Object { label, .. } => {
                            (style::Kind::Instance, label.clone(), "open the object")
                        }
                        GoItem::Class { name, .. } => {
                            (style::Kind::Class, name.clone(), "list instances")
                        }
                    };
                    let item = item.clone();
                    h_flex()
                        .id(("goto", i))
                        .h(px(28.))
                        .px(px(sp::M))
                        .gap(px(sp::M))
                        .rounded(px(RADIUS))
                        .cursor_pointer()
                        .when(i == self.goto_sel, |d| d.bg(p.selected))
                        .hover(|s| s.bg(p.hover))
                        .child(style::marker(kind, p, &mono))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(style::name_runs(text, p)),
                        )
                        .child(
                            div()
                                .text_size(px(TEXT_SM))
                                .text_color(p.text_faint)
                                .child(hint),
                        )
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.go(&item, window, cx)),
                        )
                        .into_any_element()
                })
                .collect()
        };
        Some(
            deferred(
                anchored().child(
                    v_flex()
                        .occlude()
                        .mt(px(34.))
                        .w(px(440.))
                        .p(px(sp::S))
                        .bg(p.raised)
                        .border_1()
                        .border_color(p.border_strong)
                        .rounded(px(style::RADIUS_LG))
                        .text_size(px(TEXT_MD))
                        .children(rows),
                ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = pal(cx);
        let open = self.sidebar_open;
        let active = self.active_kind();
        let focused = self.sidebar_focus.is_focused(window);
        let waiting = !self.has_full(cx);
        let mut col = v_flex()
            .id("sidebar")
            .track_focus(&self.sidebar_focus)
            .key_context("Sidebar")
            .w(px(if open { SIDEBAR_W } else { SIDEBAR_FOLDED_W }))
            .flex_shrink_0()
            .h_full()
            .py(px(sp::M))
            .px(px(sp::S + 2.))
            .gap(px(1.))
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .on_action(cx.listener(|this, _: &SidebarUp, _, cx| {
                this.sidebar_sel = this.sidebar_sel.saturating_sub(1);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SidebarDown, _, cx| {
                let n = registry::sidebar(this.comparing(cx)).count();
                this.sidebar_sel = (this.sidebar_sel + 1).min(n.saturating_sub(1));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SidebarOpen, window, cx| {
                let n = this.sidebar_sel;
                this.open_nth(n, window, cx);
            }));
        let mut last_group = None;
        for (i, s) in registry::sidebar(self.comparing(cx)).enumerate() {
            if s.group != last_group {
                last_group = s.group;
                if let Some(g) = s.group {
                    col = col.child(if open {
                        div()
                            .px(px(sp::M))
                            .pt(px(if i == 0 { sp::XS } else { sp::L }))
                            .pb(px(sp::XS))
                            .child(heading(g.title(), p))
                            .into_any_element()
                    } else {
                        div()
                            .my(px(sp::S))
                            .mx(px(sp::S))
                            .h(px(1.))
                            .when(i > 0, |d| d.bg(p.border))
                            .into_any_element()
                    });
                }
            }
            let is_active = active == Some(s.kind);
            let kb = focused && self.sidebar_sel == i;
            let waits = waiting && s.needs == Stage::Full;
            let kind = s.kind;
            let title = s.title;
            let item = h_flex()
                .id(("nav", i))
                .h(px(28.))
                .px(px(sp::M))
                .gap(px(sp::M))
                .rounded(px(RADIUS))
                .cursor_pointer()
                .text_size(px(TEXT_MD))
                .text_color(if is_active { p.text } else { p.text_muted })
                .when(is_active, |d| {
                    d.bg(p.selected).font_weight(FontWeight::MEDIUM)
                })
                .when(!is_active, |d| {
                    d.hover(|s| s.bg(p.hover).text_color(p.text))
                })
                .when(kb, |d| d.border_1().border_color(p.accent))
                .child(Icon::from(s.icon).size(px(16.)).text_color(if is_active {
                    p.accent
                } else {
                    p.text_muted
                }))
                .when(open, |d| {
                    d.child(div().flex_1().whitespace_nowrap().child(title))
                        .when(waits, |d| {
                            d.child(
                                div()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(p.text_faint)
                                    .flex_shrink_0(),
                            )
                        })
                })
                .when(!open, |d| {
                    d.tooltip(move |w, cx| Tooltip::new(title).build(w, cx))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_view(kind, Arg::None, window, cx);
                }));
            col = col.child(item);
        }
        col
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = pal(cx);
        let waiting = !self.has_full(cx);
        let tabs = self.tabs.iter().enumerate().map(|(i, t)| {
            let active = self.active == Some(i);
            let spec = registry::spec(t.kind);
            let busy = match &t.body {
                None => waiting,
                Some(b) => b.busy(cx).is_some(),
            };
            let title = t.title.clone();
            let tip = t.title.clone();
            h_flex()
                .id(("tab", t.id))
                .h_full()
                .flex_shrink(1.)
                .min_w(px(120.))
                .max_w(px(260.))
                .px(px(sp::M))
                .gap(px(sp::S + 2.))
                .relative()
                .cursor_pointer()
                .text_size(px(TEXT_MD))
                .border_r_1()
                .border_color(p.border)
                .when(active, |d| d.bg(p.canvas).text_color(p.text))
                .when(!active, |d| {
                    d.text_color(p.text_muted)
                        .hover(|s| s.bg(p.hover).text_color(p.text))
                })
                .when(active, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(2.))
                            .bg(p.accent),
                    )
                })
                .child(
                    Icon::from(if busy {
                        IconName::LoaderCircle.into()
                    } else {
                        spec.icon
                    })
                    .size(px(14.))
                    .text_color(if busy || active {
                        p.accent
                    } else {
                        p.text_faint
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(title),
                )
                .child(
                    div()
                        .id(("close", t.id))
                        .size(px(18.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(RADIUS))
                        .text_color(p.text_faint)
                        .hover(|s| s.bg(p.track).text_color(p.text))
                        .child(Icon::new(IconName::Close).size(px(12.)))
                        .tooltip(|w, cx| {
                            Tooltip::new("Close (Ctrl+W, or middle-click the tab)").build(w, cx)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(i, window, cx);
                        })),
                )
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| this.close_tab(i, window, cx)),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.activate(i, window, cx)))
        });
        h_flex()
            .id("tabs")
            .h(px(TABBAR_H))
            .flex_shrink_0()
            .w_full()
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .children(tabs)
    }

    fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let Some(t) = self.active.and_then(|i| self.tabs.get(i)) else {
            return centred_state(
                StateTone::Empty,
                "No view open",
                Some(
                    "Open one from the sidebar, or go to an object or a class with Ctrl+K.".into(),
                ),
                None,
                p,
            )
            .into_any_element();
        };
        if let Some(b) = &t.body {
            return b.view().into_any_element();
        }
        let spec = registry::spec(t.kind);
        let st = self.state.read(cx);
        match &st.full_error {
            Some(e) => centred_state(
                StateTone::Failed,
                format!("{} needs the dominators, which failed", spec.title),
                Some(e.clone()),
                None,
                p,
            ),
            None => centred_state(
                StateTone::Waiting,
                format!("{NEEDS_FULL}\u{2026}"),
                Some(format!("{} opens here when they are ready.", spec.title).into()),
                st.waiting_step(),
                p,
            ),
        }
        .into_any_element()
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = pal(cx);
        let st = self.state.read(cx);
        let c = st.counts;
        let (dot, stage): (gpui_kit::Hsla, SharedString) = if st.info.has_full {
            (p.success, "Index complete".into())
        } else if let Some(_e) = &st.full_error {
            (p.danger, "Dominators failed: graph views only".into())
        } else {
            (
                p.accent,
                match &st.full_step {
                    Some(s) => format!("{NEEDS_FULL}: {s}").into(),
                    None => format!("{NEEDS_FULL}\u{2026}").into(),
                },
            )
        };
        let busy = self.active_busy(cx);
        let note = self.note.clone();
        let anon = st.memory.and_then(|m| m.anon);
        let sep = || div().w(px(1.)).h(px(12.)).bg(p.border_strong);
        h_flex()
            .h(px(STATUSBAR_H))
            .flex_shrink_0()
            .px(px(sp::L))
            .gap(px(sp::L))
            .bg(p.surface)
            .border_t_1()
            .border_color(p.border)
            .text_size(px(TEXT_SM))
            .text_color(p.text_muted)
            .child(
                h_flex()
                    .gap(px(sp::S + 2.))
                    .child(div().size(px(7.)).rounded_full().bg(dot))
                    .child(stage),
            )
            .when_some(busy, |d, b| {
                d.child(sep()).child(
                    h_flex()
                        .gap(px(sp::S))
                        .text_color(p.text)
                        .child(
                            Icon::new(IconName::LoaderCircle)
                                .size(px(12.))
                                .text_color(p.accent),
                        )
                        .child(format!("{b}\u{2026}")),
                )
            })
            .when(!note.is_empty(), |d| {
                d.child(sep())
                    .child(div().text_color(p.warning).child(note))
            })
            .child(div().flex_1())
            .child(format!("{} objects", group_digits(c.objects)))
            .child(sep())
            .child(format!("{} classes", group_digits(c.classes)))
            .child(sep())
            .child(format!(
                "memory {}",
                anon.map_or_else(|| "n/a".into(), bytes)
            ))
    }
}

impl Render for MainView {
    #[allow(clippy::too_many_lines)] // the window's layout and its key actions
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let panel = self.panel_visible(cx).then(|| self.panel.clone());
        let content_bounds = self.content_bounds.clone();
        let menu = self.menu.as_ref().map(|(m, at, _)| {
            deferred(
                anchored()
                    .position(*at)
                    .snap_to_window_with_margin(px(sp::M))
                    .child(m.clone()),
            )
            .with_priority(2)
        });
        let panel_h = self.panel_h;
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("MainView")
            .bg(p.canvas)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &Back, w, cx| this.back(w, cx)))
            .on_action(cx.listener(|this, _: &Forward, w, cx| this.forward(w, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, w, cx| {
                if let Some(a) = this.active {
                    this.close_tab(a, w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextTab, w, cx| this.cycle_tab(1, w, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, w, cx| this.cycle_tab(-1, w, cx)))
            .on_action(cx.listener(|this, _: &GoTo, w, cx| {
                this.goto.update(cx, |s, cx| s.focus(w, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_open = !this.sidebar_open;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &TogglePanel, w, cx| this.toggle_panel(w, cx)))
            .on_action(cx.listener(|this, _: &FocusSidebar, w, cx| this.focus_sidebar(w, cx)))
            .on_action(cx.listener(|this, _: &View1, w, cx| this.open_nth(0, w, cx)))
            .on_action(cx.listener(|this, _: &View2, w, cx| this.open_nth(1, w, cx)))
            .on_action(cx.listener(|this, _: &View3, w, cx| this.open_nth(2, w, cx)))
            .on_action(cx.listener(|this, _: &View4, w, cx| this.open_nth(3, w, cx)))
            .on_action(cx.listener(|this, _: &View5, w, cx| this.open_nth(4, w, cx)))
            .on_action(cx.listener(|this, _: &View6, w, cx| this.open_nth(5, w, cx)))
            .on_action(cx.listener(|this, _: &View7, w, cx| this.open_nth(6, w, cx)))
            .on_action(cx.listener(|this, _: &View8, w, cx| this.open_nth(7, w, cx)))
            .on_action(cx.listener(|this, _: &View9, w, cx| this.open_nth(8, w, cx)))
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
            .on_action(cx.listener(|this, _: &FocusFilter, w, cx| this.focus_filter(w, cx)))
            .on_action(cx.listener(|this, _: &ThemeMenu, w, cx| this.theme_menu_from_keys(w, cx)))
            .child(self.render_topbar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(window, cx))
                    .child(
                        v_flex()
                            .id("workspace")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .on_prepaint(move |b, _, _| content_bounds.set(b))
                            .on_drag_move(cx.listener(
                                |this, e: &DragMoveEvent<SplitDrag>, _, cx| {
                                    let (y0, h0) = this.split_start;
                                    let total = f32::from(this.content_bounds.get().size.height);
                                    let max = (total - VIEW_MIN_H - TABBAR_H).max(PANEL_MIN_H);
                                    this.panel_h = (h0 - f32::from(e.event.position.y - y0))
                                        .clamp(PANEL_MIN_H, max);
                                    cx.notify();
                                },
                            ))
                            .child(self.render_tabs(cx))
                            .child(div().flex_1().min_h_0().child(self.render_content(cx)))
                            .when_some(panel, |d, panel| {
                                d.child(
                                    div()
                                        .id("splitter")
                                        .h(px(SPLITTER_H))
                                        .flex_shrink_0()
                                        .cursor_row_resize()
                                        .bg(p.surface)
                                        .border_t_1()
                                        .border_color(p.border)
                                        .hover(|s| s.bg(p.accent_soft))
                                        .child(
                                            div()
                                                .mx_auto()
                                                .mt(px(1.))
                                                .w(px(32.))
                                                .h(px(2.))
                                                .rounded_full()
                                                .bg(p.border_strong),
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, e: &MouseDownEvent, _, _| {
                                                this.split_start = (e.position.y, this.panel_h);
                                            }),
                                        )
                                        .on_drag(SplitDrag, |_, _, _, cx| cx.new(|_| Empty)),
                                )
                                .child(div().h(px(panel_h)).flex_shrink_0().child(panel))
                            }),
                    ),
            )
            .child(self.render_status(cx))
            .children(menu)
    }
}

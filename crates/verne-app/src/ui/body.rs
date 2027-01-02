//! What the workspace needs from a view, whatever it shows: [`Body`] for the view's own type,
//! [`AnyBody`] to hold any of them in a tab, and [`AnyTable`] to reach a view's table (focus,
//! keys, the self-check's scrolling and layout checks) without knowing its rows' type.
//!
//! The dump's state every view reads (the heap, the full stage's step, the process's memory)
//! is one entity, [`DumpState`]; views observe it to redraw their waiting states.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    AnyView, App, Context, Entity, EventEmitter, FocusHandle, Render, SharedString, Subscription,
    Window,
};

use crate::adapter::Heap;
use crate::data::Data;
use crate::remote::dump::DumpInfo;
use crate::ui::main_view::MainView;
use crate::ui::vtable::{
    LayoutProbe, ObjectAction, RowKey, SortKey, TableEvent, TableModel, Target, VTable,
};

/// The open dump, as every view sees it.
pub(crate) struct DumpState {
    /// The dump's index when it is in this process (the self-check reads it to know what the
    /// views should show); in the browser a stand-in, since the index is in the worker.
    pub heap: Arc<Heap>,
    /// Where the views get the dump's data.
    pub data: Data,
    /// The dump's facts (the [`GetDumpInfo`](crate::remote::dump::GetDumpInfo) answer for
    /// `heap`).
    pub info: DumpInfo,
    /// The full stage's step running now, while it builds.
    pub full_step: Option<SharedString>,
    /// Why the full stage could not be built.
    pub full_error: Option<SharedString>,
    /// The process's memory, last read (the status bar's figure).
    pub memory: Option<Memory>,
    /// The heap's counts (a pass over the classes and the roots: computed once per stage).
    pub counts: crate::adapter::Counts,
    /// Whether a baseline is open with both stages (the comparison views are listed then);
    /// `data` holds its heap.
    pub baseline_open: bool,
}

/// Resident memory: allocated, of mapped files, and the peak.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Memory {
    pub anon: Option<u64>,
    pub file: Option<u64>,
    pub peak: Option<u64>,
}

impl DumpState {
    /// What a view waiting for the full stage says it waits for, with the step.
    pub(crate) fn waiting_step(&self) -> Option<SharedString> {
        self.full_step.clone()
    }
}

/// What a view reports to the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyEvent {
    /// An action on an object in one of its rows.
    Object {
        action: ObjectAction,
        target: Target,
    },
    /// Its busy state or its note changed (the tab and the status bar redraw).
    Changed,
    /// A link to another view (the overview's).
    Open(crate::ui::registry::ViewKind),
    /// A link to "Compare with another dump…" (asks for the dump).
    Compare,
}

impl From<TableEvent> for Option<BodyEvent> {
    fn from(e: TableEvent) -> Self {
        match e {
            TableEvent::Object { action, target } => Some(BodyEvent::Object { action, target }),
            TableEvent::Busy => Some(BodyEvent::Changed),
            TableEvent::Sort { .. } => None,
        }
    }
}

/// A view the workspace can show in a tab.
pub(crate) trait Body: Render + EventEmitter<BodyEvent> + Sized + 'static {
    /// The view's main table (focus on opening, keys, the self-check).
    fn table(&self) -> Option<Rc<dyn AnyTable>>;
    /// What the view is computing now (the tab's spinner, the status bar).
    fn busy(&self, _cx: &App) -> Option<SharedString> {
        None
    }
    /// The full stage arrived (views that showed the graph stage's figures fill in).
    fn set_heap(&mut self, _heap: Arc<Heap>, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// Ctrl+F: focuses the view's filter, if it has one.
    fn focus_filter(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
}

/// Any view, as a tab holds it.
pub(crate) trait AnyBody {
    fn view(&self) -> AnyView;
    fn table(&self, cx: &App) -> Option<Rc<dyn AnyTable>>;
    fn busy(&self, cx: &App) -> Option<SharedString>;
    fn set_heap(&self, heap: Arc<Heap>, window: &mut Window, cx: &mut App);
    fn focus_filter(&self, window: &mut Window, cx: &mut App) -> bool;
    /// The view's entity, for the self-check (`downcast_ref::<Entity<V>>()`).
    fn as_any(&self) -> &dyn Any;
    /// Sends the view's events to the workspace.
    fn subscribe(&self, window: &mut Window, cx: &mut Context<MainView>) -> Subscription;
}

impl<B: Body> AnyBody for Entity<B> {
    fn view(&self) -> AnyView {
        self.clone().into()
    }

    fn table(&self, cx: &App) -> Option<Rc<dyn AnyTable>> {
        self.read(cx).table()
    }

    /// The view's own work, else its table's (a sort, a child list).
    fn busy(&self, cx: &App) -> Option<SharedString> {
        let b = self.read(cx);
        b.busy(cx).or_else(|| b.table()?.busy(cx))
    }

    fn set_heap(&self, heap: Arc<Heap>, window: &mut Window, cx: &mut App) {
        self.update(cx, |b, cx| b.set_heap(heap, window, cx));
    }

    fn focus_filter(&self, window: &mut Window, cx: &mut App) -> bool {
        self.update(cx, |b, cx| b.focus_filter(window, cx))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn subscribe(&self, window: &mut Window, cx: &mut Context<MainView>) -> Subscription {
        cx.subscribe_in(self, window, |mv, _, e: &BodyEvent, window, cx| {
            mv.on_body_event(*e, window, cx);
        })
    }
}

/// A table of any row type.
pub(crate) trait AnyTable {
    fn focus(&self, cx: &App) -> FocusHandle;
    fn count(&self, cx: &App) -> u64;
    fn columns(&self, cx: &App) -> usize;
    fn header_click(&self, col: usize, cx: &mut App);
    fn sort(&self, cx: &App) -> Option<(usize, bool)>;
    fn sortable(&self, col: usize, cx: &App) -> bool;
    /// Row `row`'s depth in the tree (0 for a flat list), its key in column `col` and its
    /// identity: what the self-check compares sorts with.
    fn sort_probe(&self, row: u64, col: usize, cx: &App) -> (u32, Option<SortKey>, Option<RowKey>);
    fn busy(&self, cx: &App) -> Option<SharedString>;
    /// The first visible row.
    fn first_visible(&self, cx: &App) -> u64;
    fn selected(&self, cx: &App) -> Option<u64>;
    fn viewport_h(&self, cx: &App) -> f64;
    fn set_viewport_h(&self, h: f64, cx: &mut App);
    fn set_fraction(&self, f: f64, cx: &mut App);
    /// How far the columns can scroll sideways, how far they are, and scrolling them (kept in
    /// range).
    fn max_h_offset(&self, cx: &App) -> f32;
    fn h_offset(&self, cx: &App) -> f32;
    fn set_h_offset(&self, x: f32, cx: &mut App);
    fn target(&self, row: u64, cx: &App) -> Option<Target>;
    fn act(&self, action: ObjectAction, row: u64, cx: &mut App);
    /// The labels of `row`'s menu, in order (separators left out).
    fn menu_labels(&self, row: u64, cx: &App) -> Vec<SharedString>;
    fn set_probe(&self, probe: Option<Rc<RefCell<LayoutProbe>>>, cx: &mut App);
    fn probe(&self, cx: &App) -> Option<Rc<RefCell<LayoutProbe>>>;
    /// Expands the first expandable row of the first screen (the shots tour, the
    /// self-check); `true` once it is expanded and the first rows are formatted.
    fn expand_first(&self, cx: &mut App) -> bool;
    /// Formats the rows again (the size switch changed).
    fn reformat(&self, cx: &mut App);
}

impl<M: TableModel> AnyTable for Entity<VTable<M>> {
    fn focus(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus.clone()
    }

    fn count(&self, cx: &App) -> u64 {
        self.read(cx).count()
    }

    fn columns(&self, cx: &App) -> usize {
        self.read(cx).columns.len()
    }

    fn header_click(&self, col: usize, cx: &mut App) {
        self.update(cx, |t, cx| t.header_click(col, cx));
    }

    fn sort(&self, cx: &App) -> Option<(usize, bool)> {
        self.read(cx).sort()
    }

    fn sortable(&self, col: usize, cx: &App) -> bool {
        self.read(cx).model.sortable(col)
    }

    fn sort_probe(&self, row: u64, col: usize, cx: &App) -> (u32, Option<SortKey>, Option<RowKey>) {
        let m = &self.read(cx).model;
        (
            m.tree_info(row).map_or(0, |t| t.depth),
            m.sort_key(row, col),
            m.row_key(row),
        )
    }

    fn busy(&self, cx: &App) -> Option<SharedString> {
        self.read(cx).model.busy()
    }

    fn first_visible(&self, cx: &App) -> u64 {
        self.read(cx).scroll.first
    }

    fn selected(&self, cx: &App) -> Option<u64> {
        self.read(cx).selected
    }

    fn viewport_h(&self, cx: &App) -> f64 {
        self.read(cx).scroll.viewport_h
    }

    fn set_viewport_h(&self, h: f64, cx: &mut App) {
        self.update(cx, |t, _| t.scroll.viewport_h = h);
    }

    fn set_fraction(&self, f: f64, cx: &mut App) {
        self.update(cx, |t, cx| {
            t.set_fraction(f);
            cx.notify();
        });
    }

    fn max_h_offset(&self, cx: &App) -> f32 {
        self.read(cx).max_h_offset()
    }

    fn h_offset(&self, cx: &App) -> f32 {
        self.read(cx).h_offset()
    }

    fn set_h_offset(&self, x: f32, cx: &mut App) {
        self.update(cx, |t, cx| {
            t.set_h_offset(x);
            cx.notify();
        });
    }

    fn target(&self, row: u64, cx: &App) -> Option<Target> {
        self.read(cx).model.target(row)
    }

    fn act(&self, action: ObjectAction, row: u64, cx: &mut App) {
        self.update(cx, |t, cx| t.act(action, Some(row), cx));
    }

    fn menu_labels(&self, row: u64, cx: &App) -> Vec<SharedString> {
        self.read(cx)
            .menu_items(row, 0)
            .into_iter()
            .flatten()
            .map(|(l, _)| l)
            .collect()
    }

    fn set_probe(&self, probe: Option<Rc<RefCell<LayoutProbe>>>, cx: &mut App) {
        self.update(cx, |t, cx| {
            t.probe = probe;
            cx.notify();
        });
    }

    fn probe(&self, cx: &App) -> Option<Rc<RefCell<LayoutProbe>>> {
        self.read(cx).probe.clone()
    }

    fn reformat(&self, cx: &mut App) {
        self.update(cx, |t, cx| {
            t.model.reformat();
            cx.notify();
        });
    }

    fn expand_first(&self, cx: &mut App) -> bool {
        let t = self.read(cx);
        let n = t.count().min(20);
        let first = (0..n).find_map(|r| {
            t.model
                .tree_info(r)
                .filter(|i| i.expandable)
                .map(|i| (r, i))
        });
        let formatted = (0..n.min(8)).all(|r| t.model.cells(r).is_some());
        match first {
            Some((r, i)) if !i.expanded => {
                self.update(cx, |t, cx| t.toggle(r, cx));
                false
            }
            Some((_, i)) if i.loading => false,
            _ => formatted,
        }
    }
}

/// Forwards a table's object actions as the view's own.
pub(crate) fn forward_objects<B: Body, M: TableModel>(
    table: &Entity<VTable<M>>,
    cx: &mut Context<B>,
) -> gpui_kit::Subscription {
    cx.subscribe(table, |_, _, e: &TableEvent, cx| {
        if let Some(e) = Option::<BodyEvent>::from(*e) {
            cx.emit(e);
        }
    })
}

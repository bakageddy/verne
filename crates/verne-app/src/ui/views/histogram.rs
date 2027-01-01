//! The class histogram: every class with its objects, shallow and retained bytes, filtered by
//! name and sorted by any column. Opens on the graph stage (every object, no retained sizes)
//! and fills in when the full stage arrives, keeping its scroll and selection.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Subscription, Window, div, px,
};

use crate::sources::{HistCol, HistQuery, Histogram};
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::paged::PagedModel;
use crate::ui::registry::Arg;
use crate::ui::style::{TEXT_SM, pal};
use crate::ui::vtable::{Anchor, ObjectAction, TableEvent, VTable};
use crate::{platform, ui::views::toolbar};

pub(crate) type HistTable = VTable<PagedModel<Histogram>>;

pub(crate) struct HistogramView {
    state: Entity<DumpState>,
    pub table: Entity<HistTable>,
    pub filter: Entity<InputState>,
    pub query: HistQuery,
    /// Bumped per query; results of older queries are dropped.
    query_gen: u64,
    /// Queries sent and not back yet.
    pub queries_pending: usize,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| HistogramView::new(state, window, cx)))
}

/// What the rows count, under the table.
fn scope_note(full: bool) -> SharedString {
    if full {
        "Reachable objects (as MAT). Retained (min): objects of the class not dominated by \
         another of the same class."
            .into()
    } else {
        "Every object, reachable or not: reachable counts and retained sizes follow with the \
         dominators."
            .into()
    }
}

impl HistogramView {
    fn new(state: Entity<DumpState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let heap = state.read(cx).heap.clone();
        let query = HistQuery::default();
        // The first page is there for the first frame: a class count of work, the only view
        // built on the UI thread (it is what the window shows first).
        let first = Arc::new(Histogram::build(heap.clone(), &query));
        let full = heap.has_full();
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(first), cx);
            t.sort = Some((2, true));
            t.status = scope_note(full);
            t.default_action = ObjectAction::ListInstances;
            t
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter class names"));
        let subs = vec![
            forward_objects(&table, cx),
            cx.subscribe(&table, |this, _, e: &TableEvent, cx| {
                if let TableEvent::Sort { col, descending } = *e {
                    this.query.sort = HistCol::from_index(col);
                    this.query.descending = descending;
                    this.requery(Anchor::Top, cx);
                }
            }),
            cx.subscribe(&filter, |this, state, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    let value = state.read(cx).value().to_string();
                    if value != this.query.filter {
                        this.query.filter = value;
                        this.requery(Anchor::Top, cx);
                    }
                }
            }),
            cx.observe(&state, |_, _, cx| cx.notify()),
        ];
        Self {
            state,
            table,
            filter,
            query,
            query_gen: 0,
            queries_pending: 0,
            _subs: subs,
        }
    }

    /// Rebuilds the rows for the current query in the background.
    pub(crate) fn requery(&mut self, anchor: Anchor, cx: &mut Context<Self>) {
        self.query_gen += 1;
        self.queries_pending += 1;
        cx.emit(BodyEvent::Changed);
        let generation = self.query_gen;
        let (heap, q) = (self.state.read(cx).heap.clone(), self.query.clone());
        let work = platform::background(cx, move || Histogram::build(heap, &q));
        cx.spawn(async move |this, cx| {
            let h = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                this.queries_pending -= 1;
                cx.emit(BodyEvent::Changed);
                if generation != this.query_gen {
                    return;
                }
                let full = h.has_retained();
                this.table.update(cx, |t, cx| {
                    t.status = scope_note(full);
                    t.mutate(anchor, cx, |m, _| m.set_source(h));
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn has_retained(&self, cx: &App) -> bool {
        self.table.read(cx).model.source().has_retained()
    }
}

impl EventEmitter<BodyEvent> for HistogramView {}

impl Body for HistogramView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        Some(Rc::new(self.table.clone()))
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        (self.queries_pending > 0).then(|| "Sorting and filtering the histogram".into())
    }

    fn set_heap(
        &mut self,
        _heap: Arc<crate::adapter::Heap>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.requery(Anchor::Keep, cx);
    }

    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.filter.update(cx, |s, cx| s.focus(window, cx));
        true
    }
}

impl Render for HistogramView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        v_flex()
            .size_full()
            .child(
                toolbar(cx)
                    .child(
                        div()
                            .w(px(320.))
                            .child(Input::new(&self.filter).cleanable(true).small()),
                    )
                    .child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .child("Substring of the class name, any case"),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.table.clone()))
    }
}

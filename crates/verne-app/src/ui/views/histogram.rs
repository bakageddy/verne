//! The class histogram: every class with its objects, shallow and retained bytes, grouped by
//! class, superclass, class loader or package, filtered by a substring or a regular expression
//! and sorted by any column. Opens on the graph stage (every object, no retained sizes) and
//! fills in when the full stage arrives, keeping its scroll and selection. The same view over
//! the unreachable objects is the "Unreachable objects" view.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use verne_engine::HistogramGrouping;

use crate::platform;
use crate::sources::{HistCol, HistQuery, HistScope, Histogram};
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::paged::{PagedModel, RowSource as _};
use crate::ui::registry::Arg;
use crate::ui::style::{TEXT_SM, pal, sp};
use crate::ui::views::{chip, toolbar};
use crate::ui::vtable::{Anchor, ObjectAction, TableEvent, VTable};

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
    Rc::new(cx.new(|cx| HistogramView::new(state, HistScope::Heap, window, cx)))
}

/// The unreachable objects (needs the full stage).
pub(crate) fn open_unreachable(
    state: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| HistogramView::new(state, HistScope::Unreachable, window, cx)))
}

/// The groupings offered, with their labels.
const GROUPINGS: [(HistogramGrouping, &str); 4] = [
    (HistogramGrouping::Class, "Class"),
    (HistogramGrouping::Superclass, "Superclass"),
    (HistogramGrouping::ClassLoader, "Class loader"),
    (HistogramGrouping::Package, "Package"),
];

/// What the rows count, under the table; or why there are none.
fn footer(h: &Histogram, q: &HistQuery) -> SharedString {
    if let Some(e) = &h.error {
        return format!("No rows: {e}").into();
    }
    if q.scope == HistScope::Unreachable {
        return "Objects no GC root keeps alive (MAT's unreachable objects histogram): not in \
                the other views' figures."
            .into();
    }
    if q.grouping == HistogramGrouping::Superclass {
        return "Each class counts its own objects and its subclasses'.".into();
    }
    if h.has_retained() {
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
    fn new(
        state: Entity<DumpState>,
        scope: HistScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let heap = state.read(cx).heap.clone();
        let query = HistQuery {
            scope,
            ..HistQuery::default()
        };
        // The first page is there for the first frame: a class count of work, the only view
        // built on the UI thread (it is what the window shows first).
        let first = Arc::new(Histogram::build(heap, &query));
        let note = footer(&first, &query);
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(first), cx);
            t.sort = Some((2, true));
            t.status = note;
            t.default_action = ObjectAction::ListInstances;
            t
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter by name"));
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
                let note = footer(&h, &this.query);
                this.table.update(cx, |t, cx| {
                    t.status = note;
                    // The first column's title follows the grouping.
                    t.columns = h.columns();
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

    /// Groups the rows another way: the table starts at its top, sorted as it was.
    pub(crate) fn set_grouping(&mut self, g: HistogramGrouping, cx: &mut Context<Self>) {
        if self.query.grouping != g {
            self.query.grouping = g;
            self.requery(Anchor::Top, cx);
        }
    }

    pub(crate) fn set_regex(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.query.regex != on {
            self.query.regex = on;
            if !self.query.filter.is_empty() {
                self.requery(Anchor::Top, cx);
            }
            cx.notify();
        }
    }
}

impl EventEmitter<BodyEvent> for HistogramView {}

impl Body for HistogramView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        Some(Rc::new(self.table.clone()))
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        (self.queries_pending > 0).then(|| "Grouping, sorting and filtering".into())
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
        let hint = if self.query.regex {
            "Regular expression found in the name"
        } else {
            "Part of the name, any case"
        };
        let groups = GROUPINGS.iter().map(|&(g, label)| {
            chip(
                SharedString::from(label),
                label,
                self.query.grouping == g,
                cx,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.set_grouping(g, cx)))
        });
        let regex = self.query.regex;
        v_flex()
            .size_full()
            .child(
                toolbar(cx)
                    .child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .child("Group by"),
                    )
                    .child(h_flex().gap(px(sp::XS)).children(groups))
                    .child(div().w(px(1.)).h(px(18.)).bg(p.border))
                    .child(
                        div()
                            .w(px(280.))
                            .child(Input::new(&self.filter).cleanable(true).small()),
                    )
                    .child(
                        chip("regex", "Regex", regex, cx).on_click(
                            cx.listener(move |this, _, _, cx| this.set_regex(!regex, cx)),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_faint)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(hint),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.table.clone()))
    }
}

//! The instances of one class, largest first: a tab per class, opened from a row's actions.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString,
    Subscription, Window, div,
};

use crate::adapter::Heap;
use crate::format::{group_digits, seconds};
use crate::objects::{InstCol, Instances};
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::paged::PagedModel;
use crate::ui::registry::Arg;
use crate::ui::views::Work;
use crate::ui::vtable::{Anchor, TableEvent, VTable};

pub(crate) type InstTable = VTable<PagedModel<Instances>>;

pub(crate) struct InstancesView {
    state: Entity<DumpState>,
    pub class: u32,
    pub table: Work<Entity<InstTable>>,
    /// A listing or a sort in flight (the table stays until it lands).
    pub pending: Option<SharedString>,
    generation: u64,
    subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let class = match arg {
        Arg::Class(c) => c,
        // Opened for one object: the instances of its class.
        Arg::Object(id) => state.read(cx).heap.class_of(id).unwrap_or(0),
        Arg::None => 0,
    };
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let mut v = InstancesView {
            state,
            class,
            table: Work::running("Listing the instances"),
            pending: None,
            generation: 0,
            subs: Vec::new(),
        };
        v.list(None, Anchor::Top, cx);
        v
    }))
}

fn status(list: &Instances) -> SharedString {
    let which = if list.full {
        "reachable instances"
    } else {
        "instances (reachable or not; retained sizes follow)"
    };
    format!(
        "{} {which} of {}, listed in {}",
        group_digits(list.ids.len() as u64),
        list.class_name(),
        seconds(list.seconds)
    )
    .into()
}

impl InstancesView {
    /// Lists the class's instances (or sorts `from` again) in the background.
    fn list(
        &mut self,
        from: Option<(Arc<Instances>, InstCol, bool)>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) {
        self.generation += 1;
        let generation = self.generation;
        let heap = self.state.read(cx).heap.clone();
        let class = self.class;
        self.pending = Some(if from.is_some() {
            "Sorting the instances".into()
        } else {
            "Listing the instances".into()
        });
        cx.emit(BodyEvent::Changed);
        let work = platform::background(cx, move || match from {
            Some((list, col, desc)) => list.sorted(col, desc),
            None => Instances::build(heap, class),
        });
        cx.spawn(async move |this, cx| {
            let list = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.pending = None;
                this.arrived(list, anchor, cx);
                cx.emit(BodyEvent::Changed);
            });
        })
        .detach();
        cx.notify();
    }

    fn arrived(&mut self, list: Arc<Instances>, anchor: Anchor, cx: &mut Context<Self>) {
        let (col, desc) = list.sort;
        let sort = Some((col.index(), desc));
        let note = status(&list);
        if let Work::Done(t) = &self.table {
            t.update(cx, |t, cx| {
                t.sort = sort;
                t.status = note;
                t.mutate(anchor, cx, |m, _| m.set_source(list));
            });
            cx.notify();
            return;
        }
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::new(list), cx);
            t.sort = sort;
            t.status = note;
            t
        });
        self.subs = vec![
            forward_objects(&table, cx),
            cx.subscribe(&table, |this, t, e: &TableEvent, cx| {
                if let TableEvent::Sort { col, descending } = *e {
                    let list = t.read(cx).model.source().clone();
                    this.list(
                        Some((list, InstCol::from_index(col), descending)),
                        Anchor::Top,
                        cx,
                    );
                }
            }),
        ];
        self.table = Work::Done(table);
        cx.notify();
    }

    pub(crate) fn table_entity(&self) -> Option<&Entity<InstTable>> {
        self.table.done()
    }
}

impl EventEmitter<BodyEvent> for InstancesView {}

impl Body for InstancesView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.pending.clone()
    }

    fn set_heap(&mut self, _heap: Arc<Heap>, _: &mut Window, cx: &mut Context<Self>) {
        self.list(None, Anchor::Keep, cx);
    }
}

impl Render for InstancesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.table {
            Work::Done(t) => t.clone().into_any_element(),
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        }
    }
}

//! The instances of one class, largest first: a tab per class, opened from a row's actions.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString,
    Subscription, Task, Window, div,
};

use crate::adapter::Heap;
use crate::data::Src;
use crate::format::{group_digits, seconds};
use crate::objects::{InstInfo, InstSpec, Instances};
use crate::platform;
use crate::remote::asks::ObjectFacts;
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
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let mut v = InstancesView {
            state,
            class: match arg {
                Arg::Class(c) => c,
                Arg::Object(_) | Arg::None => 0,
            },
            table: Work::running("Listing the instances"),
            pending: None,
            generation: 0,
            subs: Vec::new(),
        };
        if let Arg::Object(id) = arg {
            // Opened for one object: the instances of its class.
            let data = v.state.read(cx).data.clone();
            data.ask_then(ObjectFacts { id }, &mut v, cx, |v, facts, cx| {
                v.class = facts.ok().and_then(|f| f.class).unwrap_or(0);
                v.list(None, Anchor::Top, cx);
            });
        } else {
            v.list(None, Anchor::Top, cx);
        }
        v
    }))
}

fn status(count: u64, info: &InstInfo) -> SharedString {
    let which = if info.full {
        "reachable instances"
    } else {
        "instances (reachable or not; retained sizes follow)"
    };
    format!(
        "{} {which} of {}, listed in {}",
        group_digits(count),
        info.class_name,
        seconds(info.seconds)
    )
    .into()
}

impl InstancesView {
    /// Lists the class's instances (or sorts `from` again by a column) in the background.
    fn list(
        &mut self,
        from: Option<(Src<Instances>, usize, bool)>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) {
        self.generation += 1;
        let generation = self.generation;
        let data = self.state.read(cx).data.clone();
        let class = self.class;
        self.pending = Some(if from.is_some() {
            "Sorting the instances".into()
        } else {
            "Listing the instances".into()
        });
        cx.emit(BodyEvent::Changed);
        let work: Task<Result<Src<Instances>, String>> = match from {
            // Rows in this process are sorted as a copy, without a rescan.
            Some((Src::Direct(list), col, desc)) => platform::background(cx, move || {
                Ok(Src::Direct(Arc::new(list.sorted(col, desc))))
            }),
            Some((_, col, desc)) => data.rows::<Instances>(
                InstSpec {
                    class,
                    sort: Some((u32::try_from(col).unwrap_or(u32::MAX), desc)),
                },
                cx,
            ),
            None => data.rows::<Instances>(InstSpec { class, sort: None }, cx),
        };
        cx.spawn(async move |this, cx| {
            let list = work.await.and_then(|src| Ok((src.info()?, src)));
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

    fn arrived(
        &mut self,
        list: Result<(InstInfo, Src<Instances>), String>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) {
        let (info, src) = match list {
            Ok(list) => list,
            Err(e) => {
                let note: SharedString = format!("The instances cannot be listed: {e}").into();
                if let Work::Done(t) = &self.table {
                    t.update(cx, |t, cx| {
                        t.status = note;
                        cx.notify();
                    });
                } else {
                    self.table = Work::Failed(note);
                }
                cx.notify();
                return;
            }
        };
        let note = status(src.row_count(), &info);
        if let Work::Done(t) = &self.table {
            t.update(cx, |t, cx| {
                t.status = note;
                t.replace(anchor, src, cx);
            });
            cx.notify();
            return;
        }
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::over(src), cx);
            t.status = note;
            t
        });
        self.subs = vec![
            forward_objects(&table, cx),
            cx.subscribe(&table, |this, t, e: &TableEvent, cx| {
                if let TableEvent::Sort { col, descending } = *e {
                    let src = t.read(cx).model.src().clone();
                    this.list(Some((src, col, descending)), Anchor::Top, cx);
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

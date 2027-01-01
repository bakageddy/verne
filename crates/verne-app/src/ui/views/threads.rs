//! The threads: each thread with its stack frames and what each frame holds (needs the full
//! stage for retained sizes).

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window,
    div,
};

use crate::format::seconds;
use crate::objects::{ThreadTree, Threads};
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::tree_table::TreeModel;
use crate::ui::views::Work;
use crate::ui::vtable::VTable;

pub(crate) type ThreadTable = VTable<TreeModel<ThreadTree>>;

pub(crate) struct ThreadsView {
    pub table: Work<Entity<ThreadTable>>,
    pub seconds: Option<f64>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let heap = state.read(cx).heap.clone();
    Rc::new(cx.new(|cx| {
        let h = heap.clone();
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = Threads::build(&h);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update(cx, |this: &mut ThreadsView, cx| {
                this.seconds = Some(s);
                this.table = match r {
                    Ok(threads) => {
                        let count = threads.rows.len();
                        let src = Arc::new(ThreadTree::new(heap, Arc::new(threads)));
                        let table = cx.new(|cx| {
                            let mut t = VTable::new(TreeModel::new(src), cx);
                            t.status = format!("{count} threads, read in {}", seconds(s)).into();
                            t
                        });
                        forward_objects(&table, cx).detach();
                        Work::Done(table)
                    }
                    Err(e) => Work::Failed(format!("The threads cannot be read: {e}").into()),
                };
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        ThreadsView {
            table: Work::running("Reading the threads and their stacks"),
            seconds: None,
        }
    }))
}

impl EventEmitter<BodyEvent> for ThreadsView {}

impl Body for ThreadsView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.table.busy()
    }
}

impl Render for ThreadsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.table {
            Work::Done(t) => t.clone().into_any_element(),
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        }
    }
}

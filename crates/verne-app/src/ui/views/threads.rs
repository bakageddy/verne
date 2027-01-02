//! The threads: each thread with its stack frames and what each frame holds (needs the full
//! stage for retained sizes).

use std::rc::Rc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window,
    div,
};

use crate::data::TreeSrc;
use crate::format::seconds;
use crate::objects::{ThreadTree, ThreadsInfo};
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
    let data = state.read(cx).data.clone();
    Rc::new(cx.new(|cx| {
        let work = data.tree::<ThreadTree>((), cx);
        cx.spawn(async move |this, cx| {
            let tree = work.await.and_then(|src| Ok((src.info()?, src)));
            let _ = this.update(cx, |this: &mut ThreadsView, cx| {
                this.arrived(tree, cx);
            });
        })
        .detach();
        ThreadsView {
            table: Work::running("Reading the threads and their stacks"),
            seconds: None,
        }
    }))
}

impl ThreadsView {
    /// The threads were read (or could not be): the table, or why there is none.
    fn arrived(
        &mut self,
        tree: Result<(ThreadsInfo, TreeSrc<ThreadTree>), String>,
        cx: &mut Context<Self>,
    ) {
        self.table = match tree {
            Ok((info, src)) => {
                self.seconds = Some(info.seconds);
                if let Some(e) = info.error {
                    Work::Failed(format!("The threads cannot be read: {e}").into())
                } else {
                    let status =
                        format!("{} threads, read in {}", info.count, seconds(info.seconds));
                    let table = cx.new(|cx| {
                        let mut t = VTable::new(TreeModel::over(src), cx);
                        t.status = status.into();
                        t
                    });
                    forward_objects(&table, cx).detach();
                    Work::Done(table)
                }
            }
            Err(e) => Work::Failed(format!("The threads cannot be read: {e}").into()),
        };
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }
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

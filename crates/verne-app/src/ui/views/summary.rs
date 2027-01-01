//! A view over one engine summary ([`Records`]): computed on the background executor when the
//! tab opens (and again when the full stage arrives, for views that show its sizes), then a
//! table. Every summary view is a build function and a registry entry.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window,
    div,
};

use crate::adapter::Heap;
use crate::format::seconds;
use crate::platform;
use crate::records::Records;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::tree_table::TreeModel;
use crate::ui::views::Work;
use crate::ui::vtable::{ObjectAction, VTable};

pub(crate) type RecTable = VTable<TreeModel<Records>>;

/// A summary's rows and the line its table's footer shows.
pub(crate) struct Built {
    pub records: Records,
    pub status: String,
    /// What Enter and a double click do on a row (inspecting its object by default).
    pub default_action: Option<ObjectAction>,
}

/// Computes a summary (on the background executor).
pub(crate) type Build = fn(&Arc<Heap>, Arg) -> Result<Built, String>;

pub(crate) struct SummaryView {
    pub table: Work<Entity<RecTable>>,
    what: &'static str,
    arg: Arg,
    build: Build,
    /// Bumped by each build: a build's result replaces the table only if it is the last one.
    generation: u64,
}

/// Opens a summary view: `what` is what its waiting state says it computes.
pub(crate) fn open_with(
    state: &Entity<DumpState>,
    arg: Arg,
    what: &'static str,
    build: Build,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let heap = state.read(cx).heap.clone();
    Rc::new(cx.new(|cx| {
        let mut v = SummaryView {
            table: Work::running(what),
            what,
            arg,
            build,
            generation: 0,
        };
        v.start(heap, cx);
        v
    }))
}

impl SummaryView {
    fn start(&mut self, heap: Arc<Heap>, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let (arg, build) = (self.arg, self.build);
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = build(&heap, arg);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                if this.generation != generation {
                    return;
                }
                this.table = match r {
                    Ok(b) => {
                        let table = cx.new(|cx| {
                            let mut t = VTable::new(TreeModel::new(Arc::new(b.records)), cx);
                            t.status = format!("{}, in {}", b.status, seconds(s)).into();
                            if let Some(a) = b.default_action {
                                t.default_action = a;
                            }
                            t
                        });
                        forward_objects(&table, cx).detach();
                        Work::Done(table)
                    }
                    Err(e) => Work::Failed(e.into()),
                };
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
    }
}

impl EventEmitter<BodyEvent> for SummaryView {}

impl Body for SummaryView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.table.busy()
    }

    fn set_heap(&mut self, heap: Arc<Heap>, _window: &mut Window, cx: &mut Context<Self>) {
        // The sizes of the full stage: the summary again (its table shows until then).
        if self.table.done().is_none() {
            self.table = Work::running(self.what);
        }
        self.start(heap, cx);
    }
}

impl Render for SummaryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.table {
            Work::Done(t) => t.clone().into_any_element(),
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        }
    }
}

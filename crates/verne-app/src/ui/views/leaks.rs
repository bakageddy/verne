//! The leak report: MAT's leak suspects (needs the full stage).

use std::rc::Rc;
use std::time::Instant;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Window,
    div,
};

use crate::objects::{Lines, leak_report};
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState};
use crate::ui::registry::Arg;
use crate::ui::views::Work;
use crate::ui::vtable::VTable;

pub(crate) type LeakTable = VTable<Lines>;

pub(crate) struct LeakView {
    pub table: Work<Entity<LeakTable>>,
    pub lines: usize,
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
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = leak_report(&heap);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update(cx, |this: &mut LeakView, cx| {
                this.seconds = Some(s);
                this.table = match r {
                    Ok(lines) => {
                        this.lines = lines.len();
                        Work::Done(cx.new(|cx| VTable::new(Lines { lines }, cx)))
                    }
                    Err(e) => Work::Failed(format!("The leak report failed: {e}").into()),
                };
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        LeakView {
            table: Work::running("Finding the leak suspects"),
            lines: 0,
            seconds: None,
        }
    }))
}

impl EventEmitter<BodyEvent> for LeakView {}

impl Body for LeakView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.table.busy()
    }
}

impl Render for LeakView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.table {
            Work::Done(t) => t.clone().into_any_element(),
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        }
    }
}

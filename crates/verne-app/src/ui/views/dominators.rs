//! The dominator tree: the objects that keep the most memory alive, each with what it alone
//! keeps (needs the full stage).

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString,
    Subscription, Window,
};

use crate::objects::dominators_of;
use crate::sources::Dominators;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::VTable;

pub(crate) type DomTable = VTable<TreeModel<Dominators>>;

pub(crate) struct DominatorView {
    pub table: Entity<DomTable>,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let heap = state.read(cx).heap.clone();
    Rc::new(cx.new(|cx| {
        let table = cx.new(|cx| {
            let mut t = VTable::new(TreeModel::new(Arc::new(Dominators::new(heap))), cx);
            t.status =
                "Each object with what it alone keeps alive: what would be freed with it.".into();
            t
        });
        let subs = vec![forward_objects(&table, cx)];
        DominatorView { table, _subs: subs }
    }))
}

impl DominatorView {
    /// Expands the tree down to `id` and selects it; `false` when `id` is not in the tree
    /// (unreachable).
    pub(crate) fn reveal(&mut self, id: u32, cx: &mut Context<Self>) -> bool {
        let heap = self.table.read(cx).model.source().heap.clone();
        let Some(chain) = dominators_of(&heap, id) else {
            return false;
        };
        self.table.update(cx, |t, cx| t.reveal(chain, cx));
        true
    }
}

impl EventEmitter<BodyEvent> for DominatorView {}

impl Body for DominatorView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        Some(Rc::new(self.table.clone()))
    }

    fn busy(&self, cx: &App) -> Option<SharedString> {
        let m = &self.table.read(cx).model;
        if m.revealing() {
            Some("Finding the object in the dominator tree".into())
        } else if m.pending > 0 {
            Some("Listing what the object dominates".into())
        } else {
            None
        }
    }
}

impl Render for DominatorView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.table.clone()
    }
}

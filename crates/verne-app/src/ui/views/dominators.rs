//! The dominator tree: the objects that keep the most memory alive, each with what it alone
//! keeps (needs the full stage).

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, SharedString,
    Subscription, Window,
};

use crate::data::{Data, TreeSrc};
use crate::objects::dominators_of;
use crate::sources::{DomSpec, Dominators};
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, VTable};

pub(crate) type DomTable = VTable<TreeModel<Dominators>>;

/// The table's note while nothing is wrong.
const NOTE: &str = "Each object with what it alone keeps alive: what would be freed with it.";

pub(crate) struct DominatorView {
    pub table: Entity<DomTable>,
    /// A reveal sent to a remote tree whose answer is not seen yet.
    revealing: bool,
    /// An object to reveal once the remote tree opens.
    waiting: Option<u32>,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let data = state.read(cx).data.clone();
    Rc::new(cx.new(|cx| {
        // With the index in this process the tree is built at once; a remote one is opened
        // and replaces the columns when it arrives.
        let src = match &data {
            Data::Direct(heap, _) => TreeSrc::Direct(Arc::new(Dominators::new(heap.clone()))),
            Data::Remote { .. } => TreeSrc::Pending(Dominators::column_specs()),
        };
        let pending = matches!(src, TreeSrc::Pending(_));
        let table = cx.new(|cx| {
            let mut t = VTable::new(TreeModel::over(src), cx);
            t.status = NOTE.into();
            t
        });
        let subs = vec![
            forward_objects(&table, cx),
            cx.observe(&table, |this: &mut DominatorView, table, cx| {
                this.revealed(&table, cx);
            }),
        ];
        if pending {
            let work = data.tree::<Dominators>(DomSpec::default(), cx);
            cx.spawn(async move |this, cx| {
                let tree = work.await;
                let _ = this.update(cx, |this, cx| this.opened(tree, cx));
            })
            .detach();
        }
        DominatorView {
            table,
            revealing: false,
            waiting: None,
            _subs: subs,
        }
    }))
}

impl DominatorView {
    /// Expands the tree down to `id` and selects it; `false` when `id` is not in the tree
    /// (unreachable). A remote tree answers later: then an object not in it is told in the
    /// table's status.
    pub(crate) fn reveal(&mut self, id: u32, cx: &mut Context<Self>) -> bool {
        let m = &self.table.read(cx).model;
        if m.is_pending() {
            self.waiting = Some(id);
            return true;
        }
        if !m.is_direct() {
            self.revealing = true;
            self.table.update(cx, |t, cx| t.reveal_object(id, cx));
            return true;
        }
        let heap = self.table.read(cx).model.source().heap.clone();
        let Some(chain) = dominators_of(&heap, id) else {
            return false;
        };
        self.table.update(cx, |t, cx| t.reveal(chain, cx));
        true
    }

    /// The remote tree opened (or failed to): it replaces the columns, and an object asked
    /// for meanwhile is revealed.
    fn opened(&mut self, tree: Result<TreeSrc<Dominators>, String>, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| match tree {
            Ok(src) => {
                t.columns = src.columns();
                t.mutate(Anchor::Top, cx, |m, cx| m.set_tree(src, cx));
            }
            Err(e) => {
                t.status = format!("Cannot open the dominator tree: {e}").into();
                cx.notify();
            }
        });
        if let Some(id) = self.waiting.take() {
            self.reveal(id, cx);
        }
    }

    /// Tells a remote reveal's miss once its answer is in.
    fn revealed(&mut self, table: &Entity<DomTable>, cx: &mut Context<Self>) {
        let m = &table.read(cx).model;
        if !self.revealing || m.revealing() {
            return;
        }
        self.revealing = false;
        if m.revealed.as_ref().is_some_and(|r| r.row.is_none()) {
            table.update(cx, |t, cx| {
                t.status = "Not in the dominator tree: the object is unreachable".into();
                cx.notify();
            });
        }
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

//! A lazy tree-table: a [`TableModel`] over a [`TreeSource`], flattened by [`LazyTree`].
//!
//! A node's child list is computed once when it is expanded: on the UI thread when the source
//! says it is cheap, otherwise on the background executor (the row shows `...` until it lands).
//! Rows are formatted when they first become visible and the formatted cells are dropped when
//! they scroll away, so the cache holds one screen of rows.

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Context, SharedString};

use crate::lazy_tree::{Expanding, LazyTree, RowRef, Toggle};
use crate::platform;
use crate::ui::vtable::{Anchor, ColumnSpec, Row, RowKey, TableModel, TreeInfo, VTable};

/// Children lists at most this expensive are computed on the UI thread.
pub(crate) const SYNC_COST: u64 = 1 << 16;

pub(crate) trait TreeSource: Send + Sync + 'static {
    type Node: Copy + Eq + Hash + Send + Sync + 'static;
    fn columns(&self) -> Vec<ColumnSpec>;
    /// The root, never shown; its children are the first level.
    fn root(&self) -> Self::Node;
    fn expandable(&self, node: Self::Node) -> bool;
    /// An upper bound on the work of `children(node)`, in steps.
    fn cost(&self, node: Self::Node) -> u64;
    /// The children, in display order.
    fn children(&self, node: Self::Node) -> Vec<Self::Node>;
    /// The formatted cells of a row.
    fn cells(&self, node: Self::Node, parent: Self::Node) -> Row;
}

pub(crate) struct TreeModel<S: TreeSource> {
    src: Arc<S>,
    tree: LazyTree<S::Node>,
    /// Formatted cells of the nodes on screen.
    shown: HashMap<S::Node, Row>,
    shown_rows: Range<u64>,
    /// Background child computations not back yet.
    pub pending: usize,
}

impl<S: TreeSource> TreeModel<S> {
    pub(crate) fn new(src: Arc<S>) -> Self {
        let tree = LazyTree::new(src.root());
        Self {
            src,
            tree,
            shown: HashMap::new(),
            shown_rows: 0..0,
            pending: 0,
        }
    }

    pub(crate) fn source(&self) -> &Arc<S> {
        &self.src
    }

    pub(crate) fn row(&self, row: u64) -> Option<RowRef<S::Node>> {
        self.tree.row(row)
    }

    pub(crate) fn loaded(&self) -> bool {
        self.tree.root_loaded()
    }

    /// `(expanded nodes, child-list entries)` held.
    pub(crate) fn stored(&self) -> (u64, u64) {
        self.tree.stored()
    }

    fn expand(&mut self, e: Expanding<S::Node>, cx: &mut Context<VTable<Self>>) {
        if self.src.cost(e.node) <= SYNC_COST {
            let children = self.src.children(e.node);
            self.filled(&e, children);
            return;
        }
        self.pending += 1;
        let src = self.src.clone();
        let node = e.node;
        let work = platform::background(cx, move || src.children(node));
        cx.spawn(async move |this, cx| {
            let children = work.await;
            let _ = this.update(cx, |table, cx| {
                table.model.pending -= 1;
                table.mutate(Anchor::Keep, cx, |m, _| m.filled(&e, children));
            });
        })
        .detach();
    }

    fn filled(&mut self, e: &Expanding<S::Node>, children: Vec<S::Node>) {
        if self.tree.fill(e, children).is_some() {
            self.shown_rows = 0..0; // rows moved
        }
    }
}

impl<S: TreeSource> TableModel for TreeModel<S> {
    fn columns(&self) -> Vec<ColumnSpec> {
        self.src.columns()
    }

    fn row_count(&self) -> u64 {
        self.tree.row_count()
    }

    fn cells(&self, row: u64) -> Option<&[SharedString]> {
        let r = self.tree.row(row)?;
        self.shown.get(&r.node).map(|c| &c[..])
    }

    fn tree_info(&self, row: u64) -> Option<TreeInfo> {
        let r = self.tree.row(row)?;
        Some(TreeInfo {
            depth: r.depth,
            expandable: self.src.expandable(r.node),
            expanded: r.expanded,
            loading: r.loading,
        })
    }

    fn start(&mut self, cx: &mut Context<VTable<Self>>) {
        let root = self.tree.root_ticket();
        self.expand(root, cx);
    }

    fn rows_needed(&mut self, rows: Range<u64>, _cx: &mut Context<VTable<Self>>) {
        if rows == self.shown_rows {
            return;
        }
        let mut next = HashMap::with_capacity(self.shown.len().max(64));
        for k in rows.clone() {
            let Some(r) = self.tree.row(k) else { break };
            let cells = match self.shown.remove(&r.node) {
                Some(c) => c,
                None => self.src.cells(r.node, r.parent),
            };
            next.insert(r.node, cells);
        }
        self.shown = next;
        self.shown_rows = rows;
    }

    fn toggle(&mut self, row: u64, cx: &mut Context<VTable<Self>>) {
        let src = self.src.clone();
        match self.tree.toggle(row, |n| src.expandable(n)) {
            Toggle::Collapsed(_) => self.shown_rows = 0..0,
            Toggle::Expanding(e) => self.expand(e, cx),
            Toggle::Nothing => {}
        }
    }

    fn row_key(&self, row: u64) -> Option<RowKey> {
        self.tree.path_of(row)
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        self.tree.row_of_path(key)
    }
}

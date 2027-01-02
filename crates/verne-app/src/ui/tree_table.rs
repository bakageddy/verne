//! A lazy tree-table: a [`TableModel`] over a [`TreeSource`], flattened by [`LazyTree`].
//!
//! A node's child list is computed once when it is expanded: on the UI thread when the source
//! says it is cheap, otherwise on the background executor (the row shows `...` until it lands).
//! Rows are formatted when they first become visible and the formatted cells are dropped when
//! they scroll away, so the cache holds one screen of rows. A source whose rows read the dump
//! (names of fields, text of strings) has them formatted on the background executor; they draw
//! as placeholders until they land.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Context, SharedString};

use crate::lazy_tree::{ChildList, Expanding, LazyTree, RowRef, Toggle};
use crate::platform;
use crate::ui::vtable::{
    Anchor, ColumnSpec, Row, RowKey, SortKey, TableEvent, TableModel, Target, TreeInfo, VTable,
};

/// Children of a list looked at for rows to expand again after a sort.
pub(crate) const REEXPAND_SCAN: u64 = 50_000;

/// Children lists at most this expensive are computed on the UI thread.
pub(crate) const SYNC_COST: u64 = 1 << 16;

pub(crate) trait TreeSource: Send + Sync + 'static {
    type Node: Copy + Eq + Hash + Send + Sync + 'static;
    /// A node's child list: computed once (`Vec`) or read in place by index.
    type Kids: ChildList<Self::Node> + Send + 'static;
    fn columns(&self) -> Vec<ColumnSpec>;
    /// The root, never shown; its children are the first level.
    fn root(&self) -> Self::Node;
    fn expandable(&self, node: Self::Node) -> bool;
    /// An upper bound on the work of `children(node)`, in steps.
    fn cost(&self, node: Self::Node) -> u64;
    /// The children, in display order.
    fn children(&self, node: Self::Node) -> Self::Kids;
    /// The formatted cells of a row.
    fn cells(&self, node: Self::Node, parent: Self::Node) -> Row;
    /// The cells of several rows, `(node, parent)`, in order (one query for all of them).
    fn cells_batch(&self, rows: &[(Self::Node, Self::Node)]) -> Vec<Row> {
        rows.iter().map(|&(n, p)| self.cells(n, p)).collect()
    }
    /// Whether formatting rows reads the dump: then it runs on the background executor.
    fn slow_cells(&self) -> bool {
        false
    }
    /// The object a node stands for.
    fn target(&self, _node: Self::Node) -> Option<Target> {
        None
    }
    /// Whether column `col` sorts ([`TableModel::sortable`]).
    fn sortable(&self, _col: usize) -> bool {
        false
    }
    /// The order children are listed in ([`TableModel::sort_order`]).
    fn sort_order(&self) -> Option<(usize, bool)> {
        None
    }
    /// `node`'s key in column `col` ([`TableModel::sort_key`]).
    fn sort_key(&self, _node: Self::Node, _col: usize) -> Option<SortKey> {
        None
    }
    /// The same rows in another order (children sorted as they are read, each level, in the
    /// background when the level is long: [`cost`](Self::cost) counts the sort); `None` when
    /// the order is fixed.
    fn sorted_by(&self, _col: usize, _descending: bool) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
    /// Whether `other` has the same nodes in the same places (the same summary computed again
    /// with more figures): then a table keeps its expanded rows when its source is replaced.
    fn same_nodes(&self, _other: &Self) -> bool
    where
        Self: Sized,
    {
        false
    }
}

pub(crate) struct TreeModel<S: TreeSource> {
    src: Arc<S>,
    tree: LazyTree<S::Node, S::Kids>,
    /// Formatted cells of the nodes on screen.
    shown: HashMap<S::Node, Row>,
    shown_rows: Range<u64>,
    /// Rows being formatted in the background.
    in_flight: HashSet<S::Node>,
    /// Bumped when the source is replaced: rows formatted for the old one are dropped.
    generation: u64,
    /// Bumped when the tree is built again (a sort): child lists computed for the old one
    /// are dropped.
    epoch: u64,
    /// Background child computations not back yet.
    pub pending: usize,
    /// Nodes expanded before a sort: expanded again as their parents' lists arrive.
    reexpand: HashSet<S::Node>,
    /// A walk down to a node in progress ([`VTable::reveal`]).
    reveal: Option<Reveal<S::Node>>,
    /// How the last walk ended.
    pub revealed: Option<Revealed<S::Node>>,
}

#[derive(Debug)]
struct Reveal<N> {
    /// The nodes from the first level down to the one to show.
    chain: Vec<N>,
    /// Child indices of the part of the chain found so far.
    path: Vec<u32>,
}

/// The end of a [`VTable::reveal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Revealed<N> {
    pub node: N,
    /// The row it is on, or `None` when a node of the chain was not among its parent's children.
    pub row: Option<u64>,
    /// Child indices from the root.
    pub path: Vec<u32>,
}

impl<S: TreeSource> TreeModel<S> {
    pub(crate) fn new(src: Arc<S>) -> Self {
        let tree = LazyTree::new(src.root());
        Self {
            src,
            tree,
            shown: HashMap::new(),
            shown_rows: 0..0,
            in_flight: HashSet::new(),
            generation: 0,
            epoch: 0,
            pending: 0,
            reexpand: HashSet::new(),
            reveal: None,
            revealed: None,
        }
    }

    /// Replaces the source with the same summary computed again: expansions, scroll and
    /// selection stay when the nodes are the same; otherwise the tree starts again (the scroll
    /// stays on the same row number).
    pub(crate) fn refresh_source(&mut self, src: Arc<S>, cx: &mut Context<VTable<Self>>) {
        if self.src.same_nodes(&src) {
            self.set_source(src);
            return;
        }
        let (generation, epoch) = (self.generation + 1, self.epoch + 1);
        let expanded: HashSet<S::Node> = self.tree.expanded_nodes().into_iter().collect();
        *self = Self::new(src);
        self.generation = generation;
        self.epoch = epoch;
        self.reexpand = expanded;
        self.start(cx);
    }

    /// Replaces the source with one over the same nodes (the same tree with more data, as
    /// when the full stage arrives): expansions, scroll and selection stay; rows are formatted
    /// again. Child lists already read stay as they are.
    pub(crate) fn set_source(&mut self, src: Arc<S>) {
        self.src = src;
        self.shown.clear();
        self.shown_rows = 0..0;
        self.in_flight.clear();
        self.generation += 1;
    }

    /// Whether a [`VTable::reveal`] is still walking.
    pub(crate) fn revealing(&self) -> bool {
        self.reveal.is_some()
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
            self.filled(&e, children, cx);
            return;
        }
        self.pending += 1;
        cx.emit(TableEvent::Busy);
        let src = self.src.clone();
        let node = e.node;
        let epoch = self.epoch;
        let work = platform::background(cx, move || src.children(node));
        cx.spawn(async move |this, cx| {
            let children = work.await;
            let _ = this.update(cx, |table, cx| {
                // A list of the tree a sort replaced: its pending count went with it.
                if table.model.epoch != epoch {
                    return;
                }
                table.model.pending -= 1;
                table.mutate(Anchor::Keep, cx, |m, cx| m.filled(&e, children, cx));
                table.continue_reveal(cx);
                cx.emit(TableEvent::Busy);
            });
        })
        .detach();
    }

    fn filled(
        &mut self,
        e: &Expanding<S::Node>,
        children: S::Kids,
        cx: &mut Context<VTable<Self>>,
    ) {
        if self.tree.fill(e, children).is_none() {
            return;
        }
        self.shown_rows = 0..0; // rows moved
        if self.reexpand.is_empty() {
            return;
        }
        // Children that were expanded before the sort open again (the first ones of a long
        // list only: a sort of a huge list is not worth a walk of it).
        let n = self
            .tree
            .child_count(&e.path)
            .unwrap_or(0)
            .min(REEXPAND_SCAN);
        let mut path = e.path.clone();
        for i in 0..u32::try_from(n).unwrap_or(u32::MAX) {
            let Some(node) = self.tree.child_at(&e.path, i) else {
                break;
            };
            if !self.reexpand.remove(&node) {
                continue;
            }
            path.push(i);
            if let Some(row) = self.tree.row_of_path(&path) {
                let src = self.src.clone();
                if let Toggle::Expanding(x) = self.tree.toggle(row, |n| src.expandable(n)) {
                    self.expand(x, cx);
                }
            }
            path.pop();
            if self.reexpand.is_empty() {
                break;
            }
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

    fn kind(&self, row: u64) -> Option<crate::ui::style::Kind> {
        let r = self.tree.row(row)?;
        self.shown.get(&r.node)?.kind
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

    fn sortable(&self, col: usize) -> bool {
        self.src.sortable(col)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.src.sort_order()
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        self.src.sort_key(self.tree.row(row)?.node, col)
    }

    fn busy(&self) -> Option<SharedString> {
        (self.pending > 0).then(|| "Listing the rows".into())
    }

    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        let Some(src) = self.src.sorted_by(col, descending) else {
            // A fixed order: nothing to do, and not the owner's either.
            return true;
        };
        // A new tree: the levels read so far are in the old order. The rows expanded before
        // open again as their parents' lists arrive.
        let (generation, epoch) = (self.generation + 1, self.epoch + 1);
        let expanded: HashSet<S::Node> = self.tree.expanded_nodes().into_iter().collect();
        *self = Self::new(Arc::new(src));
        self.generation = generation;
        self.epoch = epoch;
        self.reexpand = expanded;
        self.start(cx);
        true
    }

    fn rows_needed(&mut self, rows: Range<u64>, cx: &mut Context<VTable<Self>>) {
        if rows == self.shown_rows {
            return;
        }
        let mut next = HashMap::with_capacity(self.shown.len().max(64));
        let mut missing = Vec::new();
        for k in rows.clone() {
            let Some(r) = self.tree.row(k) else { break };
            match self.shown.remove(&r.node) {
                Some(c) => {
                    next.insert(r.node, c);
                }
                None => missing.push((r.node, r.parent)),
            }
        }
        self.shown = next;
        self.shown_rows = rows;
        if !self.src.slow_cells() {
            let cells = self.src.cells_batch(&missing);
            for ((node, _), c) in missing.into_iter().zip(cells) {
                self.shown.insert(node, c);
            }
            return;
        }
        missing.retain(|(n, _)| !self.in_flight.contains(n));
        if missing.is_empty() {
            return;
        }
        self.in_flight.extend(missing.iter().map(|m| m.0));
        let src = self.src.clone();
        let generation = self.generation;
        let work = platform::background(cx, move || {
            let cells = src.cells_batch(&missing);
            missing
                .into_iter()
                .map(|m| m.0)
                .zip(cells)
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let rows = work.await;
            let _ = this.update(cx, |table, cx| {
                if table.model.generation != generation {
                    return;
                }
                for (node, c) in rows {
                    table.model.in_flight.remove(&node);
                    table.model.shown.insert(node, c);
                }
                cx.notify();
            });
        })
        .detach();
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

    fn target(&self, row: u64) -> Option<Target> {
        self.src.target(self.tree.row(row)?.node)
    }

    fn reformat(&mut self) {
        self.shown.clear();
        self.shown_rows = 0..0;
        self.in_flight.clear();
        self.generation += 1;
    }
}

impl<S: TreeSource> VTable<TreeModel<S>> {
    /// Expands the tree down `chain` (a node of the first level, one of its children, and so
    /// on) and selects the last node, scrolling the least that shows it. Expansions keep the
    /// first visible row in place, as a click would. Child lists computed in the background
    /// are waited for; the result lands in [`TreeModel::revealed`].
    pub(crate) fn reveal(&mut self, chain: Vec<S::Node>, cx: &mut Context<Self>) {
        self.model.revealed = None;
        self.model.reveal = (!chain.is_empty()).then(|| Reveal {
            chain,
            path: Vec::new(),
        });
        self.continue_reveal(cx);
    }

    fn continue_reveal(&mut self, cx: &mut Context<Self>) {
        // Each turn either descends one level or expands one node; a node expanded in the
        // background ends the turn and the fill resumes it.
        while let Some(r) = self.model.reveal.as_ref() {
            match self.model.tree.expansion(&r.path) {
                Some(true) => {}
                Some(false) => return,
                None => {
                    let Some(row) = self.model.tree.row_of_path(&r.path) else {
                        self.end_reveal(None);
                        return;
                    };
                    self.toggle(row, cx);
                    if self.model.tree.expansion(&r_path(self)) != Some(true) {
                        return;
                    }
                }
            }
            let Some(r) = self.model.reveal.as_ref() else {
                return;
            };
            let Some(&want) = r.chain.get(r.path.len()) else {
                self.end_reveal(None);
                return;
            };
            let Some(ci) = self.model.tree.find_child(&r.path, u64::MAX, |n| n == want) else {
                self.end_reveal(None);
                return;
            };
            let done = {
                let Some(r) = self.model.reveal.as_mut() else {
                    return;
                };
                r.path.push(ci);
                r.path.len() == r.chain.len()
            };
            if done {
                let path = r_path(self);
                let row = self.model.tree.row_of_path(&path);
                if let Some(row) = row {
                    self.select(row, cx);
                }
                self.end_reveal(row);
                return;
            }
        }
    }

    fn end_reveal(&mut self, row: Option<u64>) {
        if let Some(r) = self.model.reveal.take()
            && let Some(&node) = r.chain.last()
        {
            self.model.revealed = Some(Revealed {
                node,
                row,
                path: r.path,
            });
        }
    }
}

fn r_path<S: TreeSource>(t: &VTable<TreeModel<S>>) -> Vec<u32> {
    t.model
        .reveal
        .as_ref()
        .map_or_else(Vec::new, |r| r.path.clone())
}

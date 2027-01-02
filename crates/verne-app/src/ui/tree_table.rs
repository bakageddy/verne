//! A lazy tree-table: a [`TableModel`] over a [`TreeSource`], flattened by [`LazyTree`], or
//! over a tree open on a server ([`TreeSrc::Remote`]), whose visible rows it pages through.
//!
//! A node's child list is computed once when it is expanded: on the UI thread when the source
//! says it is cheap, otherwise on the background executor (the row shows `...` until it lands).
//! Rows are formatted when they first become visible and the formatted cells are dropped when
//! they scroll away, so the cache holds one screen of rows. A source whose rows read the dump
//! (names of fields, text of strings) has them formatted on the background executor; they draw
//! as placeholders until they land.
//!
//! A remote tree keeps its expanded state on the server: the table asks for pages of visible
//! rows (two at a time), and a toggle, a sort or a reveal is sent and answered with the new row
//! count, after which the pages are asked for again.

#[cfg(not(target_family = "wasm"))]
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
#[cfg(target_family = "wasm")]
use std::marker::PhantomData;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_kit::{Context, SharedString};

use crate::data::TreeSrc;
use crate::lazy_tree::{ChildList, Expanding, LazyTree, RowRef, Toggle};
use crate::paging::{PageCache, PageRequest};
use crate::platform;
use crate::remote::FromTreeSpec;
use crate::remote::client::RemoteTree;
use crate::remote::proto::{TreeHead, TreeRow};
use crate::ui::paged::{PAGE_ROWS, REMOTE_IN_FLIGHT};
use crate::ui::vtable::{
    Anchor, ColumnSpec, Row, RowKey, SortKey, TableEvent, TableModel, Target, TreeInfo, VTable,
};

/// Children of a list looked at for rows to expand again after a sort.
pub(crate) const REEXPAND_SCAN: u64 = 50_000;

/// Children lists at most this expensive are computed on the UI thread.
pub(crate) const SYNC_COST: u64 = 1 << 16;

/// Row keys a remote tree remembers before it keeps only those near the last page.
const REMOTE_KEYS: usize = 1 << 13;
/// Rows on each side of the last page whose keys stay when the others are dropped.
const KEYS_NEAR: u64 = 1 << 12;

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
    mode: Mode<S>,
    /// Bumped when the tree is replaced ([`TreeModel::set_tree`]): replies for the old one
    /// are dropped.
    serial: u64,
    /// Background child computations (a direct tree), or toggles and sorts sent (a remote
    /// one), not back yet.
    pub pending: usize,
    /// How the last walk ended. For a remote tree its `path` is empty.
    pub revealed: Option<Revealed<S::Node>>,
}

/// What a [`TreeModel`] shows.
#[cfg_attr(
    not(target_family = "wasm"),
    expect(
        clippy::large_enum_variant,
        reason = "one per table, and the pending state is short-lived"
    )
)]
enum Mode<S: TreeSource> {
    Direct(Local<S>),
    Remote(Served<S>),
    /// Only the columns, until the tree arrives.
    Pending(Vec<ColumnSpec>),
}

/// A tree built in this process.
struct Local<S: TreeSource> {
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
    /// Nodes expanded before a sort: expanded again as their parents' lists arrive.
    reexpand: HashSet<S::Node>,
    /// A walk down to a node in progress ([`VTable::reveal`]).
    reveal: Option<Reveal<S::Node>>,
}

/// The direct twin of a remote tree: natively the same tree built here, which only the
/// self-check and the page comparison read; nothing in the browser.
#[cfg(not(target_family = "wasm"))]
type Twin<S> = Arc<S>;
#[cfg(target_family = "wasm")]
type Twin<S> = PhantomData<fn() -> S>;

/// A tree open on a server.
struct Served<S: TreeSource> {
    tree: Arc<RemoteTree>,
    twin: Twin<S>,
    /// The last head the server gave (a sort answers a new one).
    head: TreeHead,
    /// The last row count the server gave.
    count: u64,
    cache: PageCache<TreeRow>,
    /// Page requests waiting for one of the [`REMOTE_IN_FLIGHT`] slots, or for a change to
    /// be answered.
    queued: VecDeque<PageRequest>,
    /// Page requests sent and not answered yet.
    in_flight: usize,
    /// The paths of rows seen since the tree last changed shape, by row: what
    /// [`TableModel::row_key`] and [`TableModel::row_of_key`] answer.
    keys: HashMap<u64, RowKey>,
    /// The row a toggle was sent for.
    toggling: Option<u64>,
    /// Toggles, sorts and reveals sent and not answered: pages wait for them.
    changing: usize,
    /// Reveals sent and not answered.
    revealing: usize,
    /// A row revealed before its page arrived: selected again when it does, for its target.
    reselect: Option<u64>,
    #[cfg(not(target_family = "wasm"))]
    probe: Probe<S>,
}

/// Natively, all visible rows of a remote tree (up to [`PROBE_ROWS`]), asked for again after
/// each change: what the self-check reads of rows off the screen ([`TreeModel::row`]).
#[cfg(not(target_family = "wasm"))]
struct Probe<S: TreeSource> {
    /// The rows as of the last change, or none.
    rows: Vec<TreeRow>,
    /// Bumped when the tree changes shape: an older fetch is dropped.
    shape: u64,
    /// Fetches sent and not answered.
    out: usize,
    /// The twin's child lists read so far.
    kids: RefCell<HashMap<S::Node, S::Kids>>,
}

/// The most rows a [`Probe`] asks for.
#[cfg(not(target_family = "wasm"))]
const PROBE_ROWS: u64 = 1 << 20;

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

impl<S: TreeSource> Local<S> {
    fn new(src: Arc<S>, base: u64) -> Self {
        let tree = LazyTree::new(src.root());
        Self {
            src,
            tree,
            shown: HashMap::new(),
            shown_rows: 0..0,
            in_flight: HashSet::new(),
            generation: base,
            epoch: base,
            reexpand: HashSet::new(),
            reveal: None,
        }
    }

    fn set_source(&mut self, src: Arc<S>) {
        self.src = src;
        self.shown.clear();
        self.shown_rows = 0..0;
        self.in_flight.clear();
        self.generation += 1;
    }
}

impl<S: TreeSource> Served<S> {
    /// Drops the pages and the keys: the tree changed shape.
    fn reset(&mut self) {
        self.reselect = None;
        self.cache.reset();
        self.queued.clear();
        self.keys.clear();
        #[cfg(not(target_family = "wasm"))]
        {
            self.probe.rows.clear();
            self.probe.shape += 1;
            self.probe.kids.get_mut().clear();
        }
    }

    /// A toggle of `row` answered: the new row count, the keys seen moved as the rows did.
    fn toggled(&mut self, row: u64, count: Option<u64>) {
        self.changing -= 1;
        self.toggling = None;
        let Some(count) = count else {
            return;
        };
        let (removed, added) = (
            self.count.saturating_sub(count),
            count.saturating_sub(self.count),
        );
        self.keys = self
            .keys
            .drain()
            .filter_map(|(r, key)| {
                if r <= row {
                    Some((r, key))
                } else if r <= row + removed {
                    None
                } else {
                    Some((r + added - removed, key))
                }
            })
            .collect();
        self.count = count;
        self.reselect = None;
        self.cache.reset();
        self.queued.clear();
        #[cfg(not(target_family = "wasm"))]
        {
            self.probe.rows.clear();
            self.probe.shape += 1;
        }
    }

    /// Remembers the keys of rows `rows`, now in the cache.
    fn note_keys(&mut self, rows: Range<u64>) {
        if self.keys.len() > REMOTE_KEYS {
            let near = rows.start.saturating_sub(KEYS_NEAR)..rows.end.saturating_add(KEYS_NEAR);
            self.keys.retain(|r, _| near.contains(r));
        }
        for r in rows {
            if let Some(t) = self.cache.get(r) {
                self.keys.insert(r, t.path.clone());
            }
        }
    }

    /// Remembers the keys of rows `rows` the probe has (the self-check selects and scrolls
    /// to rows whose pages may not be here yet).
    #[cfg(not(target_family = "wasm"))]
    fn probe_keys(&mut self, rows: Range<u64>) {
        for r in rows {
            let Some(t) = usize::try_from(r).ok().and_then(|i| self.probe.rows.get(i)) else {
                break;
            };
            self.keys.entry(r).or_insert_with(|| t.path.clone());
        }
    }

    /// Row `row` from the cache or the probe.
    #[cfg(not(target_family = "wasm"))]
    fn known(&self, row: u64) -> Option<&TreeRow> {
        self.cache
            .get(row)
            .or_else(|| self.probe.rows.get(usize::try_from(row).ok()?))
    }

    /// The twin's node and parent of known row `row`, found by walking its path.
    #[cfg(not(target_family = "wasm"))]
    fn twin_row(&self, row: u64) -> Option<(S::Node, S::Node)> {
        let path = &self.known(row)?.path;
        if path.is_empty() {
            return None;
        }
        let mut kids = self.probe.kids.borrow_mut();
        let (mut node, mut parent) = (self.twin.root(), self.twin.root());
        for &i in path {
            parent = node;
            node = kids
                .entry(parent)
                .or_insert_with(|| self.twin.children(parent))
                .at(i)?;
        }
        Some((node, parent))
    }
}

/// Whether a remote page matches the twin's nodes at its rows' paths; `None` when no row was
/// compared (their parents' lists cost more than [`SYNC_COST`] to compute).
#[cfg(not(target_family = "wasm"))]
fn same_tree_page<S: TreeSource>(twin: &S, page: &[TreeRow]) -> Option<bool> {
    // The child lists read, by parent.
    let mut lists: HashMap<S::Node, S::Kids> = HashMap::new();
    let mut compared = false;
    for t in page {
        let Some((&last, above)) = t.path.split_last() else {
            return Some(false);
        };
        let mut parent = twin.root();
        for &i in above {
            let kids = lists.entry(parent).or_insert_with(|| twin.children(parent));
            let Some(n) = kids.at(i) else {
                return Some(false);
            };
            parent = n;
        }
        if !lists.contains_key(&parent) && twin.cost(parent) > SYNC_COST {
            continue;
        }
        let kids = lists.entry(parent).or_insert_with(|| twin.children(parent));
        let Some(node) = kids.at(last) else {
            return Some(false);
        };
        let d = twin.cells(node, parent);
        let same = d.cells == t.row.cells
            && d.kind == t.row.kind
            && twin.expandable(node) == t.expandable
            && twin.target(node) == t.target
            && usize::try_from(t.depth).ok() == Some(t.path.len() - 1);
        if !same {
            return Some(false);
        }
        compared = true;
    }
    compared.then_some(true)
}

impl<S: TreeSource> TreeModel<S> {
    pub(crate) fn new(src: Arc<S>) -> Self {
        Self::over(TreeSrc::Direct(src))
    }

    /// A model over `src`; a direct tree lists its first level when the table starts.
    pub(crate) fn over(src: TreeSrc<S>) -> Self {
        Self {
            mode: Mode::of(src, 0),
            serial: 0,
            pending: 0,
            revealed: None,
        }
    }

    /// Replaces the tree (use inside [`VTable::mutate`]): what was expanded, asked for or
    /// walked to goes with the old one; a direct tree lists its first level.
    pub(crate) fn set_tree(&mut self, src: TreeSrc<S>, cx: &mut Context<VTable<Self>>) {
        let base = match &self.mode {
            Mode::Direct(l) => l.generation.max(l.epoch),
            _ => 0,
        }
        .max(self.serial)
            + 1;
        self.mode = Mode::of(src, base);
        self.serial = base;
        self.pending = 0;
        self.revealed = None;
        self.start(cx);
    }

    /// Replaces the source with the same summary computed again: expansions, scroll and
    /// selection stay when the nodes are the same; otherwise the tree starts again (the scroll
    /// stays on the same row number).
    pub(crate) fn refresh_source(&mut self, src: Arc<S>, cx: &mut Context<VTable<Self>>) {
        let Mode::Direct(l) = &mut self.mode else {
            self.set_tree(TreeSrc::Direct(src), cx);
            return;
        };
        if l.src.same_nodes(&src) {
            l.set_source(src);
            return;
        }
        let base = l.generation.max(l.epoch) + 1;
        let expanded: HashSet<S::Node> = l.tree.expanded_nodes().into_iter().collect();
        let mut fresh = Local::new(src, base);
        fresh.reexpand = expanded;
        self.mode = Mode::Direct(fresh);
        self.pending = 0;
        self.revealed = None;
        self.start(cx);
    }

    /// Replaces the source with one over the same nodes (the same tree with more data, as
    /// when the full stage arrives): expansions, scroll and selection stay; rows are formatted
    /// again. Child lists already read stay as they are. Does nothing to a tree that is not
    /// direct.
    pub(crate) fn set_source(&mut self, src: Arc<S>) {
        if let Mode::Direct(l) = &mut self.mode {
            l.set_source(src);
        }
    }

    /// Whether the tree has not arrived yet.
    pub(crate) fn is_pending(&self) -> bool {
        matches!(self.mode, Mode::Pending(_))
    }

    /// Whether the tree is built in this process.
    pub(crate) fn is_direct(&self) -> bool {
        matches!(self.mode, Mode::Direct(_))
    }

    /// Whether a [`VTable::reveal`] is still walking, or a reveal sent is not answered yet.
    pub(crate) fn revealing(&self) -> bool {
        match &self.mode {
            Mode::Direct(l) => l.reveal.is_some(),
            Mode::Remote(r) => r.revealing > 0,
            Mode::Pending(_) => false,
        }
    }

    /// The tree in this process: the direct source, or a remote tree's twin (natively).
    ///
    /// # Panics
    ///
    /// With no tree yet, or a remote tree on wasm (no twin there): for the self-check and
    /// the views that read a direct tree.
    pub(crate) fn source(&self) -> &Arc<S> {
        match &self.mode {
            Mode::Direct(l) => &l.src,
            #[cfg(not(target_family = "wasm"))]
            Mode::Remote(r) => &r.twin,
            #[cfg(target_family = "wasm")]
            Mode::Remote(_) => panic!("TreeModel::source: a remote tree has no direct twin"),
            Mode::Pending(_) => panic!("TreeModel::source: the tree has not arrived yet"),
        }
    }

    /// Visible row `row`. For a remote tree: once its page is here, with its node found in
    /// the twin (natively); always `None` on wasm.
    pub(crate) fn row(&self, row: u64) -> Option<RowRef<S::Node>> {
        match &self.mode {
            Mode::Direct(l) => l.tree.row(row),
            #[cfg(target_family = "wasm")]
            Mode::Remote(_) => None,
            #[cfg(not(target_family = "wasm"))]
            Mode::Remote(r) => {
                let t = r.known(row)?;
                let (node, parent) = r.twin_row(row)?;
                Some(RowRef {
                    node,
                    parent,
                    depth: t.depth,
                    expanded: t.expanded,
                    loading: r.toggling == Some(row),
                })
            }
            Mode::Pending(_) => None,
        }
    }

    /// Whether the first level is there (a remote tree opens with it).
    pub(crate) fn loaded(&self) -> bool {
        match &self.mode {
            Mode::Direct(l) => l.tree.root_loaded(),
            #[cfg(not(target_family = "wasm"))]
            Mode::Remote(r) => r.probe.out == 0,
            #[cfg(target_family = "wasm")]
            Mode::Remote(_) => true,
            Mode::Pending(_) => false,
        }
    }

    /// `(expanded nodes, child-list entries)` held; `(0, 0)` for a remote tree (the server
    /// holds them).
    pub(crate) fn stored(&self) -> (u64, u64) {
        match &self.mode {
            Mode::Direct(l) => l.tree.stored(),
            _ => (0, 0),
        }
    }

    fn local(&self) -> Option<&Local<S>> {
        match &self.mode {
            Mode::Direct(l) => Some(l),
            _ => None,
        }
    }

    fn local_mut(&mut self) -> Option<&mut Local<S>> {
        match &mut self.mode {
            Mode::Direct(l) => Some(l),
            _ => None,
        }
    }

    fn expand(&mut self, e: Expanding<S::Node>, cx: &mut Context<VTable<Self>>) {
        let Some(l) = self.local_mut() else {
            return;
        };
        if l.src.cost(e.node) <= SYNC_COST {
            let children = l.src.children(e.node);
            self.filled(&e, children, cx);
            return;
        }
        let src = l.src.clone();
        let epoch = l.epoch;
        self.pending += 1;
        cx.emit(TableEvent::Busy);
        let node = e.node;
        let work = platform::background(cx, move || src.children(node));
        cx.spawn(async move |this, cx| {
            let children = work.await;
            let _ = this.update(cx, |table, cx| {
                // A list of the tree a sort replaced: its pending count went with it.
                if table.model.local().is_none_or(|l| l.epoch != epoch) {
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
        let Some(l) = self.local_mut() else {
            return;
        };
        if l.tree.fill(e, children).is_none() {
            return;
        }
        l.shown_rows = 0..0; // rows moved
        if l.reexpand.is_empty() {
            return;
        }
        // Children that were expanded before the sort open again (the first ones of a long
        // list only: a sort of a huge list is not worth a walk of it).
        let n = l.tree.child_count(&e.path).unwrap_or(0).min(REEXPAND_SCAN);
        let mut path = e.path.clone();
        for i in 0..u32::try_from(n).unwrap_or(u32::MAX) {
            let Some(l) = self.local_mut() else {
                return;
            };
            let Some(node) = l.tree.child_at(&e.path, i) else {
                break;
            };
            if !l.reexpand.remove(&node) {
                continue;
            }
            path.push(i);
            if let Some(row) = l.tree.row_of_path(&path) {
                let src = l.src.clone();
                if let Toggle::Expanding(x) = l.tree.toggle(row, |n| src.expandable(n)) {
                    self.expand(x, cx);
                }
            }
            path.pop();
            if self.local().is_none_or(|l| l.reexpand.is_empty()) {
                break;
            }
        }
    }

    /// Natively, asks a remote tree for all its visible rows (when there are at most
    /// [`PROBE_ROWS`]), counted in `pending`, compared with the twin as a page is.
    #[cfg(not(target_family = "wasm"))]
    fn probe_all(&mut self, cx: &mut Context<VTable<Self>>) {
        let serial = self.serial;
        let Mode::Remote(r) = &mut self.mode else {
            return;
        };
        if r.count > PROBE_ROWS {
            return;
        }
        let fetch = r.tree.rows(0..r.count);
        let twin = Arc::clone(&r.twin);
        let shape = r.probe.shape;
        let work = cx.background_executor().spawn(async move {
            let rows = fetch.await.ok();
            if let Some(same) = rows.as_deref().and_then(|p| same_tree_page(&*twin, p)) {
                crate::data::count_page(same);
            }
            rows
        });
        r.probe.out += 1;
        self.pending += 1;
        cx.emit(TableEvent::Busy);
        cx.spawn(async move |this, cx| {
            let rows = work.await;
            let _ = this.update(cx, |table, cx| {
                if table.model.serial != serial {
                    return;
                }
                table.model.pending -= 1;
                if let Mode::Remote(r) = &mut table.model.mode {
                    r.probe.out -= 1;
                    if let Some(rows) = rows.filter(|_| r.probe.shape == shape) {
                        r.probe.rows = rows;
                    }
                }
                cx.emit(TableEvent::Busy);
                cx.notify();
            });
        })
        .detach();
    }

    /// Sends waiting remote page requests while a slot is free and no change is waiting for
    /// its answer, skipping those cancelled.
    fn send_queued(&mut self, cx: &mut Context<VTable<Self>>) {
        let serial = self.serial;
        let Mode::Remote(r) = &mut self.mode else {
            return;
        };
        while r.changing == 0 && r.in_flight < REMOTE_IN_FLIGHT {
            let Some(req) = r.queued.pop_front() else {
                return;
            };
            if req.cancel.load(Ordering::Relaxed) {
                continue;
            }
            let fetch = r.tree.rows(req.rows.clone());
            #[cfg(not(target_family = "wasm"))]
            let twin = Arc::clone(&r.twin);
            let work = cx.background_executor().spawn(async move {
                let page = fetch.await.ok();
                #[cfg(not(target_family = "wasm"))]
                if let Some(same) = page.as_deref().and_then(|p| same_tree_page(&*twin, p)) {
                    crate::data::count_page(same);
                }
                page
            });
            r.in_flight += 1;
            let (page, generation, rows) = (req.page, req.generation, req.rows);
            cx.spawn(async move |this, cx| {
                let page_rows = work.await;
                let _ = this.update(cx, |table, cx| {
                    if table.model.serial != serial {
                        return;
                    }
                    let Mode::Remote(r) = &mut table.model.mode else {
                        return;
                    };
                    r.in_flight -= 1;
                    // A failed fetch leaves the rows as placeholders.
                    let mut reselect = None;
                    if r.cache.arrived(page, generation, page_rows) {
                        r.note_keys(rows);
                        reselect = r.reselect.filter(|&s| r.cache.get(s).is_some());
                        cx.notify();
                    }
                    if let Some(row) = reselect {
                        r.reselect = None;
                        table.select(row, cx);
                    }
                    table.model.send_queued(cx);
                });
            })
            .detach();
        }
    }
}

impl<S: TreeSource> Mode<S> {
    fn of(src: TreeSrc<S>, base: u64) -> Self {
        match src {
            TreeSrc::Direct(s) => Self::Direct(Local::new(s, base)),
            TreeSrc::Remote {
                tree,
                #[cfg(not(target_family = "wasm"))]
                twin,
            } => {
                let head = tree.head().clone();
                Self::Remote(Served {
                    count: head.row_count,
                    head,
                    tree,
                    #[cfg(not(target_family = "wasm"))]
                    twin,
                    #[cfg(target_family = "wasm")]
                    twin: PhantomData,
                    cache: PageCache::new(PAGE_ROWS),
                    queued: VecDeque::new(),
                    in_flight: 0,
                    keys: HashMap::new(),
                    toggling: None,
                    changing: 0,
                    revealing: 0,
                    reselect: None,
                    #[cfg(not(target_family = "wasm"))]
                    probe: Probe {
                        rows: Vec::new(),
                        shape: 0,
                        out: 0,
                        kids: RefCell::new(HashMap::new()),
                    },
                })
            }
            TreeSrc::Pending(c) => Self::Pending(c),
        }
    }
}

impl<S: TreeSource> TableModel for TreeModel<S> {
    fn columns(&self) -> Vec<ColumnSpec> {
        match &self.mode {
            Mode::Direct(l) => l.src.columns(),
            Mode::Remote(r) => r.head.columns.clone(),
            Mode::Pending(c) => c.clone(),
        }
    }

    fn row_count(&self) -> u64 {
        match &self.mode {
            Mode::Direct(l) => l.tree.row_count(),
            Mode::Remote(r) => r.count,
            Mode::Pending(_) => 0,
        }
    }

    fn cells(&self, row: u64) -> Option<&[SharedString]> {
        match &self.mode {
            Mode::Direct(l) => {
                let r = l.tree.row(row)?;
                l.shown.get(&r.node).map(|c| &c[..])
            }
            Mode::Remote(r) => r.cache.get(row).map(|t| &t.row[..]),
            Mode::Pending(_) => None,
        }
    }

    fn kind(&self, row: u64) -> Option<crate::ui::style::Kind> {
        match &self.mode {
            Mode::Direct(l) => {
                let r = l.tree.row(row)?;
                l.shown.get(&r.node)?.kind
            }
            Mode::Remote(r) => r.cache.get(row)?.row.kind,
            Mode::Pending(_) => None,
        }
    }

    fn tree_info(&self, row: u64) -> Option<TreeInfo> {
        match &self.mode {
            Mode::Direct(l) => {
                let r = l.tree.row(row)?;
                Some(TreeInfo {
                    depth: r.depth,
                    expandable: l.src.expandable(r.node),
                    expanded: r.expanded,
                    loading: r.loading,
                })
            }
            Mode::Remote(r) => {
                #[cfg(not(target_family = "wasm"))]
                let t = r.known(row)?;
                #[cfg(target_family = "wasm")]
                let t = r.cache.get(row)?;
                Some(TreeInfo {
                    depth: t.depth,
                    expandable: t.expandable,
                    expanded: t.expanded,
                    loading: r.toggling == Some(row),
                })
            }
            Mode::Pending(_) => None,
        }
    }

    fn start(&mut self, cx: &mut Context<VTable<Self>>) {
        #[cfg(not(target_family = "wasm"))]
        self.probe_all(cx);
        let Some(l) = self.local() else {
            return;
        };
        let root = l.tree.root_ticket();
        self.expand(root, cx);
    }

    fn sortable(&self, col: usize) -> bool {
        match &self.mode {
            Mode::Direct(l) => l.src.sortable(col),
            Mode::Remote(r) => r.head.sortable.get(col).copied().unwrap_or(false),
            Mode::Pending(_) => false,
        }
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        match &self.mode {
            Mode::Direct(l) => l.src.sort_order(),
            Mode::Remote(r) => r
                .head
                .sort_order
                .and_then(|(c, d)| Some((usize::try_from(c).ok()?, d))),
            Mode::Pending(_) => None,
        }
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        match &self.mode {
            Mode::Direct(l) => l.src.sort_key(l.tree.row(row)?.node, col),
            #[cfg(not(target_family = "wasm"))]
            Mode::Remote(r) => r.twin.sort_key(r.twin_row(row)?.0, col),
            #[cfg(target_family = "wasm")]
            Mode::Remote(_) => None,
            Mode::Pending(_) => None,
        }
    }

    fn busy(&self) -> Option<SharedString> {
        (self.pending > 0).then(|| "Listing the rows".into())
    }

    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        let serial = self.serial;
        let l = match &mut self.mode {
            Mode::Direct(l) => l,
            Mode::Remote(r) => {
                let sort = r.tree.sort(col, descending);
                #[cfg(not(target_family = "wasm"))]
                let twin = Arc::clone(&r.twin);
                let work = cx.background_executor().spawn(async move {
                    let head = sort.await.ok()?;
                    #[cfg(not(target_family = "wasm"))]
                    let twin = Arc::new(twin.sorted_by(col, descending)?);
                    #[cfg(target_family = "wasm")]
                    let twin = PhantomData;
                    Some((head, twin))
                });
                r.changing += 1;
                self.pending += 1;
                cx.emit(TableEvent::Busy);
                cx.spawn(async move |this, cx| {
                    let sorted = work.await;
                    let _ = this.update(cx, |table, cx| {
                        if table.model.serial != serial {
                            return;
                        }
                        table.model.pending -= 1;
                        if let Mode::Remote(r) = &mut table.model.mode {
                            r.changing -= 1;
                        }
                        if let Some((head, twin)) = sorted {
                            table.mutate(Anchor::Top, cx, |m, _| {
                                if let Mode::Remote(r) = &mut m.mode {
                                    r.count = head.row_count;
                                    r.head = head;
                                    r.twin = twin;
                                    r.reset();
                                }
                            });
                        }
                        table.model.send_queued(cx);
                        #[cfg(not(target_family = "wasm"))]
                        table.model.probe_all(cx);
                        cx.emit(TableEvent::Busy);
                        cx.notify();
                    });
                })
                .detach();
                return true;
            }
            Mode::Pending(_) => return true,
        };
        let Some(src) = l.src.sorted_by(col, descending) else {
            // A fixed order: nothing to do, and not the owner's either.
            return true;
        };
        // A new tree: the levels read so far are in the old order. The rows expanded before
        // open again as their parents' lists arrive.
        let base = l.generation.max(l.epoch) + 1;
        let expanded: HashSet<S::Node> = l.tree.expanded_nodes().into_iter().collect();
        let mut fresh = Local::new(Arc::new(src), base);
        fresh.reexpand = expanded;
        self.mode = Mode::Direct(fresh);
        self.pending = 0;
        self.revealed = None;
        self.start(cx);
        true
    }

    fn rows_needed(&mut self, rows: Range<u64>, cx: &mut Context<VTable<Self>>) {
        let l = match &mut self.mode {
            Mode::Direct(l) => l,
            Mode::Remote(r) => {
                #[cfg(not(target_family = "wasm"))]
                r.probe_keys(rows.clone());
                let reqs = r.cache.want(rows, r.count);
                r.queued.extend(reqs);
                self.send_queued(cx);
                return;
            }
            Mode::Pending(_) => return,
        };
        if rows == l.shown_rows {
            return;
        }
        let mut next = HashMap::with_capacity(l.shown.len().max(64));
        let mut missing = Vec::new();
        for k in rows.clone() {
            let Some(r) = l.tree.row(k) else { break };
            match l.shown.remove(&r.node) {
                Some(c) => {
                    next.insert(r.node, c);
                }
                None => missing.push((r.node, r.parent)),
            }
        }
        l.shown = next;
        l.shown_rows = rows;
        if !l.src.slow_cells() {
            let cells = l.src.cells_batch(&missing);
            for ((node, _), c) in missing.into_iter().zip(cells) {
                l.shown.insert(node, c);
            }
            return;
        }
        missing.retain(|(n, _)| !l.in_flight.contains(n));
        if missing.is_empty() {
            return;
        }
        l.in_flight.extend(missing.iter().map(|m| m.0));
        let src = l.src.clone();
        let generation = l.generation;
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
                let Some(l) = table.model.local_mut() else {
                    return;
                };
                if l.generation != generation {
                    return;
                }
                for (node, c) in rows {
                    l.in_flight.remove(&node);
                    l.shown.insert(node, c);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A remote tree sends the toggle and shows the row as loading until the answer; a
    /// toggle while another change is unanswered is dropped (its row number may be stale).
    fn toggle(&mut self, row: u64, cx: &mut Context<VTable<Self>>) {
        let serial = self.serial;
        let l = match &mut self.mode {
            Mode::Direct(l) => l,
            Mode::Remote(r) => {
                if r.changing > 0
                    || row >= r.count
                    || r.cache.get(row).is_some_and(|t| !t.expandable)
                {
                    return;
                }
                let reply = r.tree.toggle(row);
                r.toggling = Some(row);
                r.changing += 1;
                self.pending += 1;
                cx.emit(TableEvent::Busy);
                cx.spawn(async move |this, cx| {
                    let count = reply.await.ok();
                    let _ = this.update(cx, |table, cx| {
                        if table.model.serial != serial {
                            return;
                        }
                        table.model.pending -= 1;
                        table.mutate(Anchor::Keep, cx, |m, _| {
                            if let Mode::Remote(r) = &mut m.mode {
                                r.toggled(row, count);
                            }
                        });
                        table.model.send_queued(cx);
                        #[cfg(not(target_family = "wasm"))]
                        table.model.probe_all(cx);
                        cx.emit(TableEvent::Busy);
                    });
                })
                .detach();
                return;
            }
            Mode::Pending(_) => return,
        };
        let src = l.src.clone();
        match l.tree.toggle(row, |n| src.expandable(n)) {
            Toggle::Collapsed(_) => l.shown_rows = 0..0,
            Toggle::Expanding(e) => self.expand(e, cx),
            Toggle::Nothing => {}
        }
    }

    fn row_key(&self, row: u64) -> Option<RowKey> {
        match &self.mode {
            Mode::Direct(l) => l.tree.path_of(row),
            Mode::Remote(r) => r.keys.get(&row).cloned(),
            Mode::Pending(_) => None,
        }
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        match &self.mode {
            Mode::Direct(l) => l.tree.row_of_path(key),
            Mode::Remote(r) => r.keys.iter().find(|(_, k)| k[..] == *key).map(|(&r, _)| r),
            Mode::Pending(_) => None,
        }
    }

    fn target(&self, row: u64) -> Option<Target> {
        match &self.mode {
            Mode::Direct(l) => l.src.target(l.tree.row(row)?.node),
            Mode::Remote(r) => r.cache.get(row)?.target,
            Mode::Pending(_) => None,
        }
    }

    fn reformat(&mut self) {
        match &mut self.mode {
            Mode::Direct(l) => {
                l.shown.clear();
                l.shown_rows = 0..0;
                l.in_flight.clear();
                l.generation += 1;
            }
            Mode::Remote(r) => {
                r.cache.reset();
                r.queued.clear();
            }
            Mode::Pending(_) => {}
        }
    }
}

impl<S: TreeSource> VTable<TreeModel<S>> {
    /// Expands the tree down `chain` (a node of the first level, one of its children, and so
    /// on) and selects the last node, scrolling the least that shows it. Expansions keep the
    /// first visible row in place, as a click would. Child lists computed in the background
    /// are waited for; the result lands in [`TreeModel::revealed`]. Only for a direct tree.
    pub(crate) fn reveal(&mut self, chain: Vec<S::Node>, cx: &mut Context<Self>) {
        self.model.revealed = None;
        let Some(l) = self.model.local_mut() else {
            return;
        };
        l.reveal = (!chain.is_empty()).then(|| Reveal {
            chain,
            path: Vec::new(),
        });
        self.continue_reveal(cx);
    }

    fn continue_reveal(&mut self, cx: &mut Context<Self>) {
        // Each turn either descends one level or expands one node; a node expanded in the
        // background ends the turn and the fill resumes it.
        while let Some(l) = self.model.local()
            && let Some(r) = l.reveal.as_ref()
        {
            match l.tree.expansion(&r.path) {
                Some(true) => {}
                Some(false) => return,
                None => {
                    let Some(row) = l.tree.row_of_path(&r.path) else {
                        self.end_reveal(None);
                        return;
                    };
                    self.toggle(row, cx);
                    let path = r_path(self);
                    if self
                        .model
                        .local()
                        .is_none_or(|l| l.tree.expansion(&path) != Some(true))
                    {
                        return;
                    }
                }
            }
            let Some(l) = self.model.local() else {
                return;
            };
            let Some(r) = l.reveal.as_ref() else {
                return;
            };
            let Some(&want) = r.chain.get(r.path.len()) else {
                self.end_reveal(None);
                return;
            };
            let Some(ci) = l.tree.find_child(&r.path, u64::MAX, |n| n == want) else {
                self.end_reveal(None);
                return;
            };
            let done = {
                let Some(r) = self.model.local_mut().and_then(|l| l.reveal.as_mut()) else {
                    return;
                };
                r.path.push(ci);
                r.path.len() == r.chain.len()
            };
            if done {
                let path = r_path(self);
                let row = self.model.local().and_then(|l| l.tree.row_of_path(&path));
                if let Some(row) = row {
                    self.select(row, cx);
                }
                self.end_reveal(row);
                return;
            }
        }
    }

    fn end_reveal(&mut self, row: Option<u64>) {
        if let Some(r) = self.model.local_mut().and_then(|l| l.reveal.take())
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

impl<S: FromTreeSpec> VTable<TreeModel<S>>
where
    S::Node: From<u32>,
{
    /// Expands the tree down to the node that stands for `object`, selects it and scrolls it
    /// into view; the result lands in [`TreeModel::revealed`] (its row `None` when the tree
    /// does not show the object, and nothing else changes).
    pub(crate) fn reveal_object(&mut self, object: u32, cx: &mut Context<Self>) {
        let serial = self.model.serial;
        let reply = match &mut self.model.mode {
            Mode::Direct(l) => {
                if let Some(chain) = l.src.chain_to(object) {
                    self.reveal(chain, cx);
                } else {
                    self.model.revealed = Some(Revealed {
                        node: object.into(),
                        row: None,
                        path: Vec::new(),
                    });
                }
                return;
            }
            Mode::Remote(r) => {
                r.changing += 1;
                r.revealing += 1;
                r.tree.reveal(object)
            }
            Mode::Pending(_) => return,
        };
        self.model.revealed = None;
        cx.emit(TableEvent::Busy);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = reply.await.ok();
            let _ = this.update(cx, |table, cx| {
                if table.model.serial != serial {
                    return;
                }
                if let Mode::Remote(r) = &mut table.model.mode {
                    r.changing -= 1;
                    r.revealing -= 1;
                }
                if let Some((row, count)) = answer {
                    if let Some(row) = row {
                        table.mutate(Anchor::Keep, cx, |m, _| {
                            if let Mode::Remote(r) = &mut m.mode {
                                r.count = count;
                                r.reset();
                                r.reselect = Some(row);
                            }
                        });
                        table.select(row, cx);
                    }
                    table.model.revealed = Some(Revealed {
                        node: object.into(),
                        row,
                        path: Vec::new(),
                    });
                }
                table.model.send_queued(cx);
                #[cfg(not(target_family = "wasm"))]
                table.model.probe_all(cx);
                cx.emit(TableEvent::Busy);
                cx.notify();
            });
        })
        .detach();
    }
}

fn r_path<S: TreeSource>(t: &VTable<TreeModel<S>>) -> Vec<u32> {
    t.model
        .local()
        .and_then(|l| l.reveal.as_ref())
        .map_or_else(Vec::new, |r| r.path.clone())
}

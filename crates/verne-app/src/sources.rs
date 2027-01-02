//! The app's two main data sources: the class histogram (a [`RowSource`]) and the dominator
//! tree (a [`TreeSource`]). Both hold the [`Heap`] behind an `Arc`, read the index through the
//! engine's views and format only the rows asked for.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use verne_engine::{
    DomChildren, HistogramGrouping, HistogramOptions, HistogramScope, HistogramSort, Pattern,
    Query, Via, first_vias_to,
};
use verne_index::HeapView as IndexView;

use crate::adapter::{DOM_ROOT, DomNode, Heap};
use crate::format::{group_digits, percent, size};
use crate::lazy_tree::ChildList;
use crate::objects::{size_cells, target_in};
use crate::remote::proto::{RowsKind, TreeKind};
use crate::remote::{FromSpec, FromTreeSpec};
use crate::ui::paged::RowSource;
use crate::ui::style::Kind;
use crate::ui::tree_table::TreeSource;
use crate::ui::vtable::{ColumnSpec, Row, SortKey, Target};

/// Histogram columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum HistCol {
    Name,
    Objects,
    Shallow,
    Retained,
    Share,
}

impl HistCol {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Name => 0,
            Self::Objects => 1,
            Self::Shallow => 2,
            Self::Retained => 3,
            Self::Share => 4,
        }
    }

    pub(crate) fn from_index(col: usize) -> Self {
        [
            Self::Name,
            Self::Objects,
            Self::Shallow,
            Self::Retained,
            Self::Share,
        ]
        .get(col)
        .copied()
        .unwrap_or(Self::Shallow)
    }
}

/// Which objects a histogram counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum HistScope {
    /// Every object with the graph stage, the reachable ones with the full stage.
    Heap,
    /// The objects no GC root keeps alive (needs the full stage).
    Unreachable,
}

/// A sort, a grouping and a filter of the histogram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistQuery {
    pub sort: HistCol,
    pub descending: bool,
    /// Case-insensitive substring of the row's name, or a regular expression found in it;
    /// empty keeps every row.
    pub filter: String,
    pub regex: bool,
    #[serde(with = "GroupingDef")]
    pub grouping: HistogramGrouping,
    pub scope: HistScope,
}

/// The engine's [`HistogramGrouping`] as serde sees it (the engine does not deserialize it).
#[derive(Serialize, Deserialize)]
#[serde(remote = "HistogramGrouping")]
enum GroupingDef {
    Class,
    Superclass,
    ClassLoader,
    Package,
}

impl Default for HistQuery {
    fn default() -> Self {
        Self {
            sort: HistCol::Shallow,
            descending: true,
            filter: String::new(),
            regex: false,
            grouping: HistogramGrouping::Class,
            scope: HistScope::Heap,
        }
    }
}

/// A row that is not a class of the heap's histogram: a group (superclass, loader, package)
/// or a class counted over another scope. Its figures are kept (they are not in the index).
#[derive(Debug, Clone)]
pub(crate) struct GroupRow {
    /// The class, or the loader object; `None` for a package.
    pub key: Option<u32>,
    pub label: SharedString,
    pub objects: u64,
    pub shallow: u64,
    pub retained: Option<u64>,
}

/// The rows of one query, in display order.
enum Rows {
    /// The heap's classes: one `u32` per class shown, their figures read from the index.
    Classes(Vec<u32>),
    /// Groups, or classes of another scope: one [`GroupRow`] each (bounded by the classes).
    Groups(Vec<GroupRow>),
}

/// One query's result. Bounded by the class count, not the object count.
pub(crate) struct Histogram {
    heap: Arc<Heap>,
    rows: Rows,
    grouping: HistogramGrouping,
    /// Bytes the share column divides by: the scope's shallow bytes.
    total: u64,
    /// The order of the rows: `(column, descending)`.
    sort: (usize, bool),
    /// Whether any row has a retained size (the column sorts only then).
    retained: bool,
    /// Why there are no rows, when the query could not run (a bad regular expression).
    pub error: Option<String>,
}

/// What a histogram's view reads about its rows besides the rows ([`FromSpec::Info`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistInfo {
    /// [`Histogram::error`].
    pub error: Option<String>,
    /// [`Histogram::has_retained`].
    pub has_retained: bool,
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// `(objects, shallow bytes, retained bytes)` of `class` as the histogram shows it: reachable
/// objects and the class's retained size with the full stage (as `verne histogram`), every
/// object and no retained size with the graph stage.
fn class_values(v: &IndexView<'_>, class: u32) -> (u64, u64, Option<u64>) {
    match v.full.as_ref() {
        Some(f) => {
            let h = f
                .reachable_histogram
                .get(class as usize)
                .copied()
                .unwrap_or([0, 0]);
            (h[0], h[1], f.class_retained.get(class as usize).copied())
        }
        None => (
            v.histogram.instances(class),
            v.histogram.shallow_bytes(class),
            None,
        ),
    }
}

fn class_name<'v>(v: &IndexView<'v>, class: u32) -> &'v str {
    v.classes.get(class).map_or("?", |c| c.name.as_str())
}

impl Histogram {
    /// Runs `q` (on the background executor: it sorts up to a class count of entries).
    /// The rows through [`verne_engine::histogram`] (over the heap: every object with the graph
    /// stage, the reachable ones with the full stage; or the unreachable ones), then the
    /// substring filter and the orders the engine does not give (by name, smallest first).
    pub(crate) fn build(heap: Arc<Heap>, q: &HistQuery) -> Self {
        let sort = (q.sort.index(), q.descending);
        match Self::rows(&heap, q) {
            Ok((rows, total)) => {
                let retained = match &rows {
                    Rows::Classes(_) => heap.has_full(),
                    Rows::Groups(g) => g.iter().any(|r| r.retained.is_some()),
                };
                Self {
                    heap,
                    rows,
                    grouping: q.grouping,
                    total,
                    sort,
                    retained,
                    error: None,
                }
            }
            Err(e) => Self {
                heap,
                rows: Rows::Groups(Vec::new()),
                grouping: q.grouping,
                total: 0,
                sort,
                retained: false,
                error: Some(e),
            },
        }
    }

    fn rows(heap: &Heap, q: &HistQuery) -> Result<(Rows, u64), String> {
        let sort = match q.sort {
            HistCol::Objects => HistogramSort::Count,
            HistCol::Retained => HistogramSort::Retained,
            HistCol::Name | HistCol::Shallow | HistCol::Share => HistogramSort::Shallow,
        };
        let pattern = if q.regex && !q.filter.is_empty() {
            Some(Pattern::find(&q.filter).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let opts = HistogramOptions {
            grouping: q.grouping,
            sort,
            filter: pattern.as_ref(),
            retained: true,
            min_objects: 1,
            ..HistogramOptions::default()
        };
        let scope = match q.scope {
            HistScope::Heap => HistogramScope::Heap,
            HistScope::Unreachable => HistogramScope::Unreachable,
        };
        let v = heap.session.index().map_err(|e| e.to_string())?;
        let h = verne_engine::histogram(&v, scope, &opts).map_err(|e| e.to_string())?;
        let keep = |label: &str| q.regex || contains_ignore_ascii_case(label, &q.filter);
        let by_index = q.grouping == HistogramGrouping::Class && q.scope == HistScope::Heap;
        let rows = if by_index {
            let mut order: Vec<u32> = h
                .rows
                .iter()
                .filter(|r| keep(r.label))
                .filter_map(|r| r.key_id)
                .collect();
            if q.sort == HistCol::Name {
                order.sort_by(|&a, &b| class_name(&v, a).cmp(class_name(&v, b)).then(a.cmp(&b)));
                if q.descending {
                    order.reverse();
                }
            } else if !q.descending {
                order.reverse();
            }
            Rows::Classes(order)
        } else {
            let mut rows: Vec<GroupRow> = h
                .rows
                .iter()
                .filter(|r| keep(r.label))
                .map(|r| GroupRow {
                    key: r.key_id,
                    label: if r.label.is_empty() {
                        // Primitive arrays and classes of the unnamed package.
                        "(no package)".into()
                    } else {
                        r.label.to_owned().into()
                    },
                    objects: r.objects,
                    shallow: r.shallow_bytes,
                    retained: r.retained_bytes,
                })
                .collect();
            if q.sort == HistCol::Name {
                rows.sort_by(|a, b| a.label.cmp(&b.label).then(a.key.cmp(&b.key)));
                if q.descending {
                    rows.reverse();
                }
            } else if !q.descending {
                rows.reverse();
            }
            Rows::Groups(rows)
        };
        Ok((rows, h.shallow_bytes))
    }

    /// The class (or group key) of a row.
    pub(crate) fn class_at(&self, row: u64) -> Option<u32> {
        let i = usize::try_from(row).ok()?;
        match &self.rows {
            Rows::Classes(o) => o.get(i).copied(),
            Rows::Groups(g) => g.get(i)?.key,
        }
    }

    /// `(objects, shallow, retained)` of a row, for the self-check.
    pub(crate) fn values(&self, row: u64) -> Option<(u64, u64, Option<u64>)> {
        let i = usize::try_from(row).ok()?;
        match &self.rows {
            Rows::Classes(o) => {
                let v = self.heap.session.index().ok()?;
                Some(class_values(&v, *o.get(i)?))
            }
            Rows::Groups(g) => g.get(i).map(|r| (r.objects, r.shallow, r.retained)),
        }
    }

    /// The name of a row, for the self-check.
    pub(crate) fn name(&self, row: u64) -> Option<String> {
        let i = usize::try_from(row).ok()?;
        match &self.rows {
            Rows::Classes(o) => {
                let v = self.heap.session.index().ok()?;
                Some(class_name(&v, *o.get(i)?).to_owned())
            }
            Rows::Groups(g) => g.get(i).map(|r| r.label.to_string()),
        }
    }

    pub(crate) fn has_retained(&self) -> bool {
        self.heap.has_full()
    }

    fn kind(&self) -> Kind {
        match self.grouping {
            HistogramGrouping::Class | HistogramGrouping::Superclass => Kind::Class,
            HistogramGrouping::ClassLoader => Kind::ClassLoader,
            HistogramGrouping::Package => Kind::Package,
        }
    }

    fn len(&self) -> usize {
        match &self.rows {
            Rows::Classes(o) => o.len(),
            Rows::Groups(g) => g.len(),
        }
    }
}

impl Histogram {
    /// The columns of a histogram grouped by `grouping`.
    pub(crate) fn columns_for(grouping: HistogramGrouping) -> Vec<ColumnSpec> {
        let first = match grouping {
            HistogramGrouping::Class => "Class name",
            HistogramGrouping::Superclass => "Class and its subclasses",
            HistogramGrouping::ClassLoader => "Class loader",
            HistogramGrouping::Package => "Package",
        };
        vec![
            ColumnSpec::name(first, 320.),
            ColumnSpec::number("Objects", 120.),
            ColumnSpec::number("Shallow bytes", 150.),
            ColumnSpec::number("Retained bytes (min)", 190.),
            ColumnSpec::share("% of shallow", 150.),
        ]
    }
}

impl RowSource for Histogram {
    fn columns(&self) -> Vec<ColumnSpec> {
        Self::columns_for(self.grouping)
    }

    fn row_count(&self) -> u64 {
        self.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        let Ok(v) = self.heap.session.index() else {
            return Vec::new();
        };
        let full = v.full.is_some();
        let kind = Some(self.kind());
        let row = |name: SharedString, objects: u64, shallow: u64, retained: Option<u64>| {
            let retained = match retained {
                Some(r) => size(r),
                // Not computed for this grouping, or not there yet.
                None if full => String::new(),
                None => "\u{2026}".to_owned(),
            };
            let cells: [SharedString; 5] = [
                name,
                group_digits(objects).into(),
                size(shallow).into(),
                retained.into(),
                percent(shallow, self.total).into(),
            ];
            Row::from(cells).with_kind(kind)
        };
        let range = usize::try_from(rows.start).unwrap_or(usize::MAX)
            ..usize::try_from(rows.end).unwrap_or(usize::MAX);
        match &self.rows {
            Rows::Classes(o) => o
                .get(range.start.min(o.len())..range.end.min(o.len()))
                .unwrap_or_default()
                .iter()
                .map(|&c| {
                    let (objects, shallow, retained) = class_values(&v, c);
                    row(
                        class_name(&v, c).to_owned().into(),
                        objects,
                        shallow,
                        retained,
                    )
                })
                .collect(),
            Rows::Groups(g) => g
                .get(range.start.min(g.len())..range.end.min(g.len()))
                .unwrap_or_default()
                .iter()
                .map(|r| row(r.label.clone(), r.objects, r.shallow, r.retained))
                .collect(),
        }
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        match &self.rows {
            Rows::Classes(_) => self.class_at(row),
            // A package has no id: its position stands for it.
            Rows::Groups(g) => {
                let i = usize::try_from(row).ok()?;
                g.get(i)?
                    .key
                    .or(u32::try_from(i).ok().map(|i| u32::MAX - i))
            }
        }
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        match &self.rows {
            Rows::Classes(o) => o.iter().position(|&c| c == key).map(|p| p as u64),
            Rows::Groups(g) => g
                .iter()
                .enumerate()
                .position(|(i, r)| {
                    r.key.or(u32::try_from(i).ok().map(|i| u32::MAX - i)) == Some(key)
                })
                .map(|p| p as u64),
        }
    }

    /// Every column sorts (the owner queries again), the retained one once there are
    /// retained sizes.
    fn sortable(&self, col: usize) -> bool {
        col < 5 && (col != 3 || self.retained)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    fn owner_sorts(&self) -> bool {
        true
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        let (objects, shallow, retained) = self.values(row)?;
        Some(match col {
            0 => SortKey::Text(self.name(row)?),
            1 => SortKey::Num(i128::from(objects)),
            // As the engine sorts: no retained size counts as none.
            3 => SortKey::Num(i128::from(retained.unwrap_or(0))),
            _ => SortKey::Num(i128::from(shallow)),
        })
    }

    /// A class row stands for its class object (class index = id of the class object); a
    /// loader row for the loader; a package row for nothing.
    fn target(&self, row: u64) -> Option<Target> {
        let key = self.class_at(row)?;
        match self.grouping {
            HistogramGrouping::ClassLoader => self.heap.with(|q| target_in(q, key)).ok(),
            HistogramGrouping::Package => None,
            _ => Some(Target {
                object: key,
                class: Some(key),
            }),
        }
    }
}

impl FromSpec for Histogram {
    const KIND: RowsKind = RowsKind::Histogram;
    type Spec = HistQuery;
    type Info = HistInfo;

    fn build(heap: &Arc<Heap>, spec: &HistQuery) -> Self {
        Histogram::build(Arc::clone(heap), spec)
    }

    fn info(&self) -> HistInfo {
        HistInfo {
            error: self.error.clone(),
            has_retained: self.has_retained(),
        }
    }
}

/// Child lists up to this long are kept whole; longer ones are read by number
/// ([`DomChildren`]) through a window of [`WINDOW`] children.
const SMALL: u64 = 4096;
/// Children a window of a long child list holds.
pub(crate) const WINDOW: u64 = 256;

/// A window of consecutive entries of a long list, refilled around the entry asked for.
#[derive(Debug, Default)]
pub(crate) struct Window {
    pub start: u64,
    pub ids: Vec<u32>,
}

impl Window {
    /// Entry `i`, refilling the window with `fill(start, count)` when `i` is outside it.
    pub(crate) fn get(
        w: &Mutex<Self>,
        i: u64,
        len: u64,
        fill: impl FnOnce(u64, u64) -> Vec<u32>,
    ) -> Option<u32> {
        let mut w = w.lock().ok()?;
        let inside = i >= w.start && i < w.start + w.ids.len() as u64;
        if !inside {
            let start = i.saturating_sub(WINDOW / 4);
            let count = WINDOW.min(len.saturating_sub(start));
            w.ids = fill(start, count);
            w.start = start;
        }
        w.ids.get(usize::try_from(i - w.start).ok()?).copied()
    }

    pub(crate) fn len(w: &Mutex<Self>) -> u64 {
        w.lock().map_or(0, |w| w.ids.len() as u64)
    }
}

/// A dominator-tree node's children: kept whole when there are few or when sorted by
/// another key than the retained size (4 bytes a child), else read by number.
pub(crate) enum DomKids {
    Small(Vec<u32>),
    /// The stored order (largest retained first), read by number; `reversed` reads it from
    /// the end (smallest first).
    Large {
        heap: Arc<Heap>,
        children: DomChildren,
        window: Mutex<Window>,
        reversed: bool,
    },
}

impl ChildList<DomNode> for DomKids {
    fn count(&self) -> u64 {
        match self {
            Self::Small(v) => v.len() as u64,
            Self::Large { children, .. } => children.len(),
        }
    }

    fn at(&self, i: u32) -> Option<DomNode> {
        match self {
            Self::Small(v) => v.get(i as usize).copied(),
            Self::Large {
                heap,
                children,
                window,
                reversed,
            } => {
                let len = children.len();
                let i = u64::from(i);
                if i >= len {
                    return None;
                }
                // Reversed, entry `i` is stored entry `len - 1 - i`: the window holds stored
                // entries.
                let k = if *reversed { len - 1 - i } else { i };
                Window::get(window, k, len, |start, count| {
                    heap.with(|q| match &q.heap {
                        Some(h) => (start..start + count)
                            .filter_map(|k| children.get(h, k))
                            .collect(),
                        None => Vec::new(),
                    })
                    .unwrap_or_default()
                })
            }
        }
    }

    fn stored(&self) -> u64 {
        match self {
            Self::Small(v) => v.len() as u64,
            Self::Large { window, .. } => Window::len(window),
        }
    }
}

/// The dominator tree's columns.
const DOM_NAME: usize = 0;
/// The member of the parent that holds the object; does not sort.
const DOM_THROUGH: usize = 1;
const DOM_SHALLOW: usize = 2;
const DOM_RETAINED: usize = 3;
const DOM_SHARE: usize = 4;

/// The dominator tree (needs the full stage).
pub(crate) struct Dominators {
    pub heap: Arc<Heap>,
    /// Bytes the share column divides by (reachable bytes).
    pub base: u64,
    /// The order of each level's children: `(column, descending)`. Largest retained first is
    /// the stored order.
    sort: (usize, bool),
}

impl Dominators {
    /// The tree's columns (what a remote view shows before the tree opens).
    pub(crate) fn column_specs() -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::name("Class name", 360.),
            ColumnSpec::mono("Through", 150.),
            ColumnSpec::number("Shallow bytes", 140.),
            ColumnSpec::number("Retained bytes", 170.),
            ColumnSpec::share("% of reachable", 150.),
        ]
    }

    pub(crate) fn new(heap: Arc<Heap>) -> Self {
        let base = heap.reachable_bytes();
        Self {
            heap,
            base,
            sort: (DOM_RETAINED, true),
        }
    }

    /// Objects `node` retains, itself included (the index view alone: called per row drawn).
    fn subtree(&self, node: DomNode) -> u64 {
        let Ok(v) = self.heap.session.index() else {
            return 0;
        };
        v.full.as_ref().map_or(0, |f| {
            if node == DOM_ROOT {
                u64::from(f.reachable)
            } else {
                f.subtree.get(node as usize).map_or(0, |&s| u64::from(s))
            }
        })
    }

    /// Whether the children are in the stored order or the stored order read backwards.
    fn by_retained(&self) -> bool {
        matches!(self.sort.0, DOM_RETAINED | DOM_SHARE)
    }

    /// Sorts a level's children by the name (class rank, address) or the shallow size, ties
    /// by id; on several threads when long.
    fn sort_ids(&self, ids: &mut [u32]) {
        let (col, desc) = self.sort;
        if col == DOM_NAME {
            crate::objects::sort_objects(&self.heap, ids, 0, desc);
            return;
        }
        let Ok(v) = self.heap.session.index() else {
            return;
        };
        sort_by_key_par(ids, desc, |&id| (v.shallow_of(id).unwrap_or(0), id));
    }
}

/// Sorts `items` by `key` (largest first when `desc`), on several threads when long. The key
/// must be unique (end it with the id) for the order not to depend on the threads.
pub(crate) fn sort_by_key_par<T: Send, K: Ord + Send>(
    items: &mut [T],
    desc: bool,
    key: impl Fn(&T) -> K + Sync,
) {
    use std::cmp::Reverse;
    // One thread in the browser.
    #[cfg(not(target_family = "wasm"))]
    if items.len() >= 1 << 15 {
        use rayon::slice::ParallelSliceMut as _;
        if desc {
            items.par_sort_unstable_by_key(|x| Reverse(key(x)));
        } else {
            items.par_sort_unstable_by_key(|x| key(x));
        }
        return;
    }
    if desc {
        items.sort_unstable_by_key(|x| Reverse(key(x)));
    } else {
        items.sort_unstable_by_key(|x| key(x));
    }
}

/// How much a child list sorted by a key costs against one listed in the stored order (the
/// lists longer than a few thousand are sorted off the UI thread).
pub(crate) const SORT_COST: u64 = 16;

impl TreeSource for Dominators {
    type Node = DomNode;
    type Kids = DomKids;

    fn columns(&self) -> Vec<ColumnSpec> {
        Self::column_specs()
    }

    fn root(&self) -> DomNode {
        DOM_ROOT
    }

    fn expandable(&self, node: DomNode) -> bool {
        self.subtree(node) > 1
    }

    /// A row's label reads its object from the dump (page faults on a cold dump).
    fn slow_cells(&self) -> bool {
        true
    }

    /// One step per object below the node (the walk skips subtrees, so this is an upper
    /// bound), [`SORT_COST`] when the children are sorted by a key.
    fn cost(&self, node: DomNode) -> u64 {
        let n = self.subtree(node).saturating_sub(1);
        if self.by_retained() {
            n
        } else {
            n.saturating_mul(SORT_COST)
        }
    }

    fn children(&self, node: DomNode) -> DomKids {
        let node = (node != DOM_ROOT).then_some(node);
        let by_retained = self.by_retained();
        let reversed = by_retained && !self.sort.1;
        let kids = self.heap.with(|q| {
            let Some(h) = q.heap.as_ref() else {
                return DomKids::Small(Vec::new());
            };
            let all = || -> Vec<u32> {
                match node {
                    Some(n) => h.children(n).collect(),
                    None => h.top_level().collect(),
                }
            };
            if !by_retained {
                let mut v = all();
                self.sort_ids(&mut v);
                return DomKids::Small(v);
            }
            let children = DomChildren::new(h, node);
            if children.len() <= SMALL {
                let mut v = all();
                if reversed {
                    v.reverse();
                }
                DomKids::Small(v)
            } else {
                DomKids::Large {
                    heap: self.heap.clone(),
                    children,
                    window: Mutex::default(),
                    reversed,
                }
            }
        });
        kids.unwrap_or(DomKids::Small(Vec::new()))
    }

    fn cells(&self, node: DomNode, parent: DomNode) -> Row {
        self.cells_batch(&[(node, parent)])
            .pop()
            .unwrap_or_else(|| Row::from([SharedString::default()]))
    }

    /// The "Through" cells walk each parent's references once per call, for all of its rows.
    fn cells_batch(&self, rows: &[(DomNode, DomNode)]) -> Vec<Row> {
        self.heap
            .with(|q| {
                let through = dom_through(q, rows);
                rows.iter()
                    .zip(through)
                    .map(|(&(node, _), via)| dom_row(q, node, via, self.base))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn target(&self, node: DomNode) -> Option<Target> {
        if node == DOM_ROOT {
            return None;
        }
        self.heap.with(|q| target_in(q, node)).ok()
    }

    fn sortable(&self, col: usize) -> bool {
        col != DOM_THROUGH && col <= DOM_SHARE
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    /// The share sorts as the retained size it is a share of. [`crate::objects::object_key`]
    /// numbers its columns name, shallow, retained.
    fn sort_key(&self, node: DomNode, col: usize) -> Option<SortKey> {
        let col = match col {
            DOM_NAME => 0,
            DOM_SHALLOW => 1,
            DOM_RETAINED | DOM_SHARE => 2,
            _ => return None,
        };
        crate::objects::object_key(&self.heap, node, col)
    }

    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        Some(Self {
            heap: self.heap.clone(),
            base: self.base,
            sort: (col, descending),
        })
    }
}

/// What a client opens the dominator tree with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DomSpec {
    /// The order of each level: `(column, descending)`; `None` for the stored order
    /// (largest retained first). A column that does not sort keeps the stored order.
    pub sort: Option<(u32, bool)>,
}

impl FromTreeSpec for Dominators {
    const KIND: TreeKind = TreeKind::Dominators;
    type Spec = DomSpec;
    type Info = ();

    fn build(heap: &Arc<Heap>, spec: &DomSpec) -> Self {
        let tree = Self::new(Arc::clone(heap));
        spec.sort
            .and_then(|(col, desc)| {
                let col = usize::try_from(col).ok().filter(|&c| tree.sortable(c))?;
                tree.sorted_by(col, desc)
            })
            .unwrap_or(tree)
    }

    fn info(&self) {}

    fn chain_to(&self, object: u32) -> Option<Vec<DomNode>> {
        crate::objects::dominators_of(&self.heap, object)
    }
}

/// For each row, the member of its parent that refers to it, as the path tree's "Through"
/// shows it: `None` for the first level (no parent object) and where the parent dominates the
/// row through other objects. The rows are grouped by parent, so each parent's references are
/// walked once.
fn dom_through<'v>(q: &Query<'v, '_>, rows: &[(DomNode, DomNode)]) -> Vec<Option<Via<'v>>> {
    let mut through = vec![None; rows.len()];
    let mut order: Vec<usize> = (0..rows.len())
        .filter(|&i| rows.get(i).is_some_and(|r| r.1 != DOM_ROOT))
        .collect();
    order.sort_by_key(|&i| rows.get(i).map(|r| r.1));
    let mut children = Vec::new();
    for group in order.chunk_by(|&i, &j| rows.get(i).map(|r| r.1) == rows.get(j).map(|r| r.1)) {
        let Some(&(_, parent)) = group.first().and_then(|&i| rows.get(i)) else {
            continue;
        };
        children.clear();
        children.extend(group.iter().filter_map(|&i| rows.get(i).map(|r| r.0)));
        // A parent that cannot be read leaves its rows without the member, not without rows.
        let Ok(vias) = first_vias_to(&q.objects, parent, &children) else {
            continue;
        };
        for (&i, via) in group.iter().zip(vias) {
            if let Some(slot) = through.get_mut(i) {
                *slot = via;
            }
        }
    }
    through
}

fn dom_row(q: &Query<'_, '_>, node: DomNode, through: Option<Via<'_>>, base: u64) -> Row {
    let [a, b, c] = size_cells(q, node, base);
    let (label, kind) = crate::objects::labelled(q, node, 0);
    let through = through.map_or_else(SharedString::default, |v| v.to_string().into());
    let cells: [SharedString; 5] = [label.into(), through, a, b, c];
    Row::from(cells).with_kind(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_ignores_ascii_case() {
        assert!(contains_ignore_ascii_case("java.util.HashMap", "hashmap"));
        assert!(contains_ignore_ascii_case("java.util.HashMap", ""));
        assert!(!contains_ignore_ascii_case("java.util.HashMap", "tree"));
        assert!(!contains_ignore_ascii_case("ab", "abc"));
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)] // test values below 2^32
    fn window_refills_around_the_entry_asked_for() {
        let w = Mutex::new(Window::default());
        let fill = |s: u64, n: u64| (s..s + n).map(|x| x as u32).collect();
        assert_eq!(Window::get(&w, 1000, 5000, fill), Some(1000));
        assert_eq!(Window::len(&w), WINDOW);
        // Inside the window: no refill needed (a refill would return other values).
        assert_eq!(Window::get(&w, 1001, 5000, |_, _| vec![7; 256]), Some(1001));
        assert_eq!(Window::get(&w, 4999, 5000, fill), Some(4999));
        assert_eq!(Window::get(&w, 5000, 5000, fill), None);
    }
}

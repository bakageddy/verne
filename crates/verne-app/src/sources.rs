//! The app's two main data sources: the class histogram (a [`RowSource`]) and the dominator
//! tree (a [`TreeSource`]). Both hold the [`Heap`] behind an `Arc`, read the index through the
//! engine's views and format only the rows asked for.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use gpui_kit::SharedString;
use verne_engine::{DomChildren, HistogramOptions, HistogramScope, HistogramSort, Query};
use verne_index::HeapView as IndexView;

use crate::adapter::{DOM_ROOT, DomNode, Heap};
use crate::format::{group_digits, percent};
use crate::lazy_tree::ChildList;
use crate::objects::{size_cells, target_in};
use crate::ui::paged::RowSource;
use crate::ui::tree_table::TreeSource;
use crate::ui::style::Kind;
use crate::ui::vtable::{ColumnSpec, Row, Target};

/// Histogram columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistCol {
    Name,
    Objects,
    Shallow,
    Retained,
    Share,
}

impl HistCol {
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

/// A sort and a filter of the histogram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistQuery {
    pub sort: HistCol,
    pub descending: bool,
    /// Case-insensitive substring of the class name; empty keeps every class.
    pub filter: String,
}

impl Default for HistQuery {
    fn default() -> Self {
        Self {
            sort: HistCol::Shallow,
            descending: true,
            filter: String::new(),
        }
    }
}

/// One query's result: the classes in display order. Holds one `u32` per class shown (the
/// only allocation of the view; a class count, not an object count).
pub(crate) struct Histogram {
    heap: Arc<Heap>,
    order: Vec<u32>,
    /// Bytes the share column divides by: reachable bytes with the full stage, all otherwise.
    total: u64,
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
    /// The rows through [`verne_engine::histogram`] (by class, over the heap: every object with
    /// the graph stage, the reachable ones with the full stage), then the name filter and the
    /// orders the engine does not give (by name, smallest first). One u32 per class listed.
    pub(crate) fn build(heap: Arc<Heap>, q: &HistQuery) -> Self {
        let sort = match q.sort {
            HistCol::Objects => HistogramSort::Count,
            HistCol::Retained => HistogramSort::Retained,
            HistCol::Name | HistCol::Shallow | HistCol::Share => HistogramSort::Shallow,
        };
        let opts = HistogramOptions {
            sort,
            retained: true,
            min_objects: 1,
            ..HistogramOptions::default()
        };
        let (order, total) = heap.session.index().map_or_else(
            |_| (Vec::new(), 0),
            |v| {
                let Ok(h) = verne_engine::histogram(&v, HistogramScope::Heap, &opts) else {
                    return (Vec::new(), 0);
                };
                let mut order: Vec<u32> = h
                    .rows
                    .iter()
                    .filter(|r| contains_ignore_ascii_case(r.label, &q.filter))
                    .filter_map(|r| r.key_id)
                    .collect();
                if q.sort == HistCol::Name {
                    order.sort_by(|&a, &b| class_name(&v, a).cmp(class_name(&v, b)));
                    if q.descending {
                        order.reverse();
                    }
                } else if !q.descending {
                    order.reverse();
                }
                (order, h.shallow_bytes)
            },
        );
        Self { heap, order, total }
    }

    pub(crate) fn class_at(&self, row: u64) -> Option<u32> {
        self.order.get(usize::try_from(row).ok()?).copied()
    }

    /// `(objects, shallow, retained)` of a row, for the self-check.
    pub(crate) fn values(&self, row: u64) -> Option<(u64, u64, Option<u64>)> {
        let c = self.class_at(row)?;
        let v = self.heap.session.index().ok()?;
        Some(class_values(&v, c))
    }

    /// The class name of a row, for the self-check.
    pub(crate) fn name(&self, row: u64) -> Option<String> {
        let c = self.class_at(row)?;
        let v = self.heap.session.index().ok()?;
        Some(class_name(&v, c).to_owned())
    }

    pub(crate) fn has_retained(&self) -> bool {
        self.heap.has_full()
    }
}

impl RowSource for Histogram {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::name("Class name", 320.),
            ColumnSpec::number("Objects", 120.),
            ColumnSpec::number("Shallow bytes", 150.),
            ColumnSpec::number("Retained bytes (min)", 190.),
            ColumnSpec::share("% of heap", 150.),
        ]
    }

    fn row_count(&self) -> u64 {
        self.order.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        let Ok(v) = self.heap.session.index() else {
            return Vec::new();
        };
        rows.filter_map(|r| self.class_at(r))
            .map(|c| {
                let (objects, shallow, retained) = class_values(&v, c);
                let retained = retained.map_or_else(|| "\u{2026}".to_owned(), group_digits);
                let cells: [SharedString; 5] = [
                    SharedString::from(class_name(&v, c).to_owned()),
                    group_digits(objects).into(),
                    group_digits(shallow).into(),
                    retained.into(),
                    percent(shallow, self.total).into(),
                ];
                Row::from(cells).with_kind(Some(Kind::Class))
            })
            .collect()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        self.class_at(row)
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        self.order.iter().position(|&c| c == key).map(|p| p as u64)
    }

    /// A class row stands for its class object (class index = id of the class object).
    fn target(&self, row: u64) -> Option<Target> {
        let c = self.class_at(row)?;
        Some(Target {
            object: c,
            class: Some(c),
        })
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

/// A dominator-tree node's children: kept whole when there are few, else read by number.
pub(crate) enum DomKids {
    Small(Vec<u32>),
    Large {
        heap: Arc<Heap>,
        children: DomChildren,
        window: Mutex<Window>,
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
            } => Window::get(window, u64::from(i), children.len(), |start, count| {
                heap.with(|q| match &q.heap {
                    Some(h) => (start..start + count)
                        .filter_map(|k| children.get(h, k))
                        .collect(),
                    None => Vec::new(),
                })
                .unwrap_or_default()
            }),
        }
    }

    fn stored(&self) -> u64 {
        match self {
            Self::Small(v) => v.len() as u64,
            Self::Large { window, .. } => Window::len(window),
        }
    }
}

/// The dominator tree (needs the full stage).
pub(crate) struct Dominators {
    pub heap: Arc<Heap>,
    /// Bytes the share column divides by (reachable bytes).
    pub base: u64,
}

impl Dominators {
    pub(crate) fn new(heap: Arc<Heap>) -> Self {
        let base = heap.reachable_bytes();
        Self { heap, base }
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
}

impl TreeSource for Dominators {
    type Node = DomNode;
    type Kids = DomKids;

    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::name("Class name", 360.),
            ColumnSpec::number("Shallow bytes", 140.),
            ColumnSpec::number("Retained bytes", 170.),
            ColumnSpec::share("% of reachable", 150.),
        ]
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

    /// One step per object below the node (the walk skips subtrees, so this is an upper bound).
    fn cost(&self, node: DomNode) -> u64 {
        self.subtree(node).saturating_sub(1)
    }

    fn children(&self, node: DomNode) -> DomKids {
        let node = (node != DOM_ROOT).then_some(node);
        let kids = self.heap.with(|q| {
            let Some(h) = q.heap.as_ref() else {
                return DomKids::Small(Vec::new());
            };
            let children = DomChildren::new(h, node);
            if children.len() <= SMALL {
                let v = match node {
                    Some(n) => h.children(n).collect(),
                    None => h.top_level().collect(),
                };
                DomKids::Small(v)
            } else {
                DomKids::Large {
                    heap: self.heap.clone(),
                    children,
                    window: Mutex::default(),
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

    fn cells_batch(&self, rows: &[(DomNode, DomNode)]) -> Vec<Row> {
        self.heap
            .with(|q| {
                rows.iter()
                    .map(|&(node, _)| dom_row(q, node, self.base))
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
}

fn dom_row(q: &Query<'_, '_>, node: DomNode, base: u64) -> Row {
    let [a, b, c] = size_cells(q, node, base);
    let (label, kind) = crate::objects::labelled(q, node, 0);
    let cells: [SharedString; 4] = [label.into(), a, b, c];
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

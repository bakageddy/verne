//! The app's two data sources: the class histogram (a [`RowSource`]) and the dominator tree (a
//! [`TreeSource`]). Both hold the [`Heap`] behind an `Arc` and format only the rows asked for.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::SharedString;

use crate::adapter::{DOM_ROOT, DomNode, Heap};
use crate::format::{group_digits, percent};
use crate::ui::paged::RowSource;
use crate::ui::tree_table::TreeSource;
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
    /// Minimum retained bytes per class, once computed.
    retained: Option<Arc<[u64]>>,
    order: Vec<u32>,
    total: u64,
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

impl Histogram {
    /// Runs `q` (on the background executor: it sorts up to a class count of entries).
    pub(crate) fn build(heap: Arc<Heap>, retained: Option<Arc<[u64]>>, q: &HistQuery) -> Self {
        let mut order: Vec<u32> = (0..heap.class_count())
            .filter(|&c| heap.instances(c) > 0)
            .filter(|&c| contains_ignore_ascii_case(heap.class_name(c), &q.filter))
            .collect();
        let ret = |c: u32| retained.as_ref().and_then(|r| r.get(c as usize).copied());
        match q.sort {
            HistCol::Name => order.sort_by(|&a, &b| heap.class_name(a).cmp(heap.class_name(b))),
            HistCol::Objects => order.sort_by_key(|&c| heap.instances(c)),
            HistCol::Shallow | HistCol::Share => order.sort_by_key(|&c| heap.shallow_bytes(c)),
            HistCol::Retained => order.sort_by_key(|&c| ret(c)),
        }
        if q.descending {
            order.reverse();
        }
        let total = heap.total_bytes();
        Self {
            heap,
            retained,
            order,
            total,
        }
    }

    pub(crate) fn class_at(&self, row: u64) -> Option<u32> {
        self.order.get(usize::try_from(row).ok()?).copied()
    }

    /// `(objects, shallow, retained)` of a row, for the self-check.
    pub(crate) fn values(&self, row: u64) -> Option<(u64, u64, Option<u64>)> {
        let c = self.class_at(row)?;
        let r = self
            .retained
            .as_ref()
            .and_then(|r| r.get(c as usize).copied());
        Some((self.heap.instances(c), self.heap.shallow_bytes(c), r))
    }

    pub(crate) fn name(&self, row: u64) -> Option<&str> {
        self.class_at(row).map(|c| self.heap.class_name(c))
    }

    pub(crate) fn has_retained(&self) -> bool {
        self.retained.is_some()
    }
}

impl RowSource for Histogram {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::text("Class name", 520.),
            ColumnSpec::number("Objects", 120.),
            ColumnSpec::number("Shallow bytes", 150.),
            ColumnSpec::number("Retained bytes (min)", 190.),
            ColumnSpec::number("% of heap", 100.),
        ]
    }

    fn row_count(&self) -> u64 {
        self.order.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        rows.filter_map(|r| self.class_at(r))
            .map(|c| {
                let shallow = self.heap.shallow_bytes(c);
                let retained = match &self.retained {
                    Some(r) => group_digits(r.get(c as usize).copied().unwrap_or(0)),
                    None => "\u{2026}".into(),
                };
                let cells: [SharedString; 5] = [
                    SharedString::from(self.heap.class_name(c).to_owned()),
                    group_digits(self.heap.instances(c)).into(),
                    group_digits(shallow).into(),
                    retained.into(),
                    percent(shallow, self.total).into(),
                ];
                Row::from(cells)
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

/// The dominator tree.
pub(crate) struct Dominators {
    pub heap: Arc<Heap>,
}

impl TreeSource for Dominators {
    type Node = DomNode;
    type Kids = Vec<DomNode>;

    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::text("Class name", 620.),
            ColumnSpec::number("Shallow bytes", 140.),
            ColumnSpec::number("Retained bytes", 170.),
            ColumnSpec::number("% of reachable", 130.),
        ]
    }

    fn root(&self) -> DomNode {
        DOM_ROOT
    }

    fn expandable(&self, node: DomNode) -> bool {
        self.heap.dom_expandable(node)
    }

    fn cost(&self, node: DomNode) -> u64 {
        self.heap.dom_children_cost(node)
    }

    fn children(&self, node: DomNode) -> Vec<DomNode> {
        self.heap.dom_children(node)
    }

    fn cells(&self, node: DomNode, _parent: DomNode) -> Row {
        let h = &self.heap;
        let (prefix, class) = h.object_label(node);
        let retained = h.retained(node);
        let cells: [SharedString; 4] = [
            format!("{prefix}{class} @ {:#x}", h.address(node)).into(),
            group_digits(h.shallow(node)).into(),
            group_digits(retained).into(),
            percent(retained, h.reachable_bytes()).into(),
        ];
        Row::from(cells)
    }

    fn target(&self, node: DomNode) -> Option<Target> {
        (node != DOM_ROOT).then(|| crate::objects::target_of(&self.heap, node))
    }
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
}

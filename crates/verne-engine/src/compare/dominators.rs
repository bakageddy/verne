//! The top of the dominator tree grouped by class in two dumps, matched by the path of class
//! names from the top: a node is the objects of one class among the children of its parent
//! node's objects (at the first level, among the top-level objects), as in
//! [`crate::dominators`] with [`crate::Grouping::Class`]. Classes are matched by name (as
//! Eclipse MAT's comparison masks a row to its class name), so same-named classes of several
//! loaders are one node, and hidden classes are matched without their address.
//!
//! Cost: one pass over the top-level objects of each dump, then for each expanded node one
//! pass over its parent's objects and its own objects' children. Memory: the children of the
//! expanded nodes' objects (ids), as the grouped dominator tree keeps them.

use std::collections::HashMap;

use serde::Serialize;
use verne_graph::NONE;

use super::{delta, signed};
use crate::analyze::percent;
use crate::view::HeapView;

/// What to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DomDiffOptions {
    /// Levels listed (1: the top level only).
    pub depth: u32,
    /// Nodes listed (and expanded) per parent, largest growth first.
    pub limit: usize,
}

impl Default for DomDiffOptions {
    fn default() -> Self {
        Self {
            depth: 1,
            limit: 25,
        }
    }
}

/// A node in one dump.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DomSide {
    pub objects: u64,
    pub shallow_bytes: u64,
    /// The objects' retained sizes added up (siblings: their retained sets are disjoint).
    pub retained_bytes: u64,
    /// Of that dump's reachable heap.
    pub retained_percent: f64,
    /// The object of the node that retains most.
    pub largest: u32,
}

/// One node of the compared tree.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomDiffNode<'v> {
    /// Index of the parent node in [`DomDiff::nodes`] (`None` at the first level).
    pub parent: Option<u64>,
    /// 1 for the first level.
    pub depth: u32,
    /// The class name.
    pub label: &'v str,
    pub baseline: Option<DomSide>,
    pub current: Option<DomSide>,
    /// Current minus baseline (a missing side counts 0).
    pub retained_delta: i64,
    pub objects_delta: i64,
}

/// The compared top of the tree.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomDiff<'v> {
    pub baseline_top_level: u64,
    pub current_top_level: u64,
    pub baseline_reachable_bytes: u64,
    pub current_reachable_bytes: u64,
    /// In preorder; siblings largest growth first.
    pub nodes: Vec<DomDiffNode<'v>>,
    /// Whether some parent listed has more child nodes than `limit`.
    pub more: bool,
}

fn class_label<'v>(view: &HeapView<'v>, id: u32) -> &'v str {
    let c = view.class_of(id).unwrap_or(NONE);
    super::match_name(view.classes.name(c).unwrap_or("?"))
}

/// One dump's objects aggregated by class name.
fn aggregate<'v>(
    view: &HeapView<'v>,
    members: impl Iterator<Item = u32>,
) -> HashMap<&'v str, DomSide> {
    let mut sides: HashMap<&'v str, DomSide> = HashMap::new();
    for m in members {
        let r = view.retained_of(m);
        let e = sides.entry(class_label(view, m)).or_insert(DomSide {
            objects: 0,
            shallow_bytes: 0,
            retained_bytes: 0,
            retained_percent: 0.0,
            largest: m,
        });
        if e.objects > 0 && r > view.retained_of(e.largest) {
            e.largest = m;
        }
        e.objects += 1;
        e.shallow_bytes += view.shallow_of(m);
        e.retained_bytes += r;
    }
    for s in sides.values_mut() {
        s.retained_percent = percent(s.retained_bytes, view.reachable_bytes);
    }
    sides
}

/// The children of the members whose class is one of `chosen`, per chosen label.
fn children_of_chosen<'v>(
    view: &HeapView<'v>,
    members: impl Iterator<Item = u32>,
    chosen: &HashMap<&'v str, usize>,
) -> Vec<Vec<u32>> {
    let mut out: Vec<Vec<u32>> = vec![Vec::new(); chosen.len()];
    for m in members {
        if let Some(&i) = chosen.get(class_label(view, m))
            && let Some(list) = out.get_mut(i)
        {
            list.extend(view.children(m));
        }
    }
    out
}

/// The members of one node in one dump: the top level, or a list of ids.
#[derive(Clone, Copy)]
pub(super) enum Members<'m> {
    Top,
    List(&'m [u32]),
}

fn iter_of<'a>(view: &'a HeapView<'_>, m: Members<'a>) -> impl Iterator<Item = u32> + 'a {
    let (top, list) = match m {
        Members::Top => (Some(view.top_level()), None),
        Members::List(l) => (None, Some(l.iter().copied())),
    };
    top.into_iter().flatten().chain(list.into_iter().flatten())
}

/// The compared groups of one level, largest growth first.
pub(super) fn compare_level<'v>(
    baseline: &HeapView<'v>,
    current: &HeapView<'v>,
    b_members: Members<'_>,
    c_members: Members<'_>,
    parent: Option<u64>,
    depth: u32,
) -> Vec<DomDiffNode<'v>> {
    let b = aggregate(baseline, iter_of(baseline, b_members));
    let mut c = aggregate(current, iter_of(current, c_members));
    let mut rows: Vec<DomDiffNode<'v>> = Vec::with_capacity(b.len() + c.len());
    for (label, bs) in b {
        let cs = c.remove(label);
        rows.push(node(parent, depth, label, Some(bs), cs));
    }
    for (label, cs) in c {
        rows.push(node(parent, depth, label, None, Some(cs)));
    }
    rows.sort_by(|x, y| {
        y.retained_delta
            .cmp(&x.retained_delta)
            .then(x.label.cmp(y.label))
    });
    rows
}

/// The children, in each dump, of the objects of each of `rows` (by label).
pub(super) fn expand<'v>(
    baseline: &HeapView<'v>,
    current: &HeapView<'v>,
    b_members: Members<'_>,
    c_members: Members<'_>,
    rows: &[DomDiffNode<'v>],
) -> (Vec<Vec<u32>>, Vec<Vec<u32>>) {
    let chosen: HashMap<&'v str, usize> =
        rows.iter().enumerate().map(|(i, r)| (r.label, i)).collect();
    (
        children_of_chosen(baseline, iter_of(baseline, b_members), &chosen),
        children_of_chosen(current, iter_of(current, c_members), &chosen),
    )
}

/// Deepest level [`dominator_diff`] lists (the recursion is one frame per level).
pub(crate) const MAX_DEPTH: u32 = 64;

/// The top of both dominator trees, grouped by class and matched by class-name path.
pub fn dominator_diff<'v>(
    baseline: &HeapView<'v>,
    current: &HeapView<'v>,
    opts: &DomDiffOptions,
) -> DomDiff<'v> {
    let mut out = DomDiff {
        baseline_top_level: baseline.top_level().count() as u64,
        current_top_level: current.top_level().count() as u64,
        baseline_reachable_bytes: baseline.reachable_bytes,
        current_reachable_bytes: current.reachable_bytes,
        nodes: Vec::new(),
        more: false,
    };
    let sides = Sides { baseline, current };
    let max_depth = opts.depth.clamp(1, MAX_DEPTH);
    sides.walk(
        Members::Top,
        Members::Top,
        None,
        1,
        max_depth,
        opts.limit,
        &mut out.nodes,
        &mut out.more,
    );
    out
}

/// The two dumps.
#[derive(Clone, Copy)]
struct Sides<'s, 'v> {
    baseline: &'s HeapView<'v>,
    current: &'s HeapView<'v>,
}

impl<'v> Sides<'_, 'v> {
    /// Lists one level under `parent` and, below `max_depth`, each listed node's children.
    #[allow(clippy::too_many_arguments)] // one recursion step
    fn walk(
        self,
        bm: Members<'_>,
        cm: Members<'_>,
        parent: Option<u64>,
        depth: u32,
        max_depth: u32,
        limit: usize,
        nodes: &mut Vec<DomDiffNode<'v>>,
        more: &mut bool,
    ) {
        let mut rows = compare_level(self.baseline, self.current, bm, cm, parent, depth);
        *more |= rows.len() > limit;
        rows.truncate(limit);
        if depth >= max_depth {
            nodes.extend(rows);
            return;
        }
        let (bk, ck) = expand(self.baseline, self.current, bm, cm, &rows);
        for ((row, b), c) in rows.into_iter().zip(bk).zip(ck) {
            let at = nodes.len() as u64;
            nodes.push(row);
            if !(b.is_empty() && c.is_empty()) {
                self.walk(
                    Members::List(&b),
                    Members::List(&c),
                    Some(at),
                    depth + 1,
                    max_depth,
                    limit,
                    nodes,
                    more,
                );
            }
        }
    }
}

fn node(
    parent: Option<u64>,
    depth: u32,
    label: &str,
    baseline: Option<DomSide>,
    current: Option<DomSide>,
) -> DomDiffNode<'_> {
    let r = |s: Option<DomSide>| s.map_or(0, |s| s.retained_bytes);
    let o = |s: Option<DomSide>| s.map_or(0, |s| s.objects);
    DomDiffNode {
        parent,
        depth,
        label,
        retained_delta: delta(r(current), r(baseline)),
        objects_delta: signed(o(current)).saturating_sub(signed(o(baseline))),
        baseline,
        current,
    }
}

//! The two whole-heap passes of the report.
//!
//! - [`class_totals`]: per class, the retained bytes of its instances that no other instance of
//!   the class dominates, and the class breakdowns of a few subtrees given in advance. A walk of the dominator-tree order with a stack of open ancestors;
//!   the order is split into one chunk per worker, each starting with the ancestors of its
//!   first object (found through `idom`), so the chunks are independent. The walk reads each
//!   object's class, subtree and retained size at random: they are prefetched a few positions
//!   ahead.
//! - [`group_totals`]: the same walk for a few candidate group classes, where an instance
//!   inside an instance of a larger candidate does not count (so groups do not overlap).
//! - [`breakdowns`]: the same breakdowns for subtrees found later (group suspects). An object is in the subtree of `v` exactly when its `dom_pos` is in `v`'s position range,
//!   so this is a sequential pass over object ids.
//!
//! Memory: a few arrays per class per chunk, and a stack as deep as the dominator tree.

use verne_graph::{NONE, VIRTUAL_ROOT};
use verne_store::hint::prefetch_read;

use crate::view::HeapView;

/// Per-class `(objects, shallow bytes)`, indexed by class.
pub(crate) type Breakdown = Vec<(u64, u64)>;

/// Per-class totals, counting an object only when no proper dominator of it has its class.
#[derive(Debug, Clone)]
pub(crate) struct ClassTotals {
    pub(crate) retained: Vec<u64>,
    pub(crate) instances: Vec<u64>,
    /// The same, for objects outside the excluded top-level subtrees.
    pub(crate) outside_retained: Vec<u64>,
}

impl ClassTotals {
    fn new(classes: usize) -> Self {
        Self {
            retained: vec![0; classes],
            instances: vec![0; classes],
            outside_retained: vec![0; classes],
        }
    }

    fn merge(mut self, other: &Self) -> Self {
        let add = |a: &mut [u64], b: &[u64]| a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
        add(&mut self.retained, &other.retained);
        add(&mut self.instances, &other.instances);
        add(&mut self.outside_retained, &other.outside_retained);
        self
    }
}

/// Whether `(retained, id)` `a` ranks above `b`: more retained, then the lower id.
fn larger(a: (u64, u32), b: (u64, u32)) -> bool {
    a.1 != NONE && (b.1 == NONE || a.0 > b.0 || (a.0 == b.0 && a.1 < b.1))
}

/// Positions per chunk below which splitting does not pay.
const MIN_CHUNK: usize = 1 << 20;
/// How far ahead the walk prefetches an object's offsets, subtree and retained size ...
const AHEAD: usize = 32;
/// ... and its first edge (which needs the offsets).
const AHEAD_EDGE: usize = 16;

/// The position range of `v`'s subtree (empty if unreachable).
fn subtree_range(view: &HeapView<'_>, v: u32) -> (u32, u32) {
    match view.dom_pos.get(v as usize) {
        Some(&p) if p != NONE => (p, p.saturating_add(view.subtree_of(v))),
        _ => (0, 0),
    }
}

/// [`ClassTotals`] over the whole tree, and a [`Breakdown`] of each of the `subtrees`.
/// `excluded` (ascending) are top-level objects whose subtrees count only in the whole-heap
/// columns.
pub(crate) fn class_totals(
    view: &HeapView<'_>,
    excluded: &[u32],
    subtrees: &[u32],
) -> (ClassTotals, Vec<Breakdown>) {
    let n = view.dom_order.len();
    let chunks = crate::par::workers().min(n / MIN_CHUNK).max(1);
    class_totals_in(view, excluded, subtrees, chunks)
}

/// [`class_totals`] with the order split into `chunks` pieces.
pub(crate) fn class_totals_in(
    view: &HeapView<'_>,
    excluded: &[u32],
    subtrees: &[u32],
    chunks: usize,
) -> (ClassTotals, Vec<Breakdown>) {
    let n = view.dom_order.len();
    let nc = view.classes.count() as usize;
    let ranges: Vec<(u32, u32)> = subtrees.iter().map(|&v| subtree_range(view, v)).collect();
    let chunks = chunks.clamp(1, n.max(1));
    let per = n.div_ceil(chunks);
    let parts = crate::par::map_tasks(chunks, |i| {
        let lo = (i * per).min(n);
        class_chunk(view, excluded, &ranges, lo, ((i + 1) * per).min(n))
    });
    let mut parts = parts.into_iter();
    let first = parts
        .next()
        .unwrap_or_else(|| (ClassTotals::new(nc), vec![vec![(0, 0); nc]; ranges.len()]));
    parts.fold(first, |(t, mut b), (pt, pb)| {
        for (x, y) in b.iter_mut().zip(&pb) {
            for (e, f) in x.iter_mut().zip(y) {
                e.0 += f.0;
                e.1 += f.1;
            }
        }
        (t.merge(&pt), b)
    })
}

/// [`class_totals`] over positions `lo..hi`.
fn class_chunk(
    view: &HeapView<'_>,
    excluded: &[u32],
    ranges: &[(u32, u32)],
    lo: usize,
    hi: usize,
) -> (ClassTotals, Vec<Breakdown>) {
    let nc = view.classes.count() as usize;
    let mut t = ClassTotals::new(nc);
    let mut bd: Vec<Breakdown> = vec![vec![(0, 0); nc]; ranges.len()];
    let order = view.dom_order;
    let class_of = |v: u32| view.class_of(v).map(|c| c as usize).filter(|&c| c < nc);
    // Open ancestors that have descendants: (end position, class); per class, how many.
    let mut stack: Vec<(u32, usize)> = Vec::new();
    let mut open = vec![0u32; nc];
    let mut outside = true;
    if let Some(&first) = order.get(lo) {
        // Start inside the tree: open the ancestors of the chunk's first object, outermost
        // first.
        let mut ancestors = Vec::new();
        let mut a = view.idom_of(first);
        while a != VIRTUAL_ROOT && a != NONE {
            ancestors.push(a);
            a = view.idom_of(a);
        }
        if let Some(&top) = ancestors.last() {
            outside = excluded.binary_search(&top).is_err();
        }
        for &a in ancestors.iter().rev() {
            let end = view
                .dom_pos
                .get(a as usize)
                .map_or(0, |&p| p.saturating_add(view.subtree_of(a)));
            let c = class_of(a).unwrap_or(nc);
            stack.push((end, c));
            if let Some(o) = open.get_mut(c) {
                *o += 1;
            }
        }
    }
    for p in lo..hi {
        let Some(&v) = order.get(p) else {
            break;
        };
        prefetch(view, p, !ranges.is_empty());
        let pos = u32::try_from(p).unwrap_or(u32::MAX);
        while let Some(&(end, c)) = stack.last() {
            if end > pos {
                break;
            }
            stack.pop();
            if let Some(o) = open.get_mut(c) {
                *o -= 1;
            }
        }
        if stack.is_empty() {
            // No open ancestor: `v` is top-level.
            outside = excluded.binary_search(&v).is_err();
        }
        let sub = view.subtree_of(v);
        let Some(c) = class_of(v) else {
            if sub > 1 {
                stack.push((pos.saturating_add(sub), nc));
            }
            continue;
        };
        if open[c] == 0 {
            let r = view.retained_of(v);
            t.retained[c] += r;
            t.instances[c] += 1;
            if outside {
                t.outside_retained[c] += r;
            }
        }
        for (b, &(s, e)) in bd.iter_mut().zip(ranges) {
            if pos >= s && pos < e {
                b[c].0 += 1;
                b[c].1 += view.shallow_of(v);
            }
        }
        if sub > 1 {
            stack.push((pos.saturating_add(sub), c));
            open[c] += 1;
        }
    }
    (t, bd)
}

/// Prefetches what the walk reads at random for the objects a few positions after `p`.
#[inline]
fn prefetch(view: &HeapView<'_>, p: usize, shallow: bool) {
    let order = view.dom_order;
    if let Some(&w) = order.get(p + AHEAD) {
        prefetch_read(view.outbound.offsets.low(), w as usize);
        prefetch_read(view.subtree, w as usize);
        prefetch_read(view.retained, w as usize);
        if shallow {
            prefetch_read(view.shallow, w as usize);
        }
    }
    if let Some(&w) = order.get(p + AHEAD_EDGE)
        && (w as usize) < view.outbound.num_nodes()
    {
        let start = view.outbound.offsets.start(w as usize);
        prefetch_read(
            view.outbound.targets,
            usize::try_from(start).unwrap_or(usize::MAX),
        );
    }
}

/// Totals of the candidate group classes, ranked: an instance of the candidate of rank `k`
/// counts when it is outside the excluded subtrees, not dominated by another instance of its
/// class, and not dominated by an instance of a shadowing candidate of lower rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupTotals {
    pub(crate) retained: Vec<u64>,
    pub(crate) instances: Vec<u64>,
    /// `(retained, id)` of the largest counted instance.
    pub(crate) largest: Vec<(u64, u32)>,
}

/// [`GroupTotals`] of `ranked` (class indexes, rank order); `shadows[k]` says whether the
/// candidate of rank `k` hides the instances of higher ranks it dominates.
pub(crate) fn group_totals(
    view: &HeapView<'_>,
    excluded: &[u32],
    ranked: &[u32],
    shadows: &[bool],
) -> GroupTotals {
    let n = view.dom_order.len();
    let chunks = crate::par::workers().min(n / MIN_CHUNK).max(1);
    group_totals_in(view, excluded, ranked, shadows, chunks)
}

/// [`group_totals`] with the order split into `chunks` pieces.
pub(crate) fn group_totals_in(
    view: &HeapView<'_>,
    excluded: &[u32],
    ranked: &[u32],
    shadows: &[bool],
    chunks: usize,
) -> GroupTotals {
    let n = view.dom_order.len();
    let k = ranked.len();
    let mut rank_of = vec![NONE; view.classes.count() as usize];
    for (r, &c) in (0u32..).zip(ranked) {
        if let Some(x) = rank_of.get_mut(c as usize) {
            *x = r;
        }
    }
    let chunks = chunks.clamp(1, n.max(1));
    let per = n.div_ceil(chunks);
    let parts = crate::par::map_tasks(chunks, |i| {
        let lo = (i * per).min(n);
        group_chunk(
            view,
            excluded,
            &rank_of,
            shadows,
            lo,
            ((i + 1) * per).min(n),
        )
    });
    let mut out = GroupTotals {
        retained: vec![0; k],
        instances: vec![0; k],
        largest: vec![(0, NONE); k],
    };
    for p in parts {
        for r in 0..k {
            out.retained[r] += p.retained[r];
            out.instances[r] += p.instances[r];
            if larger(p.largest[r], out.largest[r]) {
                out.largest[r] = p.largest[r];
            }
        }
    }
    out
}

fn group_chunk(
    view: &HeapView<'_>,
    excluded: &[u32],
    rank_of: &[u32],
    shadows: &[bool],
    lo: usize,
    hi: usize,
) -> GroupTotals {
    let k = shadows.len();
    let mut t = GroupTotals {
        retained: vec![0; k],
        instances: vec![0; k],
        largest: vec![(0, NONE); k],
    };
    let rank = |v: u32| {
        view.class_of(v)
            .and_then(|c| rank_of.get(c as usize).copied())
            .filter(|&r| r != NONE)
            .map(|r| r as usize)
    };
    // Open candidate ancestors with descendants: (end position, rank); per rank, how many.
    let mut stack: Vec<(u32, usize)> = Vec::new();
    let mut open = vec![0u32; k];
    // End of the current top-level subtree, and whether it is excluded.
    let mut top_end = 0u32;
    let mut outside = true;
    if let Some(&first) = view.dom_order.get(lo) {
        let mut ancestors = Vec::new();
        let mut a = view.idom_of(first);
        while a != VIRTUAL_ROOT && a != NONE {
            ancestors.push(a);
            a = view.idom_of(a);
        }
        if let Some(&top) = ancestors.last() {
            outside = excluded.binary_search(&top).is_err();
            top_end = subtree_range(view, top).1;
        }
        for &a in ancestors.iter().rev() {
            if let Some(r) = rank(a) {
                stack.push((subtree_range(view, a).1, r));
                open[r] += 1;
            }
        }
    }
    for p in lo..hi {
        let Some(&v) = view.dom_order.get(p) else {
            break;
        };
        prefetch(view, p, false);
        let pos = u32::try_from(p).unwrap_or(u32::MAX);
        while let Some(&(end, r)) = stack.last() {
            if end > pos {
                break;
            }
            stack.pop();
            open[r] -= 1;
        }
        if pos >= top_end {
            top_end = pos.saturating_add(view.subtree_of(v));
            outside = excluded.binary_search(&v).is_err();
        }
        let Some(r) = rank(v) else {
            continue;
        };
        let shadowed = (0..r).any(|j| shadows[j] && open[j] > 0);
        if outside && open[r] == 0 && !shadowed {
            let ret = view.retained_of(v);
            t.retained[r] += ret;
            t.instances[r] += 1;
            if larger((ret, v), t.largest[r]) {
                t.largest[r] = (ret, v);
            }
        }
        let sub = view.subtree_of(v);
        if sub > 1 {
            stack.push((pos.saturating_add(sub), r));
            open[r] += 1;
        }
    }
    t
}

/// Per-class `(objects, shallow bytes)` inside the dominator subtree of each of `roots`.
pub(crate) fn breakdowns(view: &HeapView<'_>, roots: &[u32]) -> Vec<Breakdown> {
    let nc = view.classes.count() as usize;
    let mut out = vec![vec![(0u64, 0u64); nc]; roots.len()];
    if roots.is_empty() {
        return out;
    }
    let ranges: Vec<(u32, u32)> = roots.iter().map(|&v| subtree_range(view, v)).collect();
    // Small subtrees: walk their slice of the order. Large ones: one pass over ids.
    let small = |&(s, e): &(u32, u32)| (e - s) as usize <= view.dom_order.len() / 16;
    let mut large: Vec<usize> = Vec::new();
    for (i, r) in ranges.iter().enumerate() {
        if r.0 == r.1 {
            continue;
        }
        if small(r) {
            let (s, e) = (r.0 as usize, r.1 as usize);
            let b = &mut out[i];
            for &v in view.dom_order.get(s..e).unwrap_or_default() {
                add(view, b, v, nc);
            }
        } else {
            large.push(i);
        }
    }
    if large.is_empty() {
        return out;
    }
    let (lo, hi) = large
        .iter()
        .filter_map(|&i| ranges.get(i))
        .fold((u32::MAX, 0), |(lo, hi), &(s, e)| (lo.min(s), hi.max(e)));
    for (v, &p) in (0u32..).zip(view.dom_pos) {
        if p < lo || p >= hi {
            continue;
        }
        for &i in &large {
            let (s, e) = ranges[i];
            if p >= s && p < e {
                add(view, &mut out[i], v, nc);
            }
        }
    }
    out
}

fn add(view: &HeapView<'_>, b: &mut [(u64, u64)], v: u32, nc: usize) {
    if let Some(c) = view.class_of(v).map(|c| c as usize).filter(|&c| c < nc)
        && let Some(e) = b.get_mut(c)
    {
        e.0 += 1;
        e.1 += view.shallow_of(v);
    }
}

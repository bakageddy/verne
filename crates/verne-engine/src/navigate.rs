//! Queries about single objects and classes, for views that list or navigate objects: the
//! instances of a class, the dominator chain above an object, an object's GC root kinds.
//!
//! Like the report, everything reads the [`HeapView`] in place; the only allocations are the
//! results (ids).

use verne_graph::{NONE, VIRTUAL_ROOT};

use crate::par;
use crate::view::HeapView;

/// Objects per task of the instance scan.
const SCAN_CHUNK: u32 = 1 << 20;

/// The objects of class `class` (reachable or not; class objects are instances of
/// `java.lang.Class`), ascending ids. One pass over every object's first outbound edge, split
/// across the workers; no per-class index is built.
pub fn instances_of(view: &HeapView<'_>, class: u32) -> Vec<u32> {
    let n = view.objects();
    let tasks = n.div_ceil(SCAN_CHUNK) as usize;
    let parts = par::map_tasks(tasks, |t| {
        let lo = u32::try_from(t)
            .unwrap_or(u32::MAX)
            .saturating_mul(SCAN_CHUNK);
        let hi = lo.saturating_add(SCAN_CHUNK).min(n);
        (lo..hi)
            .filter(|&id| view.class_of(id) == Some(class))
            .collect::<Vec<u32>>()
    });
    parts.concat()
}

/// Sorts ids largest retained size first, then by id.
pub fn sort_by_retained(view: &HeapView<'_>, ids: &mut [u32]) {
    ids.sort_unstable_by_key(|&id| (std::cmp::Reverse(view.retained_of(id)), id));
}

/// The dominators of `id` from the top of the dominator tree down to `id` itself: the first
/// is dominated only by the virtual root, each next one is dominated by the previous, the last
/// is `id`. `None` when `id` is unreachable (or not an object).
pub fn dominator_chain(view: &HeapView<'_>, id: u32) -> Option<Vec<u32>> {
    let mut chain = vec![id];
    let mut cur = id;
    // A chain is never longer than the number of objects; the bound guards a corrupt array.
    for _ in 0..=view.objects() {
        match view.idom_of(cur) {
            VIRTUAL_ROOT => {
                chain.reverse();
                return Some(chain);
            }
            NONE => return None,
            d => {
                chain.push(d);
                cur = d;
            }
        }
    }
    None
}

/// Kinds of the GC root records of `id` (empty when it is not a root), in record order.
pub fn root_kinds(view: &HeapView<'_>, id: u32) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for r in view.roots.iter().filter(|r| r.object == id) {
        if !kinds.contains(&r.kind.name()) {
            kinds.push(r.kind.name());
        }
    }
    kinds
}

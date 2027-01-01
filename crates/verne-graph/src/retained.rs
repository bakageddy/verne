//! Retained sizes and dominator-subtree node counts by one reverse sweep: in preorder numbering
//! a dominator always has a smaller number than the nodes it dominates.
//!
//! Split in two so a caller can overlap the parallel half with Semi-NCA:
//! [`retained_sizes_prepare`] (shallow sizes in preorder; needs only the DFS) and
//! [`retained_sizes_accumulate`] (the sequential sweep; needs the dominators).

use crate::offsets::check_len;
use crate::{GraphError, par};

/// Fills `retained[p]` (bytes) and `subtree[p]` (nodes, including `p`) for every preorder
/// number `p` in `1..=r`, from immediate dominators `idom` (`r + 1` entries), `order` (preorder
/// to node, at least `r + 1` entries) and per-node `shallow` sizes. Entry 0 receives the totals
/// over all reached nodes.
pub fn retained_sizes(
    idom: &[u32],
    order: &[u32],
    shallow: &[u32],
    retained: &mut [u64],
    subtree: &mut [u32],
) -> Result<(), GraphError> {
    check_len("retained", idom.len() as u64, retained.len())?;
    retained_sizes_prepare(order, shallow, retained, subtree)?;
    retained_sizes_accumulate(idom, retained, subtree)
}

/// First half of [`retained_sizes`] (parallel): `retained[p] = shallow[order[p]]`,
/// `subtree[p] = 1`, entry 0 zero. Both slices have `r + 1` entries.
pub fn retained_sizes_prepare(
    order: &[u32],
    shallow: &[u32],
    retained: &mut [u64],
    subtree: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = retained.len();
    check_len("subtree", nodes as u64, subtree.len())?;
    if order.len() < nodes {
        check_len("order", nodes as u64, order.len())?;
    }
    if nodes == 0 {
        return Ok(());
    }
    crate::trace::mark("start");
    par::join(
        || {
            par::for_chunks_mut(retained, 1 << 16, |c, chunk| {
                let lo = c << 16;
                for (j, x) in chunk.iter_mut().enumerate() {
                    let p = lo + j;
                    *x = if p == 0 {
                        0
                    } else {
                        u64::from(shallow[order[p] as usize])
                    };
                }
            });
        },
        || par::fill(subtree, 1),
    );
    subtree[0] = 0;
    crate::trace::mark("prepare");
    Ok(())
}

/// Second half of [`retained_sizes`] (sequential): adds every node into its dominator, from the
/// last preorder number to the first.
pub fn retained_sizes_accumulate(
    idom: &[u32],
    retained: &mut [u64],
    subtree: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = idom.len();
    check_len("retained", nodes as u64, retained.len())?;
    check_len("subtree", nodes as u64, subtree.len())?;
    for p in (1..nodes).rev() {
        let d = idom[p] as usize;
        retained[d] += retained[p];
        subtree[d] += subtree[p];
    }
    crate::trace::mark("accumulate");
    Ok(())
}

/// Positions of dominator-tree preorder handled by one task of [`group_retained`].
const GROUP_TASK: usize = 1 << 20;

/// Retained size of each group of nodes (a class's instances, say): the sum of the retained
/// sizes of the group's nodes that no other node of the same group dominates, which is the
/// size of everything the group keeps alive together.
///
/// Inputs are node-id columns as [`dominance`](crate::dominance::dominance) gives them:
/// `dom_order` (position → node, reached nodes only), `dom_pos`, `idom`
/// ([`VIRTUAL_ROOT`](crate::VIRTUAL_ROOT) at the top), `subtree` and `retained`; `group(v)` is
/// the group of node `v`, below `groups` (others are skipped).
///
/// One pass over the preorder: a node is counted unless an earlier node of its group covers
/// its position (`pos < cover[group]`, the end of that node's subtree). Subtrees nest, so the
/// outermost covering node is the one that matters. The preorder is split into parallel
/// tasks; each starts by walking the dominator chain of its first node, which sets `cover`
/// from the ancestors before it. Same result on any number of threads.
#[allow(clippy::cast_possible_truncation)]
pub fn group_retained<G>(
    dom_order: &[u32],
    dom_pos: &[u32],
    idom: &[u32],
    subtree: &[u32],
    retained: &[u64],
    groups: usize,
    group: G,
) -> Result<Vec<u64>, GraphError>
where
    G: Fn(u32) -> u32 + Sync + Send,
{
    group_retained_in_tasks(
        GROUP_TASK, dom_order, dom_pos, idom, subtree, retained, groups, group,
    )
}

/// [`group_retained`] with tasks of `task` positions (for tests of the task boundaries).
#[doc(hidden)]
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
pub fn group_retained_in_tasks<G>(
    task: usize,
    dom_order: &[u32],
    dom_pos: &[u32],
    idom: &[u32],
    subtree: &[u32],
    retained: &[u64],
    groups: usize,
    group: G,
) -> Result<Vec<u64>, GraphError>
where
    G: Fn(u32) -> u32 + Sync + Send,
{
    let task = task.max(1);
    let n = idom.len() as u64;
    check_len("dom_pos", n, dom_pos.len())?;
    check_len("subtree", n, subtree.len())?;
    check_len("retained", n, retained.len())?;
    let get = |a: &[u32], v: u32| a.get(v as usize).copied().unwrap_or(crate::NONE);
    let tasks = dom_order.len().div_ceil(task);
    let parts = par::map_tasks(tasks, |t| {
        let lo = t * task;
        let hi = (lo + task).min(dom_order.len());
        let mut cover = vec![0u32; groups];
        let mut sum = vec![0u64; groups];
        // Ancestors of the first node, innermost first; the outermost of a group ends last.
        if let Some(&first) = dom_order.get(lo) {
            let mut u = get(idom, first);
            let mut guard = dom_order.len();
            while u != crate::VIRTUAL_ROOT && u != crate::NONE && guard > 0 {
                let g = group(u) as usize;
                let end = get(dom_pos, u).saturating_add(get(subtree, u));
                if let Some(c) = cover.get_mut(g) {
                    *c = (*c).max(end);
                }
                u = get(idom, u);
                guard -= 1;
            }
        }
        for (p, &v) in (lo as u32..).zip(dom_order.get(lo..hi).unwrap_or_default()) {
            let g = group(v) as usize;
            let Some(c) = cover.get_mut(g) else { continue };
            if p < *c {
                continue;
            }
            *c = p.saturating_add(get(subtree, v));
            if let Some(s) = sum.get_mut(g) {
                *s += retained.get(v as usize).copied().unwrap_or(0);
            }
        }
        sum
    });
    let mut total = vec![0u64; groups];
    for part in parts {
        for (t, s) in total.iter_mut().zip(part) {
            *t += s;
        }
    }
    Ok(total)
}

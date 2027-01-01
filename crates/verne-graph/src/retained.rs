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

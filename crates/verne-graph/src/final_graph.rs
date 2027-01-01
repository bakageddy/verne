//! The outbound and inbound graphs in final ids.

use verne_store::hint::prefetch_read;

use crate::offsets::{BLOCK, BLOCK_SHIFT, base_len, check_len, to_usize};
use crate::{Csr, GraphError, par, transpose};

/// Outbound CSR in final ids: list `f` is node `final_to_node[f]`'s list with every target
/// mapped through `node_to_final`, in the original edge order. Edges from unreached nodes are
/// dropped (edges of reached nodes only lead to reached nodes).
///
/// `low` needs `r + 1` entries, `base` [`base_len`]`(r)`, `targets` the number of reached edges
/// (see [`DfsStats`](crate::DfsStats)). Returns the number of edges written.
pub fn outbound_final(
    graph: Csr<'_>,
    node_to_final: &[u32],
    final_to_node: &[u32],
    low: &mut [u32],
    base: &mut [u64],
    targets: &mut [u32],
) -> Result<u64, GraphError> {
    let r = final_to_node.len();
    check_len(
        "node_to_final",
        graph.num_nodes() as u64,
        node_to_final.len(),
    )?;
    check_len("outbound low", r as u64 + 1, low.len())?;
    check_len("outbound base", base_len(r) as u64, base.len())?;
    crate::trace::mark("start");
    let off = graph.offsets;
    #[allow(clippy::cast_possible_truncation)]
    let total = crate::offsets::build(r, |f| off.degree(final_to_node[f]) as u32, low, base)?;
    crate::trace::mark("offsets");
    check_len("outbound targets", total, targets.len())?;
    let mut bounds: Vec<usize> = base.iter().map(|&b| to_usize(b)).collect();
    bounds.push(to_usize(total));
    let parts = par::split_by_bounds(targets, &bounds);
    par::for_each_item(parts, |b, part| {
        let lo = b << BLOCK_SHIFT;
        let hi = (lo + BLOCK).min(r);
        let mut k = 0usize;
        for f in lo..hi {
            if f + 8 < hi {
                prefetch_read(off.low(), final_to_node[f + 8] as usize);
            }
            let u = final_to_node[f];
            for &w in graph.targets_of(u) {
                part[k] = node_to_final[w as usize];
                k += 1;
            }
        }
    });
    crate::trace::mark("fill");
    Ok(total)
}

/// Inbound CSR in final ids, each list ascending by source, from the outbound graph of
/// [`outbound_final`]. Same sizes as [`transpose`].
pub fn inbound_final(
    outbound: Csr<'_>,
    low: &mut [u32],
    base: &mut [u64],
    sources: &mut [u32],
) -> Result<(), GraphError> {
    transpose(outbound, outbound.num_nodes(), low, base, sources)
}

//! Renumbering to dominator-tree preorder.
//!
//! Final id 0 is the first top-level node; a node's children follow it, ordered by retained size
//! descending and then by node id ascending; top-level nodes are ordered the same way. So the
//! nodes retained by `v` are exactly the final ids `v..v + subtree[v]`.
//!
//! 1. Children lists of the dominator tree: the transpose of `p -> idom[p]` (parallel, no
//!    atomics). Each list is sorted by the key above on packed 128-bit keys, and every child
//!    records the subtree sizes of its preceding siblings (parallel over parents; long lists
//!    such as the virtual root's are themselves sorted in parallel).
//! 2. Final ids top-down in preorder: a dominator has a smaller preorder number than the nodes
//!    it dominates, so `fin[p] = fin[idom[p]] + 1 + rank[p]` is one streaming pass.
//! 3. Every output column is a parallel scatter to distinct final ids.

use crate::offsets::{base_len, check_len};
use crate::transpose::{Idom, transpose_rows};
use crate::{GraphError, NONE, Offsets, OffsetsRef, par};

/// Output columns of [`renumber`].
#[derive(Debug)]
pub struct RenumberOut<'a> {
    /// Per node (`n` entries): final id, or [`NONE`] when unreached.
    pub node_to_final: &'a mut [u32],
    /// Per final id (`r` entries): node id.
    pub final_to_node: &'a mut [u32],
    /// Per final id: final id of the immediate dominator, or [`NONE`] for top-level nodes.
    pub dominator: &'a mut [u32],
    /// Per final id: retained size in bytes.
    pub retained: &'a mut [u64],
    /// Per final id: number of nodes retained (including itself).
    pub subtree: &'a mut [u32],
}

/// Scratch arrays for [`renumber`]: `child_offsets` `r + 2` entries, `children` `r`, `fin`
/// `r + 1`.
#[derive(Debug)]
pub struct RenumberScratch<'a> {
    pub child_offsets: &'a mut [u32],
    pub children: &'a mut [u32],
    pub fin: &'a mut [u32],
}

const CHUNK: usize = 1 << 16;

/// Renumbers to dominator-tree preorder. Inputs are indexed by preorder (`r + 1` entries, entry
/// 0 = virtual root): `idom`, `retained`, `subtree` from [`retained_sizes`](crate::retained_sizes),
/// and `order` (preorder to node, at least `r + 1` entries). Returns the number of unreached
/// nodes; they are the nodes whose `node_to_final` is [`NONE`].
pub fn renumber(
    idom: &[u32],
    retained: &[u64],
    subtree: &[u32],
    order: &[u32],
    out: RenumberOut<'_>,
    scratch: RenumberScratch<'_>,
) -> Result<u64, GraphError> {
    let RenumberOut {
        node_to_final,
        final_to_node,
        dominator,
        retained: retained_out,
        subtree: subtree_out,
    } = out;
    let RenumberScratch {
        child_offsets,
        children,
        fin,
    } = scratch;
    let nodes = idom.len();
    let r = nodes.saturating_sub(1);
    let n = node_to_final.len();
    if nodes == 0 {
        par::fill(node_to_final, NONE);
        return Ok(n as u64);
    }
    final_ids(idom, retained, subtree, order, child_offsets, children, fin)?;
    let fin = &*fin;
    map_nodes_and_dominators(fin, order, idom, node_to_final, final_to_node, dominator)?;
    permute_sizes(fin, retained, subtree, retained_out, subtree_out)?;
    Ok((n - r) as u64)
}

/// Step 1 and 2 of [`renumber`] alone: `fin[p]` = final id of preorder `p` (`fin[0]` is left as
/// it was). Scratch sizes as in [`RenumberScratch`]; only `fin` is meaningful afterwards. The
/// columns can then be produced one at a time ([`map_nodes`], [`map_dominators`],
/// [`permute_u32`], [`permute_u64`]), freeing each input as soon as it is consumed.
pub fn final_ids(
    idom: &[u32],
    retained: &[u64],
    subtree: &[u32],
    order: &[u32],
    child_offsets: &mut [u32],
    children: &mut [u32],
    fin: &mut [u32],
) -> Result<(), GraphError> {
    let mut child_base = vec![0u64; base_len(idom.len())];
    dominator_children(idom, child_offsets, &mut child_base, children)?;
    let off = Offsets::from_parts(&*child_offsets, &child_base[..])?;
    final_ids_from_children(idom, retained, subtree, order, off, children, fin)
}

/// The dominator tree's children lists (the first step of [`final_ids`]; needs only `idom`, so
/// it can overlap [`retained_sizes_accumulate`](crate::retained_sizes_accumulate)): the children
/// of `x` are `children[range(x)]`, ascending. `low` needs `r + 2` entries, `base`
/// [`base_len`]`(r + 1)`, `children` `r`.
pub fn dominator_children(
    idom: &[u32],
    low: &mut [u32],
    base: &mut [u64],
    children: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = idom.len();
    check_len("children", nodes.saturating_sub(1) as u64, children.len())?;
    transpose_rows(&Idom(idom), nodes, nodes, low, base, children)?;
    crate::trace::mark("dominator_children");
    Ok(())
}

/// The rest of [`final_ids`], from the lists of [`dominator_children`].
pub fn final_ids_from_children(
    idom: &[u32],
    retained: &[u64],
    subtree: &[u32],
    order: &[u32],
    child_offsets: OffsetsRef<'_>,
    children: &[u32],
    fin: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = idom.len();
    check_len("retained", nodes as u64, retained.len())?;
    check_len("subtree", nodes as u64, subtree.len())?;
    check_len("child offsets", nodes as u64, child_offsets.num_nodes())?;
    check_len("fin", nodes as u64, fin.len())?;
    if order.len() < nodes {
        check_len("order", nodes as u64, order.len())?;
    }
    if nodes == 0 {
        return Ok(());
    }
    rank_children(child_offsets, children, retained, subtree, order, fin);
    crate::trace::mark("rank_children");
    propagate(idom, fin);
    crate::trace::mark("propagate");
    Ok(())
}

/// `node_to_final[order[p]] = fin[p]` (every other node gets [`NONE`]) and
/// `final_to_node[fin[p]] = order[p]`.
pub fn map_nodes(
    fin: &[u32],
    order: &[u32],
    node_to_final: &mut [u32],
    final_to_node: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = fin.len();
    check_len(
        "final_to_node",
        nodes.saturating_sub(1) as u64,
        final_to_node.len(),
    )?;
    par::fill(node_to_final, NONE);
    let n2f = par::atomic_u32(node_to_final);
    let f2n = par::atomic_u32(final_to_node);
    for_preorder(nodes, |p| {
        let node = order[p];
        par::put32(n2f, node as usize, fin[p]);
        par::put32(f2n, fin[p] as usize, node);
    });
    Ok(())
}

/// `dominator[fin[p]] = fin[idom[p]]`, or [`NONE`] when `idom[p]` is the virtual root.
pub fn map_dominators(fin: &[u32], idom: &[u32], dominator: &mut [u32]) -> Result<(), GraphError> {
    let nodes = fin.len();
    check_len("dominator", nodes.saturating_sub(1) as u64, dominator.len())?;
    let dom = par::atomic_u32(dominator);
    for_preorder(nodes, |p| {
        let d = idom[p];
        par::put32(
            dom,
            fin[p] as usize,
            if d == 0 { NONE } else { fin[d as usize] },
        );
    });
    Ok(())
}

/// `dst[fin[p]] = src[p]` for `p` in `1..=r`.
pub fn permute_u32(fin: &[u32], src: &[u32], dst: &mut [u32]) -> Result<(), GraphError> {
    let nodes = fin.len();
    check_len("permute dst", nodes.saturating_sub(1) as u64, dst.len())?;
    let d = par::atomic_u32(dst);
    for_preorder(nodes, |p| par::put32(d, fin[p] as usize, src[p]));
    Ok(())
}

/// `dst[fin[p]] = src[p]` for `p` in `1..=r`.
pub fn permute_u64(fin: &[u32], src: &[u64], dst: &mut [u64]) -> Result<(), GraphError> {
    let nodes = fin.len();
    check_len("permute dst", nodes.saturating_sub(1) as u64, dst.len())?;
    let d = par::atomic_u64(dst);
    for_preorder(nodes, |p| par::put64(d, fin[p] as usize, src[p]));
    Ok(())
}

/// [`map_nodes`] and [`map_dominators`] in one pass (one read of `fin` and `order`).
pub fn map_nodes_and_dominators(
    fin: &[u32],
    order: &[u32],
    idom: &[u32],
    node_to_final: &mut [u32],
    final_to_node: &mut [u32],
    dominator: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = fin.len();
    let r = nodes.saturating_sub(1) as u64;
    check_len("final_to_node", r, final_to_node.len())?;
    check_len("dominator", r, dominator.len())?;
    check_len("idom", nodes as u64, idom.len())?;
    par::fill(node_to_final, NONE);
    let n2f = par::atomic_u32(node_to_final);
    let f2n = par::atomic_u32(final_to_node);
    let dom = par::atomic_u32(dominator);
    for_preorder(nodes, |p| {
        let f = fin[p];
        let node = order[p];
        let d = idom[p];
        par::put32(n2f, node as usize, f);
        par::put32(f2n, f as usize, node);
        par::put32(dom, f as usize, if d == 0 { NONE } else { fin[d as usize] });
    });
    Ok(())
}

/// Per-node columns of [`node_columns`] (`n` entries each, except `dom_order`).
#[derive(Debug)]
pub struct NodeColumns<'a> {
    /// Immediate dominator's node id, [`VIRTUAL_ROOT`](crate::VIRTUAL_ROOT) for nodes dominated
    /// only by the virtual root, [`NONE`] for unreached nodes.
    pub idom: &'a mut [u32],
    /// Retained bytes (0 when unreached).
    pub retained: &'a mut [u64],
    /// Nodes retained, itself included (0 when unreached).
    pub subtree: &'a mut [u32],
    /// Position in dominator-tree preorder ([`NONE`] when unreached).
    pub dom_pos: &'a mut [u32],
    /// Per position (`r` entries): node id. The nodes retained by `v` are
    /// `dom_order[dom_pos[v]..dom_pos[v] + subtree[v]]`.
    pub dom_order: &'a mut [u32],
}

/// The results of the kernels indexed by node id instead of preorder, from `fin` (of
/// [`final_ids`]), `order` (preorder to node), `idom` (preorder, `r + 1` entries) and the
/// retained sizes and counts (preorder). One parallel scatter pass after filling the
/// unreached defaults.
pub fn node_columns(
    fin: &[u32],
    order: &[u32],
    idom: &[u32],
    retained: &[u64],
    subtree: &[u32],
    out: NodeColumns<'_>,
) -> Result<(), GraphError> {
    let NodeColumns {
        idom: node_idom,
        retained: node_retained,
        subtree: node_subtree,
        dom_pos,
        dom_order,
    } = out;
    let nodes = fin.len();
    let r = nodes.saturating_sub(1) as u64;
    check_len("idom", nodes as u64, idom.len())?;
    check_len("retained", nodes as u64, retained.len())?;
    check_len("subtree", nodes as u64, subtree.len())?;
    check_len("dom_order", r, dom_order.len())?;
    let n = node_idom.len() as u64;
    check_len("node retained", n, node_retained.len())?;
    check_len("node subtree", n, node_subtree.len())?;
    check_len("dom_pos", n, dom_pos.len())?;
    if order.len() < nodes {
        check_len("order", nodes as u64, order.len())?;
    }
    par::join(
        || {
            par::join(
                || par::fill(node_idom, NONE),
                || par::fill(node_retained, 0),
            )
        },
        || par::join(|| par::fill(node_subtree, 0), || par::fill(dom_pos, NONE)),
    );
    let dom = par::atomic_u32(node_idom);
    let ret = par::atomic_u64(node_retained);
    let sub = par::atomic_u32(node_subtree);
    let pos = par::atomic_u32(dom_pos);
    let ord = par::atomic_u32(dom_order);
    for_preorder(nodes, |p| {
        let node = order[p] as usize;
        let f = fin[p];
        let d = idom[p];
        par::put32(
            dom,
            node,
            if d == 0 {
                crate::VIRTUAL_ROOT
            } else {
                order[d as usize]
            },
        );
        par::put64(ret, node, retained[p]);
        par::put32(sub, node, subtree[p]);
        par::put32(pos, node, f);
        par::put32(ord, f as usize, order[p]);
    });
    Ok(())
}

/// [`permute_u64`] of the retained sizes and [`permute_u32`] of the subtree counts in one pass.
pub fn permute_sizes(
    fin: &[u32],
    retained: &[u64],
    subtree: &[u32],
    retained_out: &mut [u64],
    subtree_out: &mut [u32],
) -> Result<(), GraphError> {
    let nodes = fin.len();
    let r = nodes.saturating_sub(1) as u64;
    check_len("retained out", r, retained_out.len())?;
    check_len("subtree out", r, subtree_out.len())?;
    let ret = par::atomic_u64(retained_out);
    let sub = par::atomic_u32(subtree_out);
    for_preorder(nodes, |p| {
        let f = fin[p] as usize;
        par::put64(ret, f, retained[p]);
        par::put32(sub, f, subtree[p]);
    });
    Ok(())
}

/// Calls `f(p)` for every `p` in `1..nodes`, in parallel chunks.
fn for_preorder<F: Fn(usize) + Sync + Send>(nodes: usize, f: F) {
    par::for_tasks(nodes.div_ceil(CHUNK), |c| {
        let lo = (c * CHUNK).max(1);
        let hi = ((c + 1) * CHUNK).min(nodes);
        (lo..hi).for_each(&f);
    });
}

/// Lists at least this long are ranked with parallel gathers and a parallel sort.
const BIG_LIST: usize = if cfg!(test) { 64 } else { 1 << 16 };

/// For every child `c` of every node (in parallel over parents), `fin[c]` = the total subtree
/// size of the siblings that precede it in the final order: retained size descending, then node
/// id ascending. The sort runs on packed 128-bit keys gathered once per child, so comparisons
/// never touch the node-indexed arrays.
fn rank_children(
    off: OffsetsRef<'_>,
    children: &[u32],
    retained: &[u64],
    subtree: &[u32],
    order: &[u32],
    fin: &mut [u32],
) {
    let nodes = off.num_nodes();
    let fin = par::atomic_u32(fin);
    let key = |ch: u32| {
        let i = ch as usize;
        (u128::from(!retained[i]) << 64) | (u128::from(order[i]) << 32) | u128::from(ch)
    };
    #[allow(clippy::cast_possible_truncation)]
    let child_of = |k: u128| k as u32;
    let mut big: Vec<usize> = Vec::new();
    let bigs: Vec<Vec<usize>> = par::map_tasks(nodes.div_ceil(CHUNK), |c| {
        let lo = c * CHUNK;
        let hi = ((c + 1) * CHUNK).min(nodes);
        let mut keys: Vec<u128> = Vec::new();
        let mut big = Vec::new();
        #[allow(clippy::cast_possible_truncation)]
        for x in lo..hi {
            let list = &children[off.urange(x as u32)];
            match list {
                [] => {}
                [only] => par::put32(fin, *only as usize, 0),
                _ if list.len() >= BIG_LIST => big.push(x),
                _ => {
                    keys.clear();
                    keys.extend(list.iter().map(|&ch| key(ch)));
                    keys.sort_unstable();
                    let mut rel = 0u32;
                    for &k in &keys {
                        let ch = child_of(k);
                        par::put32(fin, ch as usize, rel);
                        rel += subtree[ch as usize];
                    }
                }
            }
        }
        big
    });
    for b in bigs {
        big.extend(b);
    }
    // Long lists one at a time, each in parallel.
    for x in big {
        #[allow(clippy::cast_possible_truncation)]
        let list = &children[off.urange(x as u32)];
        let mut keys: Vec<u128> = vec![0; list.len()];
        par::for_chunks_mut(&mut keys, BIG_LIST, |c, part| {
            for (k, &ch) in part.iter_mut().zip(&list[c * BIG_LIST..]) {
                *k = key(ch);
            }
        });
        par::sort_u128(&mut keys);
        let mut sizes: Vec<u32> = vec![0; keys.len()];
        par::for_chunks_mut(&mut sizes, BIG_LIST, |c, part| {
            for (s, &k) in part.iter_mut().zip(&keys[c * BIG_LIST..]) {
                *s = subtree[child_of(k) as usize];
            }
        });
        exclusive_prefix(&mut sizes);
        par::for_tasks(keys.len().div_ceil(BIG_LIST), |c| {
            let lo = c * BIG_LIST;
            let hi = (lo + BIG_LIST).min(keys.len());
            for i in lo..hi {
                par::put32(fin, child_of(keys[i]) as usize, sizes[i]);
            }
        });
    }
}

/// In-place exclusive prefix sum, in parallel chunks.
fn exclusive_prefix(a: &mut [u32]) {
    let chunk = 1 << 18;
    let sums: Vec<u32> = par::map_tasks(a.len().div_ceil(chunk), |c| {
        let lo = c * chunk;
        let hi = (lo + chunk).min(a.len());
        a[lo..hi].iter().fold(0u32, |s, &x| s.wrapping_add(x))
    });
    let mut carry = Vec::with_capacity(sums.len());
    let mut acc = 0u32;
    for s in sums {
        carry.push(acc);
        acc = acc.wrapping_add(s);
    }
    par::for_chunks_mut(a, chunk, |c, part| {
        let mut run = carry[c];
        for x in part {
            let v = *x;
            *x = run;
            run = run.wrapping_add(v);
        }
    });
}

/// Final ids top-down in preorder: `fin[p] += fin[idom[p]] + 1` (0 for top-level nodes). A
/// dominator precedes the nodes it dominates, so its final id is already known. Sequential,
/// but a streaming pass: `idom[p]` is usually close to `p`.
fn propagate(idom: &[u32], fin: &mut [u32]) {
    for p in 1..fin.len() {
        let d = idom[p] as usize;
        if d != 0 {
            fin[p] += fin[d] + 1;
        }
    }
}

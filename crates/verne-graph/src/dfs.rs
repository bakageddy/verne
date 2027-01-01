//! Depth-first search from a virtual root whose children are the roots, in the order given.
//!
//! Sequential by nature (preorder numbers are what Semi-NCA needs). The loop keeps only an
//! explicit stack of edge cursors (16 bytes per level, so chains of any depth work) and a
//! visited bitmap (n/8 bytes, usually cache resident). Node-indexed writes (`pre`) are left to a
//! parallel scatter afterwards so the sequential loop only writes sequentially.

use verne_store::hint::prefetch_read;

use crate::offsets::check_len;
use crate::{Csr, GraphError, NONE, Tuning, par};

/// Counts from [`dfs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DfsStats {
    /// Reached nodes `r`; preorder numbers are `1..=r`.
    pub reached: u32,
    /// Edges whose source is reached (all of their targets are reached too).
    pub reached_edges: u64,
    /// Deepest stack depth.
    pub max_depth: u64,
}

/// Runs the DFS.
///
/// - `pre[node]`: preorder number (`1..=r`) or [`NONE`]. `n` entries.
/// - `order[k]`: node with preorder `k`; `order[0] = NONE` (virtual root). `n + 1` entries;
///   entries past `r` are left as they were.
/// - `parent[k]`: preorder number of the DFS parent of `k` (0 for children of the virtual
///   root); `parent[0] = NONE`. `n + 1` entries.
///
/// Duplicate roots are ignored after the first.
pub fn dfs(
    graph: Csr<'_>,
    roots: &[u32],
    pre: &mut [u32],
    order: &mut [u32],
    parent: &mut [u32],
    tuning: Tuning,
) -> Result<DfsStats, GraphError> {
    let n = graph.num_nodes();
    check_len("pre", n as u64, pre.len())?;
    check_len("order", n as u64 + 1, order.len())?;
    check_len("parent", n as u64 + 1, parent.len())?;
    if let Some(&r) = roots.iter().find(|&&r| r as usize >= n) {
        return Err(GraphError::NodeOutOfRange {
            what: "root",
            id: r,
            nodes: n as u64,
        });
    }
    crate::trace::mark("start");
    // Fault the output pages in on all threads: fresh (huge) pages first touched by the
    // sequential walk would have it wait for the kernel to zero (and maybe compact) them.
    par::join(|| par::fill(order, NONE), || par::fill(parent, NONE));
    crate::trace::mark("prefault");
    let stats = if tuning.prefetch {
        walk::<true>(graph, roots, order, parent)
    } else {
        walk::<false>(graph, roots, order, parent)
    };
    crate::trace::mark("walk");
    fill_pre(pre, &order[1..=stats.reached as usize]);
    crate::trace::mark("fill_pre");
    Ok(stats)
}

/// `pre[order[k]] = k + 1`, everything else `NONE`.
pub(crate) fn fill_pre(pre: &mut [u32], order_from_one: &[u32]) {
    par::fill(pre, NONE);
    let pre = par::atomic_u32(pre);
    let chunk = 1 << 18;
    par::for_tasks(order_from_one.len().div_ceil(chunk), |c| {
        let lo = c * chunk;
        let hi = (lo + chunk).min(order_from_one.len());
        for (k, &node) in order_from_one[lo..hi].iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            par::put32(pre, node as usize, (lo + k + 1) as u32);
        }
    });
}

/// How far ahead in the current adjacency list to prefetch.
const AHEAD: usize = 8;

#[inline(always)]
fn test_and_set(visited: &mut [u64], node: u32) -> bool {
    let w = &mut visited[(node >> 6) as usize];
    let bit = 1u64 << (node & 63);
    if *w & bit != 0 {
        return true;
    }
    *w |= bit;
    false
}

#[inline(always)]
fn is_set(visited: &[u64], node: u32) -> bool {
    visited[(node >> 6) as usize] & (1u64 << (node & 63)) != 0
}

fn walk<const PF: bool>(
    graph: Csr<'_>,
    roots: &[u32],
    order: &mut [u32],
    parent: &mut [u32],
) -> DfsStats {
    let n = graph.num_nodes();
    let off = graph.offsets;
    let targets = graph.targets;
    let low = off.low();
    let mut visited = vec![0u64; n.div_ceil(64)];
    // Frames of the nodes above the current one: (next edge, end of list).
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut max_depth = 0usize;
    let mut k: usize = 0;
    let mut edges = 0u64;
    order[0] = NONE;
    parent[0] = NONE;

    for &root in roots {
        if test_and_set(&mut visited, root) {
            continue;
        }
        k += 1;
        order[k] = root;
        parent[k] = 0;
        let mut cur = k;
        let r = off.urange(root);
        edges += (r.end - r.start) as u64;
        let (mut pos, mut end) = (r.start, r.end);
        loop {
            if pos < end {
                let w = targets[pos];
                if PF && pos + AHEAD < end {
                    // The siblings further along this list are likely discoveries soon. Two
                    // stages: load the offsets of the one AHEAD away, and the first targets of
                    // the one AHEAD/2 away (whose offsets were requested AHEAD/2 steps ago).
                    let x = targets[pos + AHEAD];
                    prefetch_read(&visited, (x >> 6) as usize);
                    prefetch_read(low, x as usize);
                    let y = targets[pos + AHEAD / 2];
                    if !is_set(&visited, y) {
                        prefetch_read(targets, crate::offsets::to_usize(off.start(y as usize)));
                    }
                }
                pos += 1;
                if !test_and_set(&mut visited, w) {
                    k += 1;
                    order[k] = w;
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        parent[k] = cur as u32;
                    }
                    stack.push((pos, end));
                    cur = k;
                    let r = off.urange(w);
                    edges += (r.end - r.start) as u64;
                    pos = r.start;
                    end = r.end;
                    if PF {
                        // The children of `w` are discovered next: request their offsets now
                        // so the misses overlap instead of following one another.
                        for &x in &targets[pos..end.min(pos + AHEAD)] {
                            prefetch_read(&visited, (x >> 6) as usize);
                            prefetch_read(low, x as usize);
                        }
                    }
                }
            } else {
                max_depth = max_depth.max(stack.len());
                match stack.pop() {
                    Some((p, e)) => {
                        pos = p;
                        end = e;
                        cur = parent[cur] as usize;
                    }
                    None => break,
                }
            }
        }
    }
    #[allow(clippy::cast_possible_truncation)]
    DfsStats {
        reached: k as u32,
        reached_edges: edges,
        max_depth: max_depth as u64 + u64::from(k > 0),
    }
}

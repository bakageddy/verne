//! Slow, obviously correct reference implementations for tests (quadratic or worse).

use crate::{Csr, NONE};

/// Reached set from `roots`, never entering `removed`.
fn reach(graph: Csr<'_>, roots: &[u32], removed: u32) -> Vec<bool> {
    let mut seen = vec![false; graph.num_nodes()];
    let mut stack: Vec<u32> = Vec::new();
    for &r in roots {
        if r != removed && !seen[r as usize] {
            seen[r as usize] = true;
            stack.push(r);
        }
    }
    while let Some(u) = stack.pop() {
        for &w in graph.targets_of(u) {
            if w != removed && !seen[w as usize] {
                seen[w as usize] = true;
                stack.push(w);
            }
        }
    }
    seen
}

/// Immediate dominator of every node, by definition: `d` dominates `w` when `w` is reached
/// from the roots but not once `d` is removed. Result per node: `None` if unreached,
/// `Some(NONE)` if dominated only by the virtual root, else `Some(idom)`.
pub fn idom_naive(graph: Csr<'_>, roots: &[u32]) -> Vec<Option<u32>> {
    let n = graph.num_nodes();
    let all = reach(graph, roots, NONE);
    // doms[w] = strict dominators of w.
    let mut doms: Vec<Vec<u32>> = vec![Vec::new(); n];
    for d in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let d32 = d as u32;
        if !all[d] {
            continue;
        }
        let without = reach(graph, roots, d32);
        for w in 0..n {
            if w != d && all[w] && !without[w] {
                doms[w].push(d32);
            }
        }
    }
    (0..n)
        .map(|w| {
            if !all[w] {
                return None;
            }
            // The immediate dominator is the strict dominator with the most strict dominators.
            let idom = doms[w]
                .iter()
                .copied()
                .max_by_key(|&d| doms[d as usize].len())
                .unwrap_or(NONE);
            Some(idom)
        })
        .collect()
}

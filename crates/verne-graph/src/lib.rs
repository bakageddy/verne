//! Graph kernels: reachability, dominators, retained sizes and renumbering.
//!
//! Rules for this crate:
//! - It knows nothing about HPROF. Inputs and outputs are plain slices of ids, so the caller
//!   decides where the memory lives (RAM or a mapped scratch file).
//! - No `unsafe`. Anything that needs it (prefetch hints, huge-page allocation) lives in
//!   `verne-store` behind a safe function.
//! - Every kernel gives the same result on one thread and on many (`parallel` feature).
//! - Node ids are `u32`. Edge counts and offsets are `u64`.
//!
//! # Numbering
//!
//! The input graph has nodes `0..n` ("node ids"). The kernels use three numberings:
//!
//! - **Preorder** (`1..=r`, `r` = reached nodes): the DFS discovery order from a virtual root
//!   whose children are the GC roots. Preorder 0 is the virtual root itself. Every array
//!   indexed by preorder has `r + 1` entries; entry 0 belongs to the virtual root.
//! - **Final ids** (`0..r`): dominator-tree preorder, children by retained size descending then
//!   node id ascending. The nodes retained by `v` are exactly `v..v + subtree[v]`.
//! - [`NONE`] (`u32::MAX`) marks "unreached" and "no dominator" (a top-level node).
//!
//! # Pipeline
//!
//! [`dfs`] → [`predecessors`] → [`dominators`] → [`retained_sizes`] → [`renumber`] →
//! [`outbound_final`] and [`inbound_final`]. [`pipeline::run`] chains them with owned memory;
//! each kernel can also be called on caller-owned slices. [`dominance::dominance`] is the
//! variant that keeps node ids: per-node dominator columns, the dominator-tree order as a
//! side permutation, and the inbound graph from reached sources ([`transpose_from`]).

// Hot-loop helpers are inlined on purpose; each use was measured.
#![allow(clippy::inline_always)]
// Graph code reads best with the textbook names (`u`, `v`, `w`, `p`, `r`, ...).
#![allow(clippy::many_single_char_names)]

mod dfs;
pub mod dominance;
mod dominators;
mod final_graph;
mod offsets;
mod par;
pub mod pipeline;
pub mod reference;
mod renumber;
mod retained;
pub mod synth;
mod transpose;

pub use dfs::{DfsStats, dfs};
pub use dominators::dominators;
pub use final_graph::{inbound_final, outbound_final};
pub use offsets::{BLOCK, BLOCK_SHIFT, Offsets, OffsetsRef, base_len, build as build_offsets};
pub use par::{threads, with_threads, worker_threads};
pub use renumber::{
    NodeColumns, RenumberOut, RenumberScratch, dominator_children, final_ids,
    final_ids_from_children, map_dominators, map_nodes, map_nodes_and_dominators, node_columns,
    permute_sizes, permute_u32, permute_u64, renumber,
};
pub use retained::{
    group_retained, group_retained_in_tasks, retained_sizes, retained_sizes_accumulate,
    retained_sizes_prepare,
};
pub use transpose::{predecessors, transpose, transpose_from};

/// Sentinel for "unreached", "no parent" and "no dominator".
pub const NONE: u32 = u32::MAX;

/// In per-node dominator columns ([`node_columns`]): "immediate dominator is the virtual root",
/// as opposed to [`NONE`] for unreached nodes. Node ids stay below it ([`Csr::new`]).
pub const VIRTUAL_ROOT: u32 = u32::MAX - 1;

/// Errors from the kernels. Each is a caller bug or a graph too large for the format.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum GraphError {
    /// A slice has the wrong length.
    #[error("{what} has {got} entries, expected {expected}")]
    Length {
        what: &'static str,
        expected: u64,
        got: u64,
    },
    /// A block of 65,536 nodes has more than `u32::MAX` edges.
    #[error("offsets block {block} spans more than 2^32 edges")]
    BlockOverflow { block: u64 },
    /// A node id (root or edge target) is not below the node count.
    #[error("{what} {id} is out of range (node count {nodes})")]
    NodeOutOfRange {
        what: &'static str,
        id: u32,
        nodes: u64,
    },
    /// The graph has `u32::MAX` nodes or more, so preorder numbers would collide with [`NONE`].
    #[error("graph has {nodes} nodes; at most {} are supported", u32::MAX - 1)]
    TooManyNodes { nodes: u64 },
    /// An output array could not be allocated (an index file could not be created).
    #[error("cannot allocate output {what}: {reason}")]
    Output { what: &'static str, reason: String },
    /// The worker thread pool could not be started ([`with_threads`]).
    #[error("cannot start the worker threads: {0}")]
    ThreadPool(String),
}

/// A directed graph in CSR form: node `i`'s targets are `targets[offsets.urange(i)]`.
#[derive(Debug, Clone, Copy)]
pub struct Csr<'a> {
    /// Per-node edge offsets.
    pub offsets: OffsetsRef<'a>,
    /// Concatenated adjacency lists.
    pub targets: &'a [u32],
}

impl<'a> Csr<'a> {
    /// Wraps offsets and targets, checking that their lengths agree.
    pub fn new(offsets: OffsetsRef<'a>, targets: &'a [u32]) -> Result<Self, GraphError> {
        offsets::check_len("targets", offsets.num_edges(), targets.len())?;
        if offsets.num_nodes() as u64 >= u64::from(u32::MAX) - 1 {
            return Err(GraphError::TooManyNodes {
                nodes: offsets.num_nodes() as u64,
            });
        }
        Ok(Self { offsets, targets })
    }

    /// Number of nodes.
    pub fn num_nodes(&self) -> usize {
        self.offsets.num_nodes()
    }

    /// Number of edges.
    pub fn num_edges(&self) -> u64 {
        self.offsets.num_edges()
    }

    /// The targets of `node`.
    #[inline(always)]
    pub fn targets_of(&self, node: u32) -> &'a [u32] {
        &self.targets[self.offsets.urange(node)]
    }

    /// Checks that every target is a node id (parallel scan). The kernels assume this and
    /// panic (safely) otherwise.
    pub fn validate(&self) -> Result<(), GraphError> {
        let n = self.num_nodes();
        let bad = par::map_tasks(self.targets.len().div_ceil(1 << 22), |c| {
            let lo = c << 22;
            let hi = (lo + (1 << 22)).min(self.targets.len());
            self.targets[lo..hi]
                .iter()
                .copied()
                .find(|&t| t as usize >= n)
        });
        match bad.into_iter().flatten().next() {
            Some(id) => Err(GraphError::NodeOutOfRange {
                what: "edge target",
                id,
                nodes: n as u64,
            }),
            None => Ok(()),
        }
    }
}

/// Performance knobs that never change a result (used to measure what they are worth).
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// Issue software prefetches in the sequential kernels.
    pub prefetch: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self { prefetch: true }
    }
}

#[cfg(test)]
mod tests;

#[doc(hidden)]
pub mod trace {
    //! Sub-stage timings on stderr for profiling, with the `trace` feature and
    //! `VERNE_GRAPH_TRACE` set. Compiles to nothing otherwise.
    #[cfg(all(feature = "trace", not(target_arch = "wasm32")))]
    pub fn mark(what: &str) {
        use std::sync::Mutex;
        use std::time::Instant;
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        if std::env::var_os("VERNE_GRAPH_TRACE").is_none() {
            return;
        }
        let now = Instant::now();
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = *last {
            #[allow(clippy::print_stderr)]
            {
                eprintln!("  {what:<28} {:8.1} ms", (now - t).as_secs_f64() * 1e3);
            }
        }
        *last = Some(now);
    }

    #[cfg(not(all(feature = "trace", not(target_arch = "wasm32"))))]
    #[inline(always)]
    pub fn mark(_what: &str) {}
}

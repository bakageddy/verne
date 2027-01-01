//! All kernels chained, with owned memory freed as soon as each array is consumed.
//!
//! This is the reference way to drive the kernels (used by the tests and the benchmark). An
//! indexer that places arrays in mapped scratch files calls the kernels itself in the same order.

use verne_store::{Backing, HugePageArray};

use crate::offsets::{base_len, to_usize};
use crate::{
    Csr, DfsStats, GraphError, Offsets, Tuning, dfs, dominator_children, dominators,
    final_ids_from_children, inbound_final, map_nodes_and_dominators, outbound_final, par,
    permute_sizes, predecessors, retained_sizes_accumulate, retained_sizes_prepare,
};

/// Offsets whose parts live in [`HugePageArray`]s.
pub type OwnedOffsets = Offsets<HugePageArray<u32>, Vec<u64>>;

/// Input graph, owned so the pipeline can free it once it is no longer needed.
#[derive(Debug)]
pub struct Input {
    /// Out-edge offsets.
    pub offsets: OwnedOffsets,
    /// Concatenated adjacency lists.
    pub targets: HugePageArray<u32>,
    /// Shallow size per node.
    pub shallow: HugePageArray<u32>,
    /// GC roots.
    pub roots: Vec<u32>,
}

impl Input {
    /// Builds the offsets from per-node degrees.
    pub fn from_degrees(
        degree: &[u32],
        targets: HugePageArray<u32>,
        shallow: HugePageArray<u32>,
        roots: Vec<u32>,
        backing: Backing,
    ) -> Result<Self, GraphError> {
        let offsets = offsets_from_degrees(degree.len(), |i| degree[i], backing)?;
        Ok(Self {
            offsets,
            targets,
            shallow,
            roots,
        })
    }
}

fn offsets_from_degrees<F>(
    n: usize,
    degree: F,
    backing: Backing,
) -> Result<OwnedOffsets, GraphError>
where
    F: Fn(usize) -> u32 + Sync + Send,
{
    let mut low = HugePageArray::<u32>::with_backing(n + 1, backing);
    let mut base = vec![0u64; base_len(n)];
    crate::offsets::build(n, degree, &mut low, &mut base)?;
    Offsets::from_parts(low, base)
}

/// Everything the kernels produce, in final ids.
#[derive(Debug)]
pub struct Output {
    /// DFS counts.
    pub dfs: DfsStats,
    /// Nodes not reached from the roots.
    pub unreached: u64,
    /// Per node: final id or [`NONE`](crate::NONE).
    pub node_to_final: HugePageArray<u32>,
    /// Per final id: node.
    pub final_to_node: HugePageArray<u32>,
    /// Per final id: dominator's final id or [`NONE`](crate::NONE).
    pub dominator: HugePageArray<u32>,
    /// Per final id: retained bytes.
    pub retained: HugePageArray<u64>,
    /// Per final id: retained node count.
    pub subtree: HugePageArray<u32>,
    /// Outbound graph in final ids.
    pub out_offsets: OwnedOffsets,
    /// Outbound targets.
    pub out_targets: HugePageArray<u32>,
    /// Inbound graph in final ids.
    pub in_offsets: OwnedOffsets,
    /// Inbound sources.
    pub in_sources: HugePageArray<u32>,
}

/// Pipeline stages, reported to the observer as each begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Dfs,
    Predecessors,
    Dominators,
    Retained,
    RenumberIds,
    RenumberColumns,
    Outbound,
    Inbound,
    Done,
}

impl Stage {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dfs => "dfs",
            Self::Predecessors => "predecessors",
            Self::Dominators => "dominators",
            Self::Retained => "retained",
            Self::RenumberIds => "renumber_ids",
            Self::RenumberColumns => "renumber_columns",
            Self::Outbound => "outbound",
            Self::Inbound => "inbound",
            Self::Done => "done",
        }
    }
}

/// The kernels' results up to the renumbered columns, with the input graph still alive.
///
/// [`columns`] stops here so that the caller can read the input graph in the light of the final
/// ids (for example the first target of each unreached node) before [`Renumbered::finish`]
/// builds the final graphs and frees it.
#[derive(Debug)]
pub struct Renumbered {
    /// Input out-edge offsets.
    pub offsets: OwnedOffsets,
    /// Input adjacency lists.
    pub targets: HugePageArray<u32>,
    /// Input shallow size per node (node order). [`Renumbered::finish`] does not read it, so
    /// the caller may swap it out and free it early.
    pub shallow: HugePageArray<u32>,
    /// DFS counts.
    pub dfs: DfsStats,
    /// Per node: final id or [`NONE`](crate::NONE).
    pub node_to_final: HugePageArray<u32>,
    /// Per final id: node.
    pub final_to_node: HugePageArray<u32>,
    /// Per final id: dominator's final id or [`NONE`](crate::NONE).
    pub dominator: HugePageArray<u32>,
    /// Per final id: retained bytes.
    pub retained: HugePageArray<u64>,
    /// Per final id: retained node count.
    pub subtree: HugePageArray<u32>,
}

impl Renumbered {
    /// The input graph.
    pub fn graph(&self) -> Result<Csr<'_>, GraphError> {
        Csr::new(self.offsets.view(), &self.targets)
    }

    /// Builds the outbound and inbound graphs in final ids, freeing the input graph as soon as
    /// the outbound one is written. `observe` is called at the start of each stage and once at
    /// the end.
    pub fn finish(self, observe: &mut dyn FnMut(Stage)) -> Result<Output, GraphError> {
        let arr32 = |len: usize| HugePageArray::<u32>::with_backing(len, Backing::Heap);
        let Self {
            offsets,
            targets,
            shallow,
            dfs: stats,
            node_to_final,
            final_to_node,
            dominator,
            retained,
            subtree,
        } = self;
        drop(shallow);
        let graph = Csr::new(offsets.view(), &targets)?;
        let n = graph.num_nodes();
        let r = stats.reached as usize;
        let m = to_usize(stats.reached_edges);

        observe(Stage::Outbound);
        let mut out_low = arr32(r + 1);
        let mut out_base = vec![0u64; base_len(r)];
        let mut out_targets = arr32(m);
        outbound_final(
            graph,
            &node_to_final,
            &final_to_node,
            &mut out_low,
            &mut out_base,
            &mut out_targets,
        )?;
        drop(targets);
        drop(offsets);
        let out_offsets = Offsets::from_parts(out_low, out_base)?;

        observe(Stage::Inbound);
        let mut in_low = arr32(r + 1);
        let mut in_base = vec![0u64; base_len(r)];
        let mut in_sources = arr32(m);
        inbound_final(
            Csr::new(out_offsets.view(), &out_targets)?,
            &mut in_low,
            &mut in_base,
            &mut in_sources,
        )?;
        let in_offsets = Offsets::from_parts(in_low, in_base)?;
        observe(Stage::Done);

        Ok(Output {
            dfs: stats,
            unreached: (n - r) as u64,
            node_to_final,
            final_to_node,
            dominator,
            retained,
            subtree,
            out_offsets,
            out_targets,
            in_offsets,
            in_sources,
        })
    }
}

/// Runs every kernel. `observe` is called at the start of each stage and once at the end.
pub fn run(
    input: Input,
    backing: Backing,
    tuning: Tuning,
    observe: &mut dyn FnMut(Stage),
) -> Result<Output, GraphError> {
    columns(input, backing, tuning, observe)?.finish(observe)
}

/// Runs the kernels up to the renumbered columns (stages [`Stage::Dfs`] to
/// [`Stage::RenumberColumns`]); [`Renumbered::finish`] does the rest.
#[allow(clippy::too_many_lines)] // one straight sequence of stages; splitting it hides the lifetimes
pub fn columns(
    input: Input,
    backing: Backing,
    tuning: Tuning,
    observe: &mut dyn FnMut(Stage),
) -> Result<Renumbered, GraphError> {
    // `backing` applies to the arrays that the sequential kernels access at random (DFS parents
    // and dominators, predecessor lists, Semi-NCA slots, retained sizes, final ids): there the
    // TLB misses of 4 KiB pages are on the critical path. Arrays written by parallel passes
    // stay on the heap: first-touch faults of 2 MiB pages (zeroing, compaction) cost more
    // there than the TLB saves (measured; see the crate report).
    let arr32 = |len: usize| HugePageArray::<u32>::with_backing(len, Backing::Heap);
    let arr64 = |len: usize| HugePageArray::<u64>::with_backing(len, Backing::Heap);
    let rnd32 = |len: usize| HugePageArray::<u32>::with_backing(len, backing);
    let rnd64 = |len: usize| HugePageArray::<u64>::with_backing(len, backing);
    let Input {
        offsets,
        targets,
        shallow,
        roots,
    } = input;
    let graph = Csr::new(offsets.view(), &targets)?;
    let n = graph.num_nodes();

    observe(Stage::Dfs);
    let mut pre = arr32(n);
    let mut order = arr32(n + 1);
    let mut parent = rnd32(n + 1);
    let stats = dfs(graph, &roots, &mut pre, &mut order, &mut parent, tuning)?;
    let r = stats.reached as usize;
    let m = to_usize(stats.reached_edges);

    observe(Stage::Predecessors);
    let mut plow = arr32(r + 2);
    let mut pbase = vec![0u64; base_len(r + 1)];
    // At most `m` entries; pages past the used length are never touched.
    let mut preds = rnd32(m);
    let used = predecessors(
        graph,
        &roots,
        &pre,
        stats.reached,
        &mut plow,
        &mut pbase,
        &mut preds,
    )?;
    drop(pre);
    let poff = Offsets::from_parts(plow, pbase)?;

    observe(Stage::Dominators);
    let mut idom = parent;
    {
        let mut slots = rnd64(r + 1);
        // `parent` is exactly `r + 1` long from here on.
        dominators(
            &mut idom[..=r],
            poff.view(),
            &mut preds[..to_usize(used)],
            &mut slots,
            tuning,
        )?;
    }
    drop(preds);
    drop(poff);

    observe(Stage::Retained);
    let mut ret = rnd64(r + 1);
    let mut sub = rnd32(r + 1);
    retained_sizes_prepare(&order, &shallow, &mut ret, &mut sub)?;
    // The sweep is sequential; the dominator tree's children lists (parallel) need only `idom`.
    let mut child_low = arr32(r + 2);
    let mut child_base = vec![0u64; base_len(r + 1)];
    let mut children = arr32(r);
    let (swept, listed) = par::join(
        || retained_sizes_accumulate(&idom[..=r], &mut ret, &mut sub),
        || dominator_children(&idom[..=r], &mut child_low, &mut child_base, &mut children),
    );
    swept?;
    listed?;

    observe(Stage::RenumberIds);
    let mut fin = rnd32(r + 1);
    final_ids_from_children(
        &idom[..=r],
        &ret,
        &sub,
        &order,
        Offsets::from_parts(&child_low[..], &child_base[..])?,
        &children,
        &mut fin,
    )?;
    drop(children);
    drop(child_low);

    observe(Stage::RenumberColumns);
    let mut node_to_final = arr32(n);
    let mut final_to_node = arr32(r);
    let mut dominator = arr32(r);
    map_nodes_and_dominators(
        &fin,
        &order,
        &idom[..=r],
        &mut node_to_final,
        &mut final_to_node,
        &mut dominator,
    )?;
    drop(order);
    drop(idom);
    let mut retained = arr64(r);
    let mut subtree = arr32(r);
    permute_sizes(&fin, &ret, &sub, &mut retained, &mut subtree)?;
    drop(ret);
    drop(sub);
    drop(fin);

    Ok(Renumbered {
        offsets,
        targets,
        shallow,
        dfs: stats,
        node_to_final,
        final_to_node,
        dominator,
        retained,
        subtree,
    })
}

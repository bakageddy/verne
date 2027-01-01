//! The kernels chained for an index that keeps node ids: nothing is renumbered.
//!
//! The input graph and shallow sizes are borrowed and stay the final ones. The result is a set
//! of per-node arrays (immediate dominator as a node id, retained size, subtree count, position
//! in dominator-tree preorder), the preorder itself (`dom_order`) and the inbound graph in node
//! ids restricted to reached sources. Scratch arrays are freed as soon as they are consumed.

use verne_store::{Backing, HugePageArray};

use crate::offsets::{base_len, to_usize};
use crate::pipeline::OwnedOffsets;
use crate::renumber::NodeColumns;
use crate::{
    Csr, DfsStats, GraphError, Offsets, Tuning, dfs, dominator_children, dominators,
    final_ids_from_children, node_columns, par, predecessors, retained_sizes_accumulate,
    retained_sizes_prepare, transpose_from,
};

/// Stages of [`dominance`], reported to the observer as each begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DominanceStage {
    Dfs,
    Predecessors,
    Dominators,
    Retained,
    DomOrder,
    NodeColumns,
    Inbound,
    Done,
}

impl DominanceStage {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dfs => "dfs",
            Self::Predecessors => "predecessors",
            Self::Dominators => "dominators",
            Self::Retained => "retained",
            Self::DomOrder => "dom_order",
            Self::NodeColumns => "node_columns",
            Self::Inbound => "inbound",
            Self::Done => "done",
        }
    }
}

/// What [`dominance`] produces. Arrays are indexed by node id unless stated.
#[derive(Debug)]
pub struct Dominance {
    /// DFS counts (`reached` = `r`).
    pub dfs: DfsStats,
    /// Immediate dominator: a node id, [`VIRTUAL_ROOT`](crate::VIRTUAL_ROOT) or
    /// [`NONE`](crate::NONE) (unreached).
    pub idom: HugePageArray<u32>,
    /// Retained bytes (0 when unreached).
    pub retained: HugePageArray<u64>,
    /// Nodes retained, itself included (0 when unreached).
    pub subtree: HugePageArray<u32>,
    /// Position in dominator-tree preorder, children by retained size descending then node id
    /// ascending ([`NONE`](crate::NONE) when unreached).
    pub dom_pos: HugePageArray<u32>,
    /// Per position (`r` entries): node id.
    pub dom_order: HugePageArray<u32>,
    /// Inbound graph (node ids, `n` lists): the sources of each node's incoming edges,
    /// ascending, reached sources only.
    pub in_offsets: OwnedOffsets,
    pub in_sources: HugePageArray<u32>,
}

/// Runs DFS, Semi-NCA dominators, retained sizes, the dominator-tree order and the inbound
/// graph on `graph`, without renumbering it. `shallow` has one entry per node. `observe` is
/// called at the start of each stage and once at the end. `backing` is used as in
/// [`pipeline::run`](crate::pipeline::run): for the arrays the sequential kernels access at
/// random.
#[allow(clippy::too_many_lines)] // one straight sequence of stages; splitting it hides the lifetimes
pub fn dominance(
    graph: Csr<'_>,
    shallow: &[u32],
    roots: &[u32],
    backing: Backing,
    tuning: Tuning,
    observe: &mut dyn FnMut(DominanceStage),
) -> Result<Dominance, GraphError> {
    let arr32 = |len: usize| HugePageArray::<u32>::with_backing(len, Backing::Heap);
    let arr64 = |len: usize| HugePageArray::<u64>::with_backing(len, Backing::Heap);
    let rnd32 = |len: usize| HugePageArray::<u32>::with_backing(len, backing);
    let rnd64 = |len: usize| HugePageArray::<u64>::with_backing(len, backing);
    let n = graph.num_nodes();
    crate::offsets::check_len("shallow", n as u64, shallow.len())?;

    observe(DominanceStage::Dfs);
    let mut pre = arr32(n);
    let mut order = arr32(n + 1);
    let mut parent = rnd32(n + 1);
    let stats = dfs(graph, roots, &mut pre, &mut order, &mut parent, tuning)?;
    let r = stats.reached as usize;
    let m = to_usize(stats.reached_edges);

    observe(DominanceStage::Predecessors);
    let mut plow = arr32(r + 2);
    let mut pbase = vec![0u64; base_len(r + 1)];
    let mut preds = rnd32(m);
    let used = predecessors(
        graph,
        roots,
        &pre,
        stats.reached,
        &mut plow,
        &mut pbase,
        &mut preds,
    )?;
    drop(pre);
    let poff = Offsets::from_parts(plow, pbase)?;

    observe(DominanceStage::Dominators);
    let mut idom = parent;
    {
        let mut slots = rnd64(r + 1);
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

    observe(DominanceStage::Retained);
    let mut ret = rnd64(r + 1);
    let mut sub = rnd32(r + 1);
    retained_sizes_prepare(&order, shallow, &mut ret, &mut sub)?;
    let mut child_low = arr32(r + 2);
    let mut child_base = vec![0u64; base_len(r + 1)];
    let mut children = arr32(r);
    let (swept, listed) = par::join(
        || retained_sizes_accumulate(&idom[..=r], &mut ret, &mut sub),
        || dominator_children(&idom[..=r], &mut child_low, &mut child_base, &mut children),
    );
    swept?;
    listed?;

    observe(DominanceStage::DomOrder);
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
    drop(child_base);

    observe(DominanceStage::NodeColumns);
    let mut node_idom = arr32(n);
    let mut retained = arr64(n);
    let mut subtree = arr32(n);
    let mut dom_pos = arr32(n);
    let mut dom_order = arr32(r);
    node_columns(
        &fin,
        &order,
        &idom[..=r],
        &ret,
        &sub,
        NodeColumns {
            idom: &mut node_idom,
            retained: &mut retained,
            subtree: &mut subtree,
            dom_pos: &mut dom_pos,
            dom_order: &mut dom_order,
        },
    )?;
    drop(fin);
    drop(order);
    drop(idom);
    drop(ret);
    drop(sub);

    observe(DominanceStage::Inbound);
    let mut in_low = arr32(n + 1);
    let mut in_base = vec![0u64; base_len(n)];
    let mut in_sources = arr32(m);
    let kept = transpose_from(graph, &dom_pos, &mut in_low, &mut in_base, &mut in_sources)?;
    if kept != stats.reached_edges {
        return Err(GraphError::Length {
            what: "inbound sources",
            expected: stats.reached_edges,
            got: kept,
        });
    }
    let in_offsets = Offsets::from_parts(in_low, in_base)?;
    observe(DominanceStage::Done);

    Ok(Dominance {
        dfs: stats,
        idom: node_idom,
        retained,
        subtree,
        dom_pos,
        dom_order,
        in_offsets,
        in_sources,
    })
}

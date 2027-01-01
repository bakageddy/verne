//! The indexing pipeline in two stages, as the on-disk index stores it:
//!
//! - **graph** ([`build_graph_stage`]): dump → raw graph ([`crate::build_raw_graph`]) → CSR
//!   offsets. Enough for the class histogram, instances, fields and references.
//! - **full** ([`build_full_stage`]): DFS, dominators, retained sizes and the dominator-tree
//!   order ([`verne_graph::dominance`]), the inbound graph, the unreachable objects by class and
//!   each class's retained size. It reads only the graph stage's arrays, never the dump.
//!
//! [`build_index`] runs both in memory and returns the [`HeapIndex`].
//!
//! Object ids are the raw ids of the front end (class objects first, then instances and arrays
//! in file order, then the synthetic system class loader) and never change: the raw outbound
//! graph and shallow sizes are the final ones, and the full stage only adds arrays indexed by
//! the same ids. The dominator-tree order is a side permutation (`dom_pos`, `dom_order`): the
//! objects retained by `v` are `dom_order[dom_pos[v]..dom_pos[v] + subtree[v]]`.
//!
//! Every large array exists once. Output arrays are allocated through an
//! [`Outputs`](verne_store::Outputs) under their index names ([`names`]), in RAM or straight in
//! an index file; the kernels borrow them; the only array consumed is the out-degree list,
//! freed once the offsets exist.

use std::collections::BTreeMap;
use std::time::Instant;

use verne_graph::dominance::{ColumnOffsets, Dominance, DominanceStage, OutputNames, dominance};
use verne_graph::{
    Csr, GraphError, NONE, Offsets, Tuning, VIRTUAL_ROOT, base_len, build_offsets, group_retained,
    with_threads,
};
use verne_store::{Backing, Column, DumpSource, Outputs};

use crate::address::AddressIndex;
use crate::cancel::{Cancel, catch_cancelled};
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::front::{FrontEnd, FrontOptions, build_raw_graph_in};
use crate::pass1::{HeapLayout, SubRecordCounts};
use crate::pass2::{ClassHistogram, Pass2Outputs, Pass2Stats, RawGraphParts, SHALLOW_OVERFLOW};
use crate::roots::Roots;
use crate::scan::Scan;
use crate::walk::Unit;

/// Names of the large arrays of the index (file names without `.bin`). See
/// `docs/index-format.md`.
pub mod names {
    /// Graph stage: outbound offsets (low words, per-block bases) and targets.
    pub const OUT_LOW: &str = "out.low";
    pub const OUT_BASE: &str = "out.base";
    pub const OUT_TARGETS: &str = "out.targets";
    /// Graph stage: shallow sizes.
    pub const SHALLOW: &str = "shallow";
    /// Graph stage: the file offset of every [`crate::CHECKPOINT`]th instance or array.
    pub const OBJ_CHECKPOINTS: &str = "obj.checkpoints";
    /// Full stage: per-object dominator columns.
    pub const IDOM: &str = "idom";
    pub const RETAINED: &str = "retained";
    pub const SUBTREE: &str = "subtree";
    pub const DOM_POS: &str = "dom.pos";
    pub const DOM_ORDER: &str = "dom.order";
    /// Full stage: inbound offsets and sources.
    pub const IN_LOW: &str = "in.low";
    pub const IN_BASE: &str = "in.base";
    pub const IN_SOURCES: &str = "in.sources";
    /// Graph stage: the address index.
    pub const ADDR_KEYS: &str = "addr.keys";
    pub const ADDR_DIR: &str = "addr.dir";
    pub const ADDR_BITS: &str = "addr.bits";
    pub const ADDR_RANK: &str = "addr.rank";
    pub const ADDR_FILE_INDEX: &str = "addr.file-index";
    pub const ADDR_RANK_OF_FILE: &str = "addr.rank-of-file";
    pub const CLASS_ADDR: &str = "class.addr";
    pub const CLASS_MAP_KEYS: &str = "class.map-keys";
    pub const CLASS_MAP_VALUES: &str = "class.map-values";
    /// Graph stage: objects and shallow bytes per class, all objects.
    pub const HIST: &str = "hist";
    /// Graph stage: the string table.
    pub const STR_IDS: &str = "str.ids";
    pub const STR_SPANS: &str = "str.spans";
    pub const STR_BYTES: &str = "str.bytes";
    /// Graph stage: the small tables (one blob).
    pub const TABLES: &str = "tables";
    /// Full stage: objects and shallow bytes per class, reachable objects only.
    pub const HIST_REACHABLE: &str = "hist.reachable";
    /// Full stage: retained bytes per class.
    pub const CLASS_RETAINED: &str = "class.retained";
    /// Full stage: the small tables (one blob).
    pub const FULL_TABLES: &str = "full.tables";
}

/// The full stage's output names.
const DOMINANCE_NAMES: OutputNames = OutputNames {
    idom: names::IDOM,
    retained: names::RETAINED,
    subtree: names::SUBTREE,
    dom_pos: names::DOM_POS,
    dom_order: names::DOM_ORDER,
    in_low: names::IN_LOW,
    in_sources: names::IN_SOURCES,
};

/// Options for [`build_index`] and the two stages.
#[derive(Debug, Clone, Copy)]
pub struct IndexOptions {
    /// Front-end options. `front.threads` also sizes the kernels' pool (`0` = one worker per
    /// physical core, as in [`verne_graph::worker_threads`]).
    pub front: FrontOptions,
    /// Backing of the arrays the sequential kernels access at random (see
    /// [`verne_graph::dominance::dominance`]).
    pub backing: Backing,
    pub tuning: Tuning,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            front: FrontOptions::default(),
            backing: Backing::HugePages,
            tuning: Tuning::default(),
        }
    }
}

/// A graph over object ids, in CSR form, whose arrays are output columns.
#[derive(Debug)]
pub struct Graph<'w> {
    pub offsets: ColumnOffsets<'w>,
    /// Concatenated adjacency lists (targets for the outbound graph, sources for the inbound).
    pub targets: Column<'w, u32>,
}

impl Graph<'_> {
    /// The graph as a borrowed CSR.
    pub fn csr(&self) -> Result<Csr<'_>, GraphError> {
        Csr::new(self.offsets.view(), &self.targets)
    }

    /// Number of edges.
    pub fn edge_count(&self) -> u64 {
        self.offsets.num_edges()
    }

    /// The adjacency list of `id`.
    pub fn of(&self, id: u32) -> &[u32] {
        adjacency(self.offsets.view(), &self.targets, id)
    }
}

/// The adjacency list of `id` in a CSR (empty for an unknown id).
pub(crate) fn adjacency<'a>(
    offsets: verne_graph::OffsetsRef<'a>,
    targets: &'a [u32],
    id: u32,
) -> &'a [u32] {
    if id as usize >= offsets.num_nodes() {
        return &[];
    }
    targets.get(offsets.urange(id)).unwrap_or_default()
}

/// Unreachable objects of one class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreachableClass {
    /// Class index ([`ClassTable`]).
    pub class: u32,
    pub objects: u64,
    pub shallow_bytes: u64,
}

/// Wall time of one stage, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageTime {
    pub stage: &'static str,
    pub seconds: f64,
}

/// The graph stage: the reference graph and per-object data. Arrays are indexed by object id
/// (`0..objects`) unless stated.
#[derive(Debug)]
pub struct GraphStage<'w> {
    /// Object ids: every object of the dump, reachable or not, plus the synthetic loader.
    pub objects: u32,
    /// Outbound references in field order; the first edge of every object is its class.
    pub outbound: Graph<'w>,
    /// Shallow size in bytes ([`SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: Column<'w, u32>,
    /// `(id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    /// File offset of the sub-record of instance or array number `k * CHECKPOINT` (class
    /// objects not counted), for every `k` (see [`crate::RawGraph::checkpoints`]).
    pub checkpoints: Column<'w, u64>,
    /// GC roots and thread-local roots (object ids).
    pub roots: Roots,
    pub classes: ClassTable,
    pub address_index: AddressIndex,
    pub layout: HeapLayout,
    pub counts: SubRecordCounts,
    pub pass2: Pass2Stats,
    /// Objects and shallow bytes per class over all objects, unreachable ones included.
    pub histogram: ClassHistogram,
    /// `(class index, references)`: unresolved references by holder class (see
    /// [`crate::RawGraph::unresolved_by_class`]).
    pub unresolved_by_class: Vec<(u32, u64)>,
    /// The units of the heap bodies and their object counts (to find an object in the file).
    pub units: Vec<Unit>,
    pub unit_objects: Vec<u32>,
    /// Front-end workers.
    pub threads: usize,
    /// Wall time per stage, in pipeline order.
    pub times: Vec<StageTime>,
}

/// What the full stage reads: borrowed graph-stage arrays, from memory or from an index.
#[derive(Debug, Clone, Copy)]
pub struct GraphInput<'a> {
    pub outbound: Csr<'a>,
    pub shallow: &'a [u32],
    pub shallow_overflow: &'a [(u32, u64)],
    /// Objects of the GC roots, in root order (repeats allowed).
    pub roots: &'a [u32],
    /// Number of classes.
    pub classes: u32,
    /// Objects and shallow bytes per class over all objects.
    pub histogram: &'a [[u64; 2]],
}

impl GraphStage<'_> {
    /// The stage's arrays, borrowed, as the full stage reads them. `root_ids` holds the GC
    /// root objects ([`Roots::object_ids`]).
    pub fn input<'a>(&'a self, root_ids: &'a [u32]) -> Result<GraphInput<'a>, IndexError> {
        Ok(GraphInput {
            outbound: self.outbound.csr()?,
            shallow: &self.shallow,
            shallow_overflow: &self.shallow_overflow,
            roots: root_ids,
            classes: u32::try_from(self.classes.len()).map_err(|_| IndexError::TooManyObjects)?,
            histogram: self.histogram.as_slice(),
        })
    }
}

/// The full stage: dominators, retained sizes, the dominator-tree order, the inbound graph and
/// the summaries computed from them. Arrays are indexed by object id unless stated.
#[derive(Debug)]
pub struct FullStage<'w> {
    /// Objects reachable from the GC roots.
    pub reachable: u32,
    /// Immediate dominator: an object id, [`VIRTUAL_ROOT`] (dominated only by the virtual
    /// root) or [`NONE`] (unreachable).
    pub idom: Column<'w, u32>,
    /// Retained bytes (0 when unreachable).
    pub retained: Column<'w, u64>,
    /// Objects retained, itself included (0 when unreachable).
    pub subtree: Column<'w, u32>,
    /// Position in dominator-tree preorder (children by retained size descending, then id
    /// ascending), [`NONE`] when unreachable.
    pub dom_pos: Column<'w, u32>,
    /// Per position (`reachable` entries): object id.
    pub dom_order: Column<'w, u32>,
    /// Inbound references: each list ascending by source, reachable sources only.
    pub inbound: Graph<'w>,
    /// Unreachable objects per class, most shallow bytes first.
    pub unreachable: Vec<UnreachableClass>,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    /// Shallow bytes of all reachable objects (= retained size of the virtual root).
    pub reachable_bytes: u64,
    /// `[objects, shallow bytes]` per class over reachable objects only (MAT's histogram).
    pub reachable_histogram: Vec<[u64; 2]>,
    /// Retained bytes per class: the sum over its instances that no other instance of the
    /// same class dominates ([`group_retained`]).
    pub class_retained: Vec<u64>,
    /// Wall time per stage.
    pub times: Vec<StageTime>,
}

/// Everything both stages produce, in memory. Arrays are indexed by object id (`0..objects`)
/// unless stated.
#[derive(Debug)]
pub struct HeapIndex {
    /// Object ids: every object of the dump, reachable or not, plus the synthetic loader.
    pub objects: u32,
    /// Objects reachable from the GC roots.
    pub reachable: u32,
    /// Outbound references in field order; the first edge of every object is its class.
    pub outbound: Graph<'static>,
    /// Shallow size in bytes ([`SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: Column<'static, u32>,
    /// `(id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    /// Immediate dominator: an object id, [`VIRTUAL_ROOT`] (dominated only by the virtual
    /// root) or [`NONE`] (unreachable).
    pub idom: Column<'static, u32>,
    /// Retained bytes (0 when unreachable).
    pub retained: Column<'static, u64>,
    /// Objects retained, itself included (0 when unreachable).
    pub subtree: Column<'static, u32>,
    /// Position in dominator-tree preorder (children by retained size descending, then id
    /// ascending), [`NONE`] when unreachable.
    pub dom_pos: Column<'static, u32>,
    /// Per position (`reachable` entries): object id.
    pub dom_order: Column<'static, u32>,
    /// Inbound references: each list ascending by source, reachable sources only.
    pub inbound: Graph<'static>,
    /// Unreachable objects per class, most shallow bytes first.
    pub unreachable: Vec<UnreachableClass>,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    /// Shallow bytes of all reachable objects (= retained size of the virtual root).
    pub reachable_bytes: u64,
    /// `[objects, shallow bytes]` per class over reachable objects only.
    pub reachable_histogram: Vec<[u64; 2]>,
    /// Retained bytes per class (see [`FullStage::class_retained`]).
    pub class_retained: Vec<u64>,
    /// See [`GraphStage::checkpoints`].
    pub checkpoints: Column<'static, u64>,
    /// GC roots and thread-local roots (object ids).
    pub roots: Roots,
    pub classes: ClassTable,
    pub address_index: AddressIndex,
    pub layout: HeapLayout,
    pub counts: SubRecordCounts,
    pub pass2: Pass2Stats,
    /// Objects and shallow bytes per class over all objects, unreachable ones included.
    pub histogram: ClassHistogram,
    /// `(class index, references)`: unresolved references by holder class (see
    /// [`crate::RawGraph::unresolved_by_class`]).
    pub unresolved_by_class: Vec<(u32, u64)>,
    /// The units of the heap bodies and their object counts (to find an object in the file).
    pub units: Vec<Unit>,
    pub unit_objects: Vec<u32>,
    /// Front-end workers.
    pub threads: usize,
    /// Wall time per stage, in pipeline order.
    pub times: Vec<StageTime>,
}

impl HeapIndex {
    /// Puts the two stages together (nothing is copied).
    pub fn from_stages(g: GraphStage<'static>, f: FullStage<'static>) -> Self {
        let mut times = g.times;
        times.extend(f.times);
        Self {
            objects: g.objects,
            reachable: f.reachable,
            outbound: g.outbound,
            shallow: g.shallow,
            shallow_overflow: g.shallow_overflow,
            idom: f.idom,
            retained: f.retained,
            subtree: f.subtree,
            dom_pos: f.dom_pos,
            dom_order: f.dom_order,
            inbound: f.inbound,
            unreachable: f.unreachable,
            unreachable_objects: f.unreachable_objects,
            unreachable_bytes: f.unreachable_bytes,
            reachable_bytes: f.reachable_bytes,
            reachable_histogram: f.reachable_histogram,
            class_retained: f.class_retained,
            checkpoints: g.checkpoints,
            roots: g.roots,
            classes: g.classes,
            address_index: g.address_index,
            layout: g.layout,
            counts: g.counts,
            pass2: g.pass2,
            histogram: g.histogram,
            unresolved_by_class: g.unresolved_by_class,
            units: g.units,
            unit_objects: g.unit_objects,
            threads: g.threads,
            times,
        }
    }

    /// Shallow size of `id`.
    pub fn shallow_of(&self, id: u32) -> Option<u64> {
        shallow_size(&self.shallow, &self.shallow_overflow, id)
    }

    /// Class index of `id` (its first outbound edge; `java.lang.Class` for class objects).
    pub fn class_of(&self, id: u32) -> Option<u32> {
        self.outbound.of(id).first().copied()
    }

    /// Address of `id` (0 for the synthetic system class loader).
    pub fn address_of(&self, id: u32) -> Option<u64> {
        self.address_index.address(id)
    }

    pub fn is_reachable(&self, id: u32) -> bool {
        self.dom_pos.get(id as usize).is_some_and(|&p| p != NONE)
    }

    /// The objects `id` retains (itself first), as ids in dominator-tree preorder.
    pub fn retained_set(&self, id: u32) -> &[u32] {
        retained_set(&self.dom_pos, &self.subtree, &self.dom_order, id)
    }

    /// Total wall time of all stages.
    pub fn total_seconds(&self) -> f64 {
        self.times.iter().map(|t| t.seconds).sum()
    }
}

pub(crate) fn retained_set<'a>(
    dom_pos: &[u32],
    subtree: &[u32],
    dom_order: &'a [u32],
    id: u32,
) -> &'a [u32] {
    let (Some(&pos), Some(&n)) = (dom_pos.get(id as usize), subtree.get(id as usize)) else {
        return &[];
    };
    if pos == NONE {
        return &[];
    }
    dom_order
        .get(pos as usize..pos as usize + n as usize)
        .unwrap_or_default()
}

pub(crate) fn shallow_size(shallow: &[u32], overflow: &[(u32, u64)], id: u32) -> Option<u64> {
    let s = *shallow.get(id as usize)?;
    if s != SHALLOW_OVERFLOW {
        return Some(u64::from(s));
    }
    let i = overflow.binary_search_by_key(&id, |e| e.0).ok()?;
    overflow.get(i).map(|e| e.1)
}

/// Records stage times and tells the observer when a stage starts.
struct Clock<'a> {
    times: Vec<StageTime>,
    current: Option<(&'static str, Instant)>,
    observe: &'a mut (dyn FnMut(&'static str) + Send),
}

impl Clock<'_> {
    fn start(&mut self, stage: &'static str) {
        self.stop();
        (self.observe)(stage);
        self.current = Some((stage, Instant::now()));
    }

    fn stop(&mut self) {
        if let Some((stage, t)) = self.current.take() {
            self.times.push(StageTime {
                stage,
                seconds: t.elapsed().as_secs_f64(),
            });
        }
    }
}

/// Runs the whole pipeline on the dump that `scan` describes, in memory.
///
/// `observe` is called with each stage's name as it starts (`"front"`, `"offsets"`, the
/// stages of [`DominanceStage`], `"summary"`) and with `"done"` at the end; the same names
/// appear in [`HeapIndex::times`], where the front end is broken down into its own stages.
pub fn build_index<S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &IndexOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
) -> Result<HeapIndex, IndexError> {
    build_index_cancellable(src, scan, opts, observe, &Cancel::new())
}

/// [`build_index`], returning [`IndexError::Cancelled`] soon after `cancel` is set (see
/// [`Cancel`] for where it is checked).
pub fn build_index_cancellable<S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &IndexOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<HeapIndex, IndexError> {
    let out = Outputs::ram();
    let g = build_graph_stage_in(src, scan, opts, &out, observe, cancel)?;
    let root_ids = g.roots.object_ids();
    let f = build_full_stage_in(&g.input(&root_ids)?, opts, &out, observe, cancel)?;
    drop(root_ids);
    (observe)("done");
    Ok(HeapIndex::from_stages(g, f))
}

/// The graph stage: front end and outbound offsets. Shallow sizes, targets and the offsets'
/// low words are allocated through `out` ([`names`]); the offsets' bases are a small `Vec`.
///
/// `observe` gets `"front"` and `"offsets"`.
pub fn build_graph_stage<'w, S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &IndexOptions,
    out: &Outputs<'w>,
    observe: &mut (dyn FnMut(&'static str) + Send),
) -> Result<GraphStage<'w>, IndexError> {
    build_graph_stage_in(src, scan, opts, out, observe, &Cancel::new())
}

/// [`build_graph_stage`], stopping with [`IndexError::Cancelled`] once `cancel` is set.
pub(crate) fn build_graph_stage_in<'w, S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &IndexOptions,
    out: &Outputs<'w>,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<GraphStage<'w>, IndexError> {
    let mut clock = Clock {
        times: Vec::new(),
        current: None,
        observe,
    };
    cancel.check()?;
    (clock.observe)("front");
    let fe = build_raw_graph_in(
        src,
        scan,
        &opts.front,
        &Pass2Outputs {
            out,
            shallow: names::SHALLOW,
            targets: names::OUT_TARGETS,
            checkpoints: names::OBJ_CHECKPOINTS,
        },
        cancel,
    )?;
    let ft = fe.times;
    for (stage, seconds) in [
        ("plan_units", ft.plan_units),
        ("pass1", ft.pass1),
        ("permutation", ft.permutation),
        ("class_table", ft.class_table),
        ("roots", ft.roots),
        ("pass2", ft.pass2),
    ] {
        clock.times.push(StageTime { stage, seconds });
    }
    let FrontEnd {
        units,
        unit_objects,
        counts,
        layout,
        classes,
        index,
        roots,
        graph,
        threads,
        ..
    } = fe;
    let objects = index.len();

    cancel.check()?;
    clock.start("offsets");
    let RawGraphParts {
        degree,
        targets,
        shallow,
        checkpoints,
        shallow_overflow,
        stats: pass2,
        unresolved_by_class,
        histogram,
    } = graph.into_parts();
    let n = degree.len();
    let mut low = out.array::<u32>(names::OUT_LOW, n + 1, opts.backing)?;
    let mut base = vec![0u64; base_len(n)];
    with_threads(opts.front.threads, || {
        build_offsets(n, |i| degree[i], &mut low, &mut base)
    })??;
    drop(degree);
    // `build_offsets` (about 0.2 s on 46 million objects) cannot be stopped inside.
    cancel.check()?;
    let outbound = Graph {
        offsets: Offsets::from_parts(low, base)?,
        targets,
    };
    clock.stop();

    Ok(GraphStage {
        objects,
        outbound,
        shallow,
        shallow_overflow,
        checkpoints,
        roots,
        classes,
        address_index: index,
        layout,
        counts,
        pass2,
        histogram,
        unresolved_by_class,
        units,
        unit_objects,
        threads,
        times: clock.times,
    })
}

/// The full stage over the graph stage's arrays. Its columns are allocated through `out`
/// ([`names`]).
///
/// `observe` gets the stages of [`DominanceStage`] and `"summary"`.
pub fn build_full_stage<'w>(
    g: &GraphInput<'_>,
    opts: &IndexOptions,
    out: &Outputs<'w>,
    observe: &mut (dyn FnMut(&'static str) + Send),
) -> Result<FullStage<'w>, IndexError> {
    build_full_stage_in(g, opts, out, observe, &Cancel::new())
}

/// [`build_full_stage`], stopping with [`IndexError::Cancelled`] once `cancel` is set.
///
/// The kernels of [`dominance`] cannot be stopped inside; the flag is checked as each of their
/// stages starts, and a set flag unwinds out of [`dominance`] (see
/// [`Cancel::unwind_if_cancelled`]), so a cancel waits for at most one kernel stage.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_full_stage_in<'w>(
    g: &GraphInput<'_>,
    opts: &IndexOptions,
    out: &Outputs<'w>,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<FullStage<'w>, IndexError> {
    cancel.check()?;
    let mut clock = Clock {
        times: Vec::new(),
        current: None,
        observe,
    };
    let kernels = catch_cancelled(|| {
        with_threads(opts.front.threads, || -> Result<_, GraphError> {
            let mut stage_obs = |s: DominanceStage| {
                cancel.unwind_if_cancelled();
                if s != DominanceStage::Done {
                    clock.start(s.name());
                }
            };
            let mut dom = dominance(
                g.outbound,
                g.shallow,
                g.roots,
                opts.backing,
                opts.tuning,
                out,
                &DOMINANCE_NAMES,
                &mut stage_obs,
            )?;
            clock.start("summary");
            add_huge_objects(
                g.shallow,
                g.shallow_overflow,
                &dom.idom,
                &dom.dom_pos,
                &mut dom.retained,
            );
            cancel.unwind_if_cancelled();
            let classes = g.classes as usize;
            let class_retained = group_retained(
                &dom.dom_order,
                &dom.dom_pos,
                &dom.idom,
                &dom.subtree,
                &dom.retained,
                classes,
                |v| class_of(g.outbound, v),
            )?;
            Ok((dom, class_retained))
        })
    })?;
    // Where panics abort the kernels cannot be left early; this is the first check after them.
    cancel.check()?;
    let (dom, class_retained) = kernels??;
    let Dominance {
        dfs,
        idom,
        retained,
        subtree,
        dom_pos,
        dom_order,
        in_offsets,
        in_sources,
    } = dom;
    let sums = summarise(g.outbound, g.shallow, g.shallow_overflow, &dom_pos, cancel)?;
    let reachable_histogram = reachable_histogram(g.histogram, &sums.unreachable);
    clock.stop();

    Ok(FullStage {
        reachable: dfs.reached,
        idom,
        retained,
        subtree,
        dom_pos,
        dom_order,
        inbound: Graph {
            offsets: in_offsets,
            targets: in_sources,
        },
        unreachable: sums.unreachable,
        unreachable_objects: sums.unreachable_objects,
        unreachable_bytes: sums.unreachable_bytes,
        reachable_bytes: sums.reachable_bytes,
        reachable_histogram,
        class_retained,
        times: clock.times,
    })
}

/// The class of `v`: its first outbound edge (`NONE` if it has none).
#[inline]
fn class_of(g: Csr<'_>, v: u32) -> u32 {
    adjacency(g.offsets, g.targets, v)
        .first()
        .copied()
        .unwrap_or(NONE)
}

/// All objects per class minus the unreachable ones.
fn reachable_histogram(all: &[[u64; 2]], unreachable: &[UnreachableClass]) -> Vec<[u64; 2]> {
    // One entry per class: a new array, as the graph stage's histogram stays as it is.
    let mut out = all.to_vec();
    for u in unreachable {
        if let Some(e) = out.get_mut(u.class as usize) {
            e[0] = e[0].saturating_sub(u.objects);
            e[1] = e[1].saturating_sub(u.shallow_bytes);
        }
    }
    out
}

/// The kernels saw objects of 4 GiB or more as [`SHALLOW_OVERFLOW`] bytes; adds the rest of
/// their size to their own and all their dominators' retained sizes.
///
/// Each object on the dominator paths of the huge objects is visited once, children before
/// their dominator (largest dominator-tree preorder position first), carrying the sum of the
/// extras below it. Walking each huge object's path alone cost (huge objects) times (tree
/// depth), which a small dump can make huge: an Android `PRIMITIVE_ARRAY_NODATA` record of 18
/// bytes declares an array of up to 32 GiB.
fn add_huge_objects(
    shallow: &[u32],
    overflow: &[(u32, u64)],
    idom: &[u32],
    dom_pos: &[u32],
    retained: &mut [u64],
) {
    /// Extras waiting to be added, by object, and those objects by preorder position.
    #[derive(Default)]
    struct Pending {
        extra: std::collections::HashMap<u32, u64>,
        next: std::collections::BinaryHeap<(u32, u32)>,
    }
    impl Pending {
        fn add(&mut self, v: u32, extra: u64, dom_pos: &[u32]) {
            let Some(&pos) = dom_pos.get(v as usize) else {
                return;
            };
            let e = self.extra.entry(v).or_insert_with(|| {
                self.next.push((pos, v));
                0
            });
            *e += extra;
        }
    }
    let mut p = Pending::default();
    for &(id, size) in overflow {
        if shallow.get(id as usize) != Some(&SHALLOW_OVERFLOW) {
            continue;
        }
        // Unreachable objects have idom NONE and retained 0: leave them alone.
        if idom.get(id as usize).is_none_or(|&d| d == NONE) {
            continue;
        }
        p.add(id, size - u64::from(SHALLOW_OVERFLOW), dom_pos);
    }
    while let Some((_, v)) = p.next.pop() {
        let extra = p.extra.remove(&v).unwrap_or(0);
        if let Some(x) = retained.get_mut(v as usize) {
            *x += extra;
        }
        if let Some(&d) = idom.get(v as usize)
            && d != VIRTUAL_ROOT
            && d != NONE
        {
            p.add(d, extra, dom_pos);
        }
    }
}

struct Summary {
    unreachable: Vec<UnreachableClass>,
    unreachable_objects: u64,
    unreachable_bytes: u64,
    reachable_bytes: u64,
}

/// Reachable bytes and the unreachable objects per class (one sequential pass over ids).
fn summarise(
    outbound: Csr<'_>,
    shallow: &[u32],
    overflow: &[(u32, u64)],
    dom_pos: &[u32],
    cancel: &Cancel,
) -> Result<Summary, IndexError> {
    let mut per_class: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    let (mut unreachable_objects, mut unreachable_bytes, mut reachable_bytes) = (0u64, 0u64, 0u64);
    for (id, &pos) in (0u32..).zip(dom_pos) {
        if id.is_multiple_of(SUMMARY_EVERY) {
            cancel.check()?;
        }
        let size = shallow_size(shallow, overflow, id).unwrap_or(0);
        if pos != NONE {
            reachable_bytes += size;
            continue;
        }
        let class = class_of(outbound, id);
        let e = per_class.entry(class).or_default();
        e.0 += 1;
        e.1 += size;
        unreachable_objects += 1;
        unreachable_bytes += size;
    }
    let mut unreachable: Vec<UnreachableClass> = per_class
        .into_iter()
        .map(|(class, (objects, shallow_bytes))| UnreachableClass {
            class,
            objects,
            shallow_bytes,
        })
        .collect();
    unreachable.sort_by(|a, b| {
        b.shallow_bytes
            .cmp(&a.shallow_bytes)
            .then(a.class.cmp(&b.class))
    });
    Ok(Summary {
        unreachable,
        unreachable_objects,
        unreachable_bytes,
        reachable_bytes,
    })
}

/// Objects between two cancel checks in [`summarise`].
const SUMMARY_EVERY: u32 = 1 << 16;

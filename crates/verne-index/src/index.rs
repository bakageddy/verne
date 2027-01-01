//! The whole indexing pipeline in memory: dump → raw graph ([`build_raw_graph`]) → DFS,
//! dominators, retained sizes and final ids (`verne-graph`) → per-object columns in final ids.
//!
//! Each array is freed as soon as the next stage has consumed it: the raw out-degrees once the
//! offsets exist, the raw shallow sizes once they are permuted, the raw graph once the final
//! outbound graph is written.
//!
//! Final ids are `verne-graph`'s: dominator-tree preorder over the reachable objects, children
//! by retained size descending, so the objects retained by `v` are `v..v + subtree[v]`.
//! Unreachable objects get no final id; they are summarised per class
//! ([`HeapIndex::unreachable`]).

use std::collections::BTreeMap;
use std::time::Instant;

use verne_graph::pipeline::{self, Input, OwnedOffsets, Renumbered};
use verne_graph::{Csr, GraphError, NONE, Tuning};
use verne_store::{Backing, DumpSource, HugePageArray};

use crate::address::AddressIndex;
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::front::{FrontEnd, FrontOptions, build_raw_graph};
use crate::par::{fill_with, with_pool};
use crate::pass1::{HeapLayout, SubRecordCounts};
use crate::pass2::{Pass2Stats, RawGraphParts, SHALLOW_OVERFLOW};
use crate::roots::{GcRootEntry, ThreadLocal};
use crate::scan::Scan;
use crate::walk::Unit;

/// Options for [`build_index`].
#[derive(Debug, Clone, Copy)]
pub struct IndexOptions {
    /// Front-end options. `front.threads` also sizes the kernels' pool (`0` = one per core).
    pub front: FrontOptions,
    /// Backing of the arrays the sequential kernels access at random (see
    /// `verne_graph::pipeline::run`).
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

/// A graph in final ids, in CSR form.
#[derive(Debug)]
pub struct FinalGraph {
    pub offsets: OwnedOffsets,
    /// Concatenated adjacency lists (targets for the outbound graph, sources for the inbound).
    pub targets: HugePageArray<u32>,
}

impl FinalGraph {
    /// The graph as a borrowed CSR.
    pub fn csr(&self) -> Result<Csr<'_>, GraphError> {
        Csr::new(self.offsets.view(), &self.targets)
    }

    /// Number of edges.
    pub fn edge_count(&self) -> u64 {
        self.offsets.num_edges()
    }

    /// The adjacency list of final id `v`.
    pub fn of(&self, v: u32) -> &[u32] {
        self.targets
            .get(self.offsets.view().urange(v))
            .unwrap_or_default()
    }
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

/// Everything the later stages persist, in final ids (`0..objects`).
#[derive(Debug)]
pub struct HeapIndex {
    /// Reachable objects: the number of final ids.
    pub objects: u32,
    /// Per final id: the object's address (0 for the synthetic system class loader).
    pub address: HugePageArray<u64>,
    /// Per final id: class index ([`ClassTable`]); class objects have `java.lang.Class`.
    pub class: HugePageArray<u32>,
    /// Per final id: shallow size in bytes ([`SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: HugePageArray<u32>,
    /// `(final id, size)` of reachable objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    /// Per final id: retained bytes.
    pub retained: HugePageArray<u64>,
    /// Per final id: immediate dominator's final id, or [`NONE`] when it is the virtual root.
    pub dominator: HugePageArray<u32>,
    /// Per final id: number of objects it retains (itself included).
    pub subtree: HugePageArray<u32>,
    /// Outbound references in final ids, each list in field order (the class first).
    pub outbound: FinalGraph,
    /// Inbound references in final ids, each list ascending.
    pub inbound: FinalGraph,
    /// Per raw id ([`AddressIndex::raw_id`]): final id, or [`NONE`] when unreachable.
    pub raw_to_final: HugePageArray<u32>,
    /// Unreachable objects per class, most shallow bytes first.
    pub unreachable: Vec<UnreachableClass>,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    /// Shallow bytes of all reachable objects (= retained size of the virtual root).
    pub reachable_bytes: u64,
    /// GC roots (`object` is a final id), in file order.
    pub roots: Vec<GcRootEntry>,
    /// Thread-scoped roots turned into thread edges (`thread` and `object` are final ids).
    pub thread_locals: Vec<ThreadLocal>,
    /// Raw objects and raw edges (before reachability).
    pub raw_objects: u64,
    pub raw_edges: u64,
    pub classes: ClassTable,
    pub address_index: AddressIndex,
    pub layout: HeapLayout,
    pub counts: SubRecordCounts,
    pub pass2: Pass2Stats,
    /// The units of the heap bodies and their object counts (to find an object in the file).
    pub units: Vec<Unit>,
    pub unit_objects: Vec<u32>,
    /// Front-end workers.
    pub threads: usize,
    /// Wall time per stage, in pipeline order.
    pub times: Vec<StageTime>,
}

impl HeapIndex {
    /// Shallow size of final id `v`.
    pub fn shallow_of(&self, v: u32) -> Option<u64> {
        let s = *self.shallow.get(v as usize)?;
        if s != SHALLOW_OVERFLOW {
            return Some(u64::from(s));
        }
        let i = self
            .shallow_overflow
            .binary_search_by_key(&v, |e| e.0)
            .ok()?;
        self.shallow_overflow.get(i).map(|e| e.1)
    }

    /// Total wall time of all stages.
    pub fn total_seconds(&self) -> f64 {
        self.times.iter().map(|t| t.seconds).sum()
    }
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

/// Runs the whole pipeline on the dump that `scan` describes.
///
/// `observe` is called with each stage's name as it starts (`"front"`, `"prepare"`, the
/// kernel stages of `verne_graph::pipeline::Stage`, `"columns"`, `"addresses"`) and with
/// `"done"` at the end; the same names appear in [`HeapIndex::times`], where the front end is
/// broken down into its own stages.
#[allow(clippy::too_many_lines)] // one straight sequence of stages; splitting it hides the lifetimes
pub fn build_index<S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &IndexOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
) -> Result<HeapIndex, IndexError> {
    let mut clock = Clock {
        times: Vec::new(),
        current: None,
        observe,
    };
    (clock.observe)("front");
    let fe = build_raw_graph(src, scan, &opts.front)?;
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
    let raw_objects = graph.node_count();
    let raw_edges = graph.edge_count();

    clock.start("prepare");
    let RawGraphParts {
        degree,
        targets,
        shallow,
        shallow_overflow,
        stats: pass2_stats,
        ..
    } = graph.into_parts();
    let root_ids: Vec<u32> = roots.entries.iter().map(|r| r.object).collect();
    let input = Input::from_degrees(&degree, targets, shallow, root_ids, opts.backing)?;
    drop(degree);

    let kernel_threads = opts.front.threads;
    let mut mid = with_pool(kernel_threads, || {
        let mut stage_obs = |s: pipeline::Stage| {
            if s != pipeline::Stage::Done {
                clock.start(s.name());
            }
        };
        pipeline::columns(input, opts.backing, opts.tuning, &mut stage_obs)
    })??;

    clock.start("columns");
    let r = mid.dfs.reached;
    let raw_shallow = std::mem::replace(
        &mut mid.shallow,
        HugePageArray::with_backing(0, Backing::Heap),
    );
    let cols = with_pool(kernel_threads, || {
        final_columns(&mut mid, &raw_shallow, &shallow_overflow)
    })??;
    drop(raw_shallow);

    let out = with_pool(kernel_threads, || {
        let mut stage_obs = |s: pipeline::Stage| {
            if s != pipeline::Stage::Done {
                clock.start(s.name());
            }
        };
        mid.finish(&mut stage_obs)
    })??;

    clock.start("addresses");
    let pipeline::Output {
        node_to_final,
        final_to_node,
        dominator,
        retained,
        subtree,
        out_offsets,
        out_targets,
        in_offsets,
        in_sources,
        ..
    } = out;
    let mut address = HugePageArray::<u64>::with_backing(r as usize, Backing::Heap);
    with_pool(kernel_threads, || {
        fill_with(&mut address, |v| {
            final_to_node
                .get(v)
                .and_then(|&raw| index.address(raw))
                .unwrap_or(0)
        });
    })?;
    drop(final_to_node);
    let to_final = |raw: u32| node_to_final.get(raw as usize).copied().unwrap_or(NONE);
    let final_roots = roots
        .entries
        .iter()
        .map(|e| GcRootEntry {
            object: to_final(e.object),
            ..*e
        })
        .collect();
    let final_locals = roots
        .thread_locals
        .iter()
        .map(|t| ThreadLocal {
            thread: to_final(t.thread),
            object: to_final(t.object),
            ..*t
        })
        .collect();
    clock.stop();
    (clock.observe)("done");

    Ok(HeapIndex {
        objects: r,
        address,
        class: cols.class,
        shallow: cols.shallow,
        shallow_overflow: cols.shallow_overflow,
        retained,
        dominator,
        subtree,
        outbound: FinalGraph {
            offsets: out_offsets,
            targets: out_targets,
        },
        inbound: FinalGraph {
            offsets: in_offsets,
            targets: in_sources,
        },
        raw_to_final: node_to_final,
        unreachable: cols.unreachable,
        unreachable_objects: cols.unreachable_objects,
        unreachable_bytes: cols.unreachable_bytes,
        reachable_bytes: cols.reachable_bytes,
        roots: final_roots,
        thread_locals: final_locals,
        raw_objects,
        raw_edges,
        classes,
        address_index: index,
        layout,
        counts,
        pass2: pass2_stats,
        units,
        unit_objects,
        threads,
        times: clock.times,
    })
}

/// Columns derived from the raw graph once final ids exist.
struct Columns {
    class: HugePageArray<u32>,
    shallow: HugePageArray<u32>,
    shallow_overflow: Vec<(u32, u64)>,
    unreachable: Vec<UnreachableClass>,
    unreachable_objects: u64,
    unreachable_bytes: u64,
    reachable_bytes: u64,
}

/// Class and shallow size per final id, the unreachable histogram, and the retained sizes of
/// the dominators of objects of 4 GiB or more (the kernels saw their size as `u32::MAX`).
fn final_columns(
    mid: &mut Renumbered,
    raw_shallow: &[u32],
    raw_overflow: &[(u32, u64)],
) -> Result<Columns, IndexError> {
    let r = mid.dfs.reached as usize;
    let graph = Csr::new(mid.offsets.view(), &mid.targets)?;
    let first_edge = |node: u32| -> u32 { graph.targets_of(node).first().copied().unwrap_or(NONE) };
    let f2n = &mid.final_to_node;

    // Every object's first edge is its class (the class object's raw id = class index).
    let mut class = HugePageArray::<u32>::with_backing(r, Backing::Heap);
    fill_with(&mut class, |v| f2n.get(v).map_or(NONE, |&n| first_edge(n)));
    let mut shallow = HugePageArray::<u32>::with_backing(r, Backing::Heap);
    fill_with(&mut shallow, |v| {
        f2n.get(v)
            .and_then(|&n| raw_shallow.get(n as usize))
            .copied()
            .unwrap_or(0)
    });

    let raw_size = |node: u32| -> u64 {
        let s = raw_shallow.get(node as usize).copied().unwrap_or(0);
        if s != SHALLOW_OVERFLOW {
            return u64::from(s);
        }
        raw_overflow
            .binary_search_by_key(&node, |e| e.0)
            .ok()
            .and_then(|i| raw_overflow.get(i))
            .map_or(u64::from(s), |e| e.1)
    };

    let mut shallow_overflow: Vec<(u32, u64)> = raw_overflow
        .iter()
        .filter_map(|&(node, size)| {
            let f = *mid.node_to_final.get(node as usize)?;
            (f != NONE).then_some((f, size))
        })
        .collect();
    shallow_overflow.sort_unstable();
    for &(f, size) in &shallow_overflow {
        let extra = size - u64::from(SHALLOW_OVERFLOW);
        let mut v = f;
        while let Some(x) = mid.retained.get_mut(v as usize) {
            *x += extra;
            v = mid.dominator.get(v as usize).copied().unwrap_or(NONE);
        }
    }

    let mut per_class: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    let (mut unreachable_objects, mut unreachable_bytes, mut all_bytes) = (0u64, 0u64, 0u64);
    for (node, &f) in (0u32..).zip(mid.node_to_final.iter()) {
        let size = raw_size(node);
        all_bytes += size;
        if f == NONE {
            let e = per_class.entry(first_edge(node)).or_default();
            e.0 += 1;
            e.1 += size;
            unreachable_objects += 1;
            unreachable_bytes += size;
        }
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

    Ok(Columns {
        class,
        shallow,
        shallow_overflow,
        unreachable,
        unreachable_objects,
        unreachable_bytes,
        reachable_bytes: all_bytes - unreachable_bytes,
    })
}

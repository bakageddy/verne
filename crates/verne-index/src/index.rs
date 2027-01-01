//! The whole indexing pipeline in memory: dump → raw graph ([`build_raw_graph`]) → DFS,
//! dominators, retained sizes and the dominator-tree order ([`verne_graph::dominance`]).
//!
//! Object ids are the raw ids of the front end (class objects first, then instances and arrays
//! in file order, then the synthetic system class loader) and never change: the raw outbound
//! graph and shallow sizes are the final ones, and the dominator stage only adds arrays indexed
//! by the same ids. The dominator-tree order is a side permutation (`dom_pos`, `dom_order`):
//! the objects retained by `v` are `dom_order[dom_pos[v]..dom_pos[v] + subtree[v]]`.
//!
//! Every large array exists once. The front end's arrays move into the index; the kernels
//! borrow them; the only array consumed is the out-degree list, freed once the offsets exist.

use std::collections::BTreeMap;
use std::time::Instant;

use verne_graph::dominance::{Dominance, DominanceStage, dominance};
use verne_graph::pipeline::OwnedOffsets;
use verne_graph::{
    Csr, GraphError, NONE, Offsets, Tuning, VIRTUAL_ROOT, base_len, build_offsets, with_threads,
};
use verne_store::{Backing, DumpSource, HugePageArray};

use crate::address::AddressIndex;
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::front::{FrontEnd, FrontOptions, build_raw_graph};
use crate::pass1::{HeapLayout, SubRecordCounts};
use crate::pass2::{ClassHistogram, Pass2Stats, RawGraphParts, SHALLOW_OVERFLOW};
use crate::roots::Roots;
use crate::scan::Scan;
use crate::walk::Unit;

/// Options for [`build_index`].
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

/// A graph over object ids, in CSR form.
#[derive(Debug)]
pub struct Graph {
    pub offsets: OwnedOffsets,
    /// Concatenated adjacency lists (targets for the outbound graph, sources for the inbound).
    pub targets: HugePageArray<u32>,
}

impl Graph {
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
        if id as usize >= self.offsets.num_nodes() {
            return &[];
        }
        self.targets
            .get(self.offsets.view().urange(id))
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

/// Everything the later stages persist. Arrays are indexed by object id (`0..objects`) unless
/// stated.
#[derive(Debug)]
pub struct HeapIndex {
    /// Object ids: every object of the dump, reachable or not, plus the synthetic loader.
    pub objects: u32,
    /// Objects reachable from the GC roots.
    pub reachable: u32,
    /// Outbound references in field order; the first edge of every object is its class.
    pub outbound: Graph,
    /// Shallow size in bytes ([`SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: HugePageArray<u32>,
    /// `(id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    /// Immediate dominator: an object id, [`VIRTUAL_ROOT`] (dominated only by the virtual
    /// root) or [`NONE`] (unreachable).
    pub idom: HugePageArray<u32>,
    /// Retained bytes (0 when unreachable).
    pub retained: HugePageArray<u64>,
    /// Objects retained, itself included (0 when unreachable).
    pub subtree: HugePageArray<u32>,
    /// Position in dominator-tree preorder (children by retained size descending, then id
    /// ascending), [`NONE`] when unreachable.
    pub dom_pos: HugePageArray<u32>,
    /// Per position (`reachable` entries): object id.
    pub dom_order: HugePageArray<u32>,
    /// Inbound references: each list ascending by source, reachable sources only.
    pub inbound: Graph,
    /// Unreachable objects per class, most shallow bytes first.
    pub unreachable: Vec<UnreachableClass>,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    /// Shallow bytes of all reachable objects (= retained size of the virtual root).
    pub reachable_bytes: u64,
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
        let (Some(&pos), Some(&n)) = (self.dom_pos.get(id as usize), self.subtree.get(id as usize))
        else {
            return &[];
        };
        if pos == NONE {
            return &[];
        }
        self.dom_order
            .get(pos as usize..pos as usize + n as usize)
            .unwrap_or_default()
    }

    /// Total wall time of all stages.
    pub fn total_seconds(&self) -> f64 {
        self.times.iter().map(|t| t.seconds).sum()
    }
}

fn shallow_size(shallow: &[u32], overflow: &[(u32, u64)], id: u32) -> Option<u64> {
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

/// Runs the whole pipeline on the dump that `scan` describes.
///
/// `observe` is called with each stage's name as it starts (`"front"`, `"offsets"`, the
/// stages of [`DominanceStage`], `"summary"`) and with `"done"` at the end; the same names
/// appear in [`HeapIndex::times`], where the front end is broken down into its own stages.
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
    let objects = index.len();

    clock.start("offsets");
    let RawGraphParts {
        degree,
        targets,
        shallow,
        shallow_overflow,
        stats: pass2,
        unresolved_by_class,
        histogram,
    } = graph.into_parts();
    // The kernels take the root list as ids; one u32 per root record (thousands, not millions).
    let root_ids: Vec<u32> = roots.entries.iter().map(|r| r.object).collect();

    // One pool for the offsets and every kernel (`0` = one worker per physical core).
    let (outbound, dom) = with_threads(opts.front.threads, || -> Result<_, GraphError> {
        let n = degree.len();
        let mut low = HugePageArray::<u32>::with_backing(n + 1, opts.backing);
        let mut base = vec![0u64; base_len(n)];
        build_offsets(n, |i| degree[i], &mut low, &mut base)?;
        drop(degree);
        let outbound = Graph {
            offsets: Offsets::from_parts(low, base)?,
            targets,
        };
        let mut stage_obs = |s: DominanceStage| {
            if s != DominanceStage::Done {
                clock.start(s.name());
            }
        };
        let dom = dominance(
            outbound.csr()?,
            &shallow,
            &root_ids,
            opts.backing,
            opts.tuning,
            &mut stage_obs,
        )?;
        Ok((outbound, dom))
    })??;
    drop(root_ids);
    let Dominance {
        dfs,
        idom,
        mut retained,
        subtree,
        dom_pos,
        dom_order,
        in_offsets,
        in_sources,
    } = dom;

    clock.start("summary");
    add_huge_objects(&shallow, &shallow_overflow, &idom, &mut retained);
    let sums = summarise(&outbound, &shallow, &shallow_overflow, &dom_pos);
    clock.stop();
    (clock.observe)("done");

    Ok(HeapIndex {
        objects,
        reachable: dfs.reached,
        outbound,
        shallow,
        shallow_overflow,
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

/// The kernels saw objects of 4 GiB or more as [`SHALLOW_OVERFLOW`] bytes; adds the rest of
/// their size to their own and all their dominators' retained sizes.
fn add_huge_objects(shallow: &[u32], overflow: &[(u32, u64)], idom: &[u32], retained: &mut [u64]) {
    for &(id, size) in overflow {
        if shallow.get(id as usize) != Some(&SHALLOW_OVERFLOW) {
            continue;
        }
        let extra = size - u64::from(SHALLOW_OVERFLOW);
        let mut v = id;
        // Unreachable objects have idom NONE and retained 0: leave them alone.
        if idom.get(v as usize).is_none_or(|&d| d == NONE) {
            continue;
        }
        while let Some(x) = retained.get_mut(v as usize) {
            *x += extra;
            match idom.get(v as usize) {
                Some(&d) if d != VIRTUAL_ROOT && d != NONE => v = d,
                _ => break,
            }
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
    outbound: &Graph,
    shallow: &[u32],
    overflow: &[(u32, u64)],
    dom_pos: &[u32],
) -> Summary {
    let mut per_class: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    let (mut unreachable_objects, mut unreachable_bytes, mut reachable_bytes) = (0u64, 0u64, 0u64);
    for (id, &pos) in (0u32..).zip(dom_pos) {
        let size = shallow_size(shallow, overflow, id).unwrap_or(0);
        if pos != NONE {
            reachable_bytes += size;
            continue;
        }
        let class = outbound.of(id).first().copied().unwrap_or(NONE);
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
    Summary {
        unreachable,
        unreachable_objects,
        unreachable_bytes,
        reachable_bytes,
    }
}

//! Stage 2: the raw object graph.
//!
//! Every object's outbound references in raw-id order, as `degree` (out-degree per raw id) and
//! `targets` (all adjacency lists concatenated), plus MAT's shallow size per object. The graph
//! follows MAT's model (`HprofParserHandlerImpl.prepareHeapObject` / `addObject`,
//! `ClassImpl.getReferences`), as the fixture checker `fixtures/check/fixturecheck/Hprof.java`
//! does:
//!
//! - The first edge of every object is its class, so `targets[first edge]` is the class index.
//!   Class objects point at `java.lang.Class`; primitive arrays at their array class, found by
//!   name (`int[]`, ...); the synthetic system class loader at `java.lang.ClassLoader`.
//! - Instances: then every non-null reference field, own class first, then each superclass, in
//!   declaration order (HPROF's field data order). `Reference.referent` is an ordinary edge.
//! - Object arrays: then every non-null element, in index order.
//! - Class objects: then the superclass (if any), the class loader (the synthetic system class
//!   loader when the loader address is 0 or not an object, `beforePass2`), then each non-null
//!   static reference, in declaration order. Constant pool entries are not edges.
//! - Thread objects: then the distinct objects of their thread-scoped roots ([`crate::Roots`]).
//! - References to addresses that are not objects are dropped and counted (see "Unresolved
//!   references" below).
//! - Unlike MAT's index, duplicate targets within one list are kept and lists are in field
//!   order, not address order. Reachability and dominators do not depend on either.
//!
//! Shallow sizes (`HprofParserHandlerImpl`, MAT 1.17 defaults):
//!
//! - instance: [`crate::ClassInfo::instance_shallow`] of its class;
//! - object array: `align(pointer + ref + 4 + length * element, alignment)` where `element` is
//!   the array class's per-instance size (the reference size for array classes);
//! - primitive array: `align(align(pointer + ref + 4, ref) + length * size, alignment)`;
//! - class object: [`crate::ClassInfo::class_shallow`] (static fields only: MAT's
//!   "additional class references" preference is off by default);
//! - synthetic system class loader: the instance size of `java.lang.ClassLoader`.
//!
//! with `pointer` the identifier size, `ref` 4 when compressed references were detected, else
//! the identifier size, and `alignment` MAT's GCD-derived object alignment.
//!
//! # Unresolved references
//!
//! A non-null reference whose address is not an object of the file has no class, size or
//! fields to put in the graph, so it is dropped, as MAT does (`IndexWriter.IntArray1NWriter.log`
//! skips addresses whose `reverse` lookup fails) and as the fixture checker does.
//! [`Pass2Stats`] splits the count by holder (instance field or array element) and by where the
//! address lies (inside or outside the range of object addresses), and
//! [`RawGraph::unresolved_by_class`] names the holding classes; `verne debug graph` prints both.
//!
//! The known case is the JVM's CDS archived heap (JDK 21, measured on the fixture dumps). With
//! G1, Serial, Parallel or Epsilon the JVM maps or loads the archived Java objects of the
//! default CDS archive into the heap. The archive's root array, a `java.lang.Object[]` held by
//! a JNI global root, refers to every archived root object; entries are cleared as the JVM
//! takes them over (class loading, module graph; `-Xlog:cds+heap=debug` logs each "Clearing
//! root"). The heap dumper leaves out the archived objects nobody has taken over yet but writes
//! the root array as it is, so its remaining entries point into the archive region, right after
//! objects that are in the file (that the left-out objects are the ones not taken over is
//! inferred from the log, not read in the dumper's source). On the fixtures that is 670
//! references from that one array, all inside the heap range (G1 with and without compressed
//! oops, Serial, Parallel, Epsilon). ZGC and Shenandoah cannot use the archived heap, and
//! `-XX:ObjectAlignmentInBytes=16` does not match the default archive, so those dumps have
//! none; `-Xshare:off` removes them under G1 too. Dropping these edges loses nothing the file
//! describes: the targets are not in it.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, PoisonError};

use verne_hprof::{BasicType, IdSize, IdSlice};
use verne_store::{Backing, Borrowed, Column, DumpSource, Outputs, Owned, Storage};

use crate::address::AddressIndex;
use crate::cancel::Cancel;
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::locate::CHECKPOINT;
use crate::par::run_units_keep;
use crate::pass1::{HeapLayout, IdMap};
use crate::roots::Roots;
use crate::walk::{Unit, Visitor, Walker};

/// Shallow sizes of `u32::MAX` bytes or more are stored as this value in
/// [`RawGraph::shallow`], with the real size in [`RawGraph::shallow_overflow`].
pub const SHALLOW_OVERFLOW: u32 = u32::MAX;

/// Addresses resolved per batch.
const BATCH: usize = 16 * 1024;
/// A unit's local edge buffer is handed to the sink early, if the sink is ready for it, once it
/// holds this many edges (a unit with a huge object array).
const PARTIAL_FLUSH: usize = 16 << 20;

const RUN_CONTINUE: u32 = u32::MAX;
const RUN_LOCALS: u32 = 1 << 31;

/// Counters from pass 2.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pass2Stats {
    /// Null reference fields of instances.
    pub null_fields: u64,
    /// Null object array elements.
    pub null_elements: u64,
    /// Non-null instance fields and array elements that are not objects of the dump (dropped).
    /// The sum of `unresolved_fields` and `unresolved_elements`, and of
    /// `unresolved_inside_heap` and `unresolved_outside_heap`.
    pub unresolved_refs: u64,
    /// Unresolved references held by instance fields.
    pub unresolved_fields: u64,
    /// Unresolved references held by object array elements.
    pub unresolved_elements: u64,
    /// Unresolved references to an address between the lowest and the highest object address
    /// of the dump: most likely objects the JVM left out of the file (see the module doc).
    pub unresolved_inside_heap: u64,
    /// Unresolved references below the lowest or above the highest object address.
    pub unresolved_outside_heap: u64,
    /// Non-null static references of classes that are not objects (dropped).
    pub unresolved_statics: u64,
    /// Class loader addresses that are not objects (edge to the synthetic loader instead).
    pub unresolved_loaders: u64,
    /// Instances with fewer field bytes than their class hierarchy declares.
    pub short_instances: u64,
    /// Instances with more field bytes than their class hierarchy declares.
    pub long_instances: u64,
    /// Thread-local edges added to thread objects.
    pub thread_local_edges: u64,
    /// Most bytes of finished unit edges held back at once, waiting for an earlier unit.
    pub max_pending_bytes: u64,
    pub bytes_read: u64,
    pub read_calls: u64,
    pub threads: usize,
}

impl Pass2Stats {
    fn merge(&mut self, o: &Self) {
        self.null_fields += o.null_fields;
        self.null_elements += o.null_elements;
        self.unresolved_refs += o.unresolved_refs;
        self.unresolved_fields += o.unresolved_fields;
        self.unresolved_elements += o.unresolved_elements;
        self.unresolved_inside_heap += o.unresolved_inside_heap;
        self.unresolved_outside_heap += o.unresolved_outside_heap;
        self.short_instances += o.short_instances;
        self.long_instances += o.long_instances;
        self.thread_local_edges += o.thread_local_edges;
        self.bytes_read += o.bytes_read;
        self.read_calls += o.read_calls;
    }
}

/// The raw graph in raw-id order.
///
/// The arrays are backed by transparent huge pages where available (`verne_store`), which cuts
/// first-touch page faults about 500-fold; `targets` is allocated for an upper bound of the edge
/// count and only its used prefix is exposed (untouched pages are never resident).
#[derive(Debug)]
pub struct RawGraph<'o> {
    degree: Column<'o, u32>,
    targets: Column<'o, u32>,
    edges: usize,
    shallow: Column<'o, u32>,
    /// File offset of every [`CHECKPOINT`]th instance or array (see [`RawGraph::checkpoints`]).
    checkpoints: Column<'o, u64>,
    /// `(raw id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    pub stats: Pass2Stats,
    /// `(class index, references)`: unresolved references by the class of the object holding
    /// them, most references first (ties by class index).
    pub unresolved_by_class: Vec<(u32, u64)>,
    pub histogram: ClassHistogram,
}

/// Objects and shallow bytes per class, over every object of the graph.
///
/// Indexed by class index. Class objects count as instances of `java.lang.Class` and the
/// synthetic system class loader as one of `java.lang.ClassLoader`, so the instances add up to
/// [`RawGraph::node_count`] and the bytes to the sum of the shallow sizes.
///
/// Pass 2 runs before reachability is known, so these counts include unreachable objects
/// (garbage still in the dump). They are therefore not MAT's class histogram, which counts
/// reachable objects only; they match it on a dump without garbage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassHistogram<S: Storage = Owned> {
    /// `[objects, shallow bytes]` per class index: the merged per-worker arrays, kept as they
    /// are.
    per_class: S::Arr<[u64; 2]>,
}

impl ClassHistogram {
    /// The histogram over a borrowed array.
    pub fn view(&self) -> ClassHistogram<Borrowed<'_>> {
        ClassHistogram {
            per_class: &self.per_class,
        }
    }
}

impl<'a> ClassHistogram<Borrowed<'a>> {
    /// A histogram over a stored `[objects, shallow bytes]` array, one entry per class.
    pub fn from_parts(per_class: &'a [[u64; 2]]) -> Self {
        Self { per_class }
    }
}

impl<S: Storage> ClassHistogram<S> {
    /// `[objects, shallow bytes]` per class index.
    pub fn as_slice(&self) -> &[[u64; 2]] {
        self.per_class.as_ref()
    }

    /// Number of classes (the class table's length).
    pub fn len(&self) -> usize {
        self.per_class.as_ref().len()
    }

    pub fn is_empty(&self) -> bool {
        self.per_class.as_ref().is_empty()
    }

    /// Objects of class `class` (0 for an unknown index).
    pub fn instances(&self, class: u32) -> u64 {
        self.per_class
            .as_ref()
            .get(class as usize)
            .map_or(0, |e| e[0])
    }

    /// Sum of the shallow sizes of class `class`'s objects, in bytes.
    pub fn shallow_bytes(&self, class: u32) -> u64 {
        self.per_class
            .as_ref()
            .get(class as usize)
            .map_or(0, |e| e[1])
    }

    /// `(class index, objects, shallow bytes)` for every class, in class index order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u64, u64)> + '_ {
        (0u32..)
            .zip(self.per_class.as_ref())
            .map(|(c, e)| (c, e[0], e[1]))
    }

    /// Classes with at least one object.
    pub fn classes_with_instances(&self) -> usize {
        self.per_class.as_ref().iter().filter(|e| e[0] > 0).count()
    }

    /// The `n` classes with the most shallow bytes (then the most instances, then the lowest
    /// class index), skipping classes without instances.
    pub fn top_by_shallow(&self, n: usize) -> Vec<u32> {
        let mut classes: Vec<u32> = self
            .iter()
            .filter(|&(_, k, _)| k > 0)
            .map(|(c, ..)| c)
            .collect();
        let key = |c: u32| (self.shallow_bytes(c), self.instances(c));
        classes.sort_unstable_by(|&a, &b| key(b).cmp(&key(a)).then(a.cmp(&b)));
        classes.truncate(n);
        classes
    }

    pub fn total_instances(&self) -> u64 {
        self.per_class.as_ref().iter().map(|e| e[0]).sum()
    }

    pub fn total_shallow_bytes(&self) -> u64 {
        self.per_class.as_ref().iter().map(|e| e[1]).sum()
    }
}

impl<'o> RawGraph<'o> {
    /// Out-degree per raw id.
    pub fn degree(&self) -> &[u32] {
        &self.degree
    }

    /// All adjacency lists, concatenated in raw-id order. The first entry of each list is the
    /// object's class index.
    pub fn targets(&self) -> &[u32] {
        self.targets.get(..self.edges).unwrap_or_default()
    }

    /// Shallow size in bytes per raw id ([`SHALLOW_OVERFLOW`] → see `shallow_overflow`).
    pub fn shallow(&self) -> &[u32] {
        &self.shallow
    }

    /// File offset of the sub-record of instance or array number `k * CHECKPOINT` (numbered
    /// from 0 in raw-id order, class objects not counted), for every `k`.
    pub fn checkpoints(&self) -> &[u64] {
        &self.checkpoints
    }

    pub fn node_count(&self) -> u64 {
        u64::try_from(self.degree.len()).unwrap_or(u64::MAX)
    }

    pub fn edge_count(&self) -> u64 {
        u64::try_from(self.edges).unwrap_or(u64::MAX)
    }

    /// Shallow size of raw id `id`.
    pub fn shallow_of(&self, id: u32) -> Option<u64> {
        let s = *self.shallow.get(usize::try_from(id).ok()?)?;
        if s != SHALLOW_OVERFLOW {
            return Some(u64::from(s));
        }
        let i = self
            .shallow_overflow
            .binary_search_by_key(&id, |e| e.0)
            .ok()?;
        self.shallow_overflow.get(i).map(|e| e.1)
    }

    /// Start offset of each adjacency list (`degree.len() + 1` entries, last = edge count).
    pub fn offsets(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.degree.len() + 1);
        let mut acc = 0u64;
        out.push(0);
        for &d in self.degree.iter() {
            acc += u64::from(d);
            out.push(acc);
        }
        out
    }

    /// Takes the graph apart without copying: out-degrees, targets (exactly the used edges),
    /// shallow sizes, the shallow-size overflow list and the counters.
    pub fn into_parts(self) -> RawGraphParts<'o> {
        let Self {
            degree,
            mut targets,
            edges,
            shallow,
            checkpoints,
            shallow_overflow,
            stats,
            unresolved_by_class,
            histogram,
        } = self;
        targets.truncate(edges);
        RawGraphParts {
            degree,
            targets,
            shallow,
            checkpoints,
            shallow_overflow,
            stats,
            unresolved_by_class,
            histogram,
        }
    }

    /// Adjacency list of raw id `id` (computes offsets by scanning: for tests and tools).
    pub fn outbound_slow(&self, id: u32) -> &[u32] {
        let i = id as usize;
        let start: usize = self
            .degree
            .get(..i)
            .unwrap_or_default()
            .iter()
            .map(|&d| d as usize)
            .sum();
        let d = self.degree.get(i).copied().unwrap_or(0) as usize;
        self.targets().get(start..start + d).unwrap_or_default()
    }
}

/// The pieces of a [`RawGraph`], from [`RawGraph::into_parts`].
#[derive(Debug)]
pub struct RawGraphParts<'o> {
    /// Out-degree per raw id (scratch: in RAM or a scratch file, see [`Pass2Outputs`]).
    pub degree: Column<'o, u32>,
    /// All adjacency lists concatenated, exactly the edge count long.
    pub targets: Column<'o, u32>,
    /// Shallow size per raw id ([`SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: Column<'o, u32>,
    /// See [`RawGraph::checkpoints`].
    pub checkpoints: Column<'o, u64>,
    /// `(raw id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: Vec<(u32, u64)>,
    pub stats: Pass2Stats,
    /// See [`RawGraph::unresolved_by_class`].
    pub unresolved_by_class: Vec<(u32, u64)>,
    /// See [`RawGraph::histogram`].
    pub histogram: ClassHistogram,
}

/// Per-class data the hot loop reads.
#[derive(Debug, Clone, Copy)]
struct ClassHot {
    ref_start: u32,
    ref_len: u32,
    /// Instance shallow size, or element size for object arrays.
    size: u32,
    field_bytes: u32,
}

/// Unresolved references by class index. A map, not a list: a dump can have any number of
/// classes holding unresolved references, and a list searched per run was quadratic in them.
type ByClass = IdMap<u64>;

/// Adds `n` to `class`'s count.
fn add_count(counts: &mut ByClass, class: u32, n: u64) {
    *counts.entry(u64::from(class)).or_insert(0) += n;
}

struct Ctx<'a> {
    index: &'a AddressIndex,
    hot: Vec<ClassHot>,
    ref_offsets: &'a [u32],
    prim_class: [u32; 9],
    id_size: IdSize,
    pointer: u64,
    refs: u64,
    align: u64,
    roots: &'a Roots,
    classes: &'a ClassTable,
    /// Lowest and highest object address (`(1, 0)` when there are none).
    heap_range: (u64, u64),
}

const fn align_up(n: u64, to: u64) -> u64 {
    let r = n % to;
    if r == 0 { n } else { n + to - r }
}

impl Ctx<'_> {
    fn prim_shallow(&self, ty: BasicType, length: u32) -> u64 {
        let elem = u64::from(ty.size(IdSize::U4));
        align_up(
            align_up(self.pointer + self.refs + 4, self.refs) + u64::from(length) * elem,
            self.align,
        )
    }

    fn array_shallow(&self, elem: u32, length: u32) -> u64 {
        align_up(
            self.pointer + self.refs + 4 + u64::from(length) * u64::from(elem),
            self.align,
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct Run {
    local: u32,
    start: u32,
    /// Class index (the object's first edge), [`RUN_CONTINUE`], or [`RUN_LOCALS`] | thread slot.
    kind: u32,
}

/// Reusable per-worker buffers.
#[derive(Debug, Default)]
struct Scratch {
    addrs: Vec<u64>,
    runs: Vec<Run>,
    resolved: Vec<u32>,
    out: Vec<u32>,
}

/// Hands unit edge buffers to the final array in unit order.
///
/// Units finish out of order; their edges wait in `pending` until every earlier unit is in.
/// Under load one worker can be descheduled while the others run far ahead, so `pending` is
/// bounded: a worker whose unit would push it past [`Pass2Options::pending_limit`] waits (holding its own
/// buffer) until the units before it are in. The worker holding the lowest unit never waits, so
/// progress is guaranteed; an error in any unit releases all waiters ([`Sink::abort`]).
struct Sink<'o> {
    state: Mutex<SinkState<'o>>,
    advanced: Condvar,
    limit: usize,
}

struct SinkState<'o> {
    next: usize,
    pending: BTreeMap<usize, Vec<u32>>,
    targets: Column<'o, u32>,
    len: usize,
    spare: Vec<Vec<u32>>,
    overflowed: bool,
    aborted: bool,
    pending_bytes: usize,
    max_pending_bytes: usize,
}

impl SinkState<'_> {
    fn append(&mut self, b: &[u32]) {
        let end = self.len + b.len();
        if let Some(dst) = self.targets.get_mut(self.len..end) {
            dst.copy_from_slice(b);
            self.len = end;
        } else {
            self.overflowed = true;
        }
    }

    fn recycle(&mut self, mut b: Vec<u32>) {
        if self.spare.len() < 64 && b.capacity() <= PARTIAL_FLUSH * 2 {
            b.clear();
            self.spare.push(b);
        }
    }
}

impl<'o> Sink<'o> {
    fn lock(&self) -> std::sync::MutexGuard<'_, SinkState<'o>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends unit `unit`'s final edges (or holds them until the units before it are in) and
    /// returns an empty buffer for the next unit.
    fn finish(&self, unit: usize, buf: Vec<u32>) -> Vec<u32> {
        let mut s = self.lock();
        let bytes = buf.capacity() * 4;
        while unit != s.next && !s.aborted && s.pending_bytes + bytes > self.limit {
            s = self
                .advanced
                .wait(s)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if s.aborted {
            return Vec::new();
        }
        if unit == s.next {
            s.append(&buf);
            s.next += 1;
            s.recycle(buf);
            while let Some(b) = {
                let n = s.next;
                s.pending.remove(&n)
            } {
                s.pending_bytes -= b.capacity() * 4;
                s.append(&b);
                s.next += 1;
                s.recycle(b);
            }
            self.advanced.notify_all();
        } else {
            s.pending_bytes += bytes;
            s.max_pending_bytes = s.max_pending_bytes.max(s.pending_bytes);
            s.pending.insert(unit, buf);
        }
        s.spare.pop().unwrap_or_default()
    }

    /// Releases every waiting worker: a unit failed, so the edges will not be used.
    fn abort(&self) {
        self.lock().aborted = true;
        self.advanced.notify_all();
    }

    /// Appends part of unit `unit`'s edges now if every unit before it is in.
    fn try_partial(&self, unit: usize, buf: &mut Vec<u32>) {
        let mut s = self.lock();
        if s.next == unit {
            s.append(buf);
            buf.clear();
            // No waiter depends on a partial flush: `next` does not change.
        }
    }
}

struct P2<'c, 'w, 'o> {
    ctx: &'c Ctx<'c>,
    sink: &'c Sink<'o>,
    unit: usize,
    s: &'w mut Scratch,
    /// This worker's `[objects, shallow bytes]` per class (merged after the pass).
    hist: &'w mut [[u64; 2]],
    degree: &'w mut [u32],
    shallow: &'w mut [u32],
    /// The unit's share of the checkpoints: those of objects `ordinal0..` of the unit, the
    /// first being checkpoint `first_checkpoint`.
    checkpoints: &'w mut [u64],
    ordinal0: u64,
    first_checkpoint: u64,
    overflow: Vec<(u32, u64)>,
    base_raw: u32,
    next: usize,
    open: Option<u32>,
    thread_cursor: usize,
    next_thread: u32,
    last_class_id: u64,
    last_class: u32,
    /// Class of the last object whose run [`P2::flush`] finished: the owner of a
    /// [`RUN_CONTINUE`] run.
    flushed_class: u32,
    unresolved_by_class: ByClass,
    stats: Pass2Stats,
}

impl P2<'_, '_, '_> {
    fn set_next_thread(&mut self) {
        self.next_thread = self
            .ctx
            .roots
            .thread_ids
            .get(self.thread_cursor)
            .copied()
            .unwrap_or(u32::MAX);
    }

    /// Closes the open object: a thread object gets its locals after its own edges.
    #[inline]
    fn end_object(&mut self) {
        let Some(local) = self.open.take() else {
            return;
        };
        let raw = self.base_raw + local;
        if raw < self.next_thread {
            return;
        }
        while self.next_thread < raw {
            self.thread_cursor += 1;
            self.set_next_thread();
        }
        if raw == self.next_thread {
            let slot = u32::try_from(self.thread_cursor).unwrap_or(0);
            self.s.runs.push(Run {
                local,
                start: u32::try_from(self.s.addrs.len()).unwrap_or(u32::MAX),
                kind: RUN_LOCALS | slot,
            });
            self.thread_cursor += 1;
            self.set_next_thread();
        }
    }

    /// Starts the next object of the unit.
    #[inline]
    fn begin(&mut self, class: u32, shallow: u64) -> Result<(), IndexError> {
        self.end_object();
        if self.s.addrs.len() >= BATCH {
            self.flush();
        }
        let local = self.next;
        self.next += 1;
        let Some(slot) = self.shallow.get_mut(local) else {
            return Err(IndexError::DumpChanged);
        };
        let local = u32::try_from(local).map_err(|_| IndexError::TooManyObjects)?;
        if let Some(h) = self.hist.get_mut(class as usize) {
            h[0] += 1;
            h[1] += shallow;
        }
        if let Ok(s) = u32::try_from(shallow)
            && s != SHALLOW_OVERFLOW
        {
            *slot = s;
        } else {
            *slot = SHALLOW_OVERFLOW;
            self.overflow.push((self.base_raw + local, shallow));
        }
        self.s.runs.push(Run {
            local,
            start: u32::try_from(self.s.addrs.len()).unwrap_or(u32::MAX),
            kind: class,
        });
        self.open = Some(local);
        Ok(())
    }

    #[inline]
    fn class_of(&mut self, class_id: u64) -> Result<u32, IndexError> {
        if class_id == self.last_class_id && self.last_class != u32::MAX {
            return Ok(self.last_class);
        }
        let c = self
            .ctx
            .index
            .class_index(class_id)
            .ok_or(IndexError::Internal("class missing from class table"))?;
        self.last_class_id = class_id;
        self.last_class = c;
        Ok(c)
    }

    #[inline]
    fn hot(&self, class: u32) -> ClassHot {
        self.ctx
            .hot
            .get(class as usize)
            .copied()
            .unwrap_or(ClassHot {
                ref_start: 0,
                ref_len: 0,
                size: 0,
                field_bytes: 0,
            })
    }

    /// Resolves the pending addresses and appends the finished runs to the unit's edges.
    fn flush(&mut self) {
        let index = self.ctx.index;
        let s = &mut *self.s;
        let n = s.addrs.len();
        s.resolved.resize(n, 0);
        let missing = index.resolve(&s.addrs, &mut s.resolved);
        self.stats.unresolved_refs += missing as u64;
        s.out.reserve(n + s.runs.len());
        let runs = s.runs.len();
        for k in 0..runs {
            let Some(run) = s.runs.get(k).copied() else {
                break;
            };
            let end = s.runs.get(k + 1).map_or(n, |r| r.start as usize);
            let mut d = 0u32;
            if run.kind == RUN_CONTINUE {
            } else if run.kind & RUN_LOCALS != 0 {
                let locals = self.ctx.roots.locals_at((run.kind & !RUN_LOCALS) as usize);
                s.out.extend_from_slice(locals);
                d += u32::try_from(locals.len()).unwrap_or(0);
                self.stats.thread_local_edges += u64::from(d);
            } else {
                s.out.push(run.kind);
                d += 1;
            }
            if run.kind & RUN_LOCALS == 0 && run.kind != RUN_CONTINUE {
                self.flushed_class = run.kind;
            }
            let rs = s.resolved.get(run.start as usize..end).unwrap_or_default();
            let kept = if missing == 0 {
                s.out.extend_from_slice(rs);
                rs.len()
            } else {
                let before = s.out.len();
                s.out.extend(rs.iter().copied().filter(|&r| r != u32::MAX));
                let kept = s.out.len() - before;
                if kept < rs.len() {
                    let addrs = s.addrs.get(run.start as usize..end).unwrap_or_default();
                    Self::count_unresolved(
                        self.ctx,
                        self.flushed_class,
                        rs,
                        addrs,
                        &mut self.stats,
                        &mut self.unresolved_by_class,
                    );
                }
                kept
            };
            d += u32::try_from(kept).unwrap_or(u32::MAX);
            if let Some(x) = self.degree.get_mut(run.local as usize) {
                *x += d;
            }
        }
        s.runs.clear();
        s.addrs.clear();
        if s.out.len() >= PARTIAL_FLUSH {
            self.sink.try_partial(self.unit, &mut s.out);
        }
    }

    /// Breaks down the unresolved references of one run (slow path: only runs that have some).
    #[cold]
    fn count_unresolved(
        ctx: &Ctx<'_>,
        class: u32,
        resolved: &[u32],
        addrs: &[u64],
        stats: &mut Pass2Stats,
        by_class: &mut ByClass,
    ) {
        let (lo, hi) = ctx.heap_range;
        let mut n = 0u64;
        for (&r, &a) in resolved.iter().zip(addrs) {
            if r != u32::MAX {
                continue;
            }
            n += 1;
            if (lo..=hi).contains(&a) {
                stats.unresolved_inside_heap += 1;
            } else {
                stats.unresolved_outside_heap += 1;
            }
        }
        if ctx.classes.get(class).is_some_and(|c| c.is_array) {
            stats.unresolved_elements += n;
        } else {
            stats.unresolved_fields += n;
        }
        add_count(by_class, class, n);
    }

    fn finish(&mut self) -> Result<(), IndexError> {
        self.end_object();
        self.flush();
        if self.next != self.degree.len() {
            return Err(IndexError::DumpChanged);
        }
        Ok(())
    }
}

impl Visitor for P2<'_, '_, '_> {
    #[inline]
    fn object_at(&mut self, offset: u64, _record: Option<&[u8]>) {
        // `next` is the unit-local number of the object about to be visited.
        let ordinal = self.ordinal0 + self.next as u64;
        if ordinal.is_multiple_of(CHECKPOINT)
            && let Some(slot) = usize::try_from(ordinal / CHECKPOINT - self.first_checkpoint)
                .ok()
                .and_then(|k| self.checkpoints.get_mut(k))
        {
            *slot = offset;
        }
    }

    fn class_dump(&mut self, _cd: &verne_hprof::ClassDump<'_>) -> Result<(), IndexError> {
        Ok(())
    }

    fn root(&mut self, _root: &verne_hprof::GcRoot) {}

    #[inline]
    fn instance(
        &mut self,
        _object_id: u64,
        class_id: u64,
        fields: &[u8],
        declared_len: u32,
    ) -> Result<(), IndexError> {
        let class = self.class_of(class_id)?;
        let h = self.hot(class);
        self.begin(class, u64::from(h.size))?;
        if declared_len < h.field_bytes {
            self.stats.short_instances += 1;
        } else if declared_len > h.field_bytes {
            self.stats.long_instances += 1;
        }
        let offs = self
            .ctx
            .ref_offsets
            .get(h.ref_start as usize..(h.ref_start + h.ref_len) as usize)
            .unwrap_or_default();
        let addrs = &mut self.s.addrs;
        match self.ctx.id_size {
            IdSize::U8 => {
                for &o in offs {
                    let Some(b) = fields.get(o as usize..).and_then(<[u8]>::first_chunk::<8>)
                    else {
                        break;
                    };
                    let a = u64::from_be_bytes(*b);
                    if a == 0 {
                        self.stats.null_fields += 1;
                    } else {
                        addrs.push(a);
                    }
                }
            }
            IdSize::U4 => {
                for &o in offs {
                    let Some(b) = fields.get(o as usize..).and_then(<[u8]>::first_chunk::<4>)
                    else {
                        break;
                    };
                    let a = u64::from(u32::from_be_bytes(*b));
                    if a == 0 {
                        self.stats.null_fields += 1;
                    } else {
                        addrs.push(a);
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn object_array(
        &mut self,
        _array_id: u64,
        class_id: u64,
        length: u32,
    ) -> Result<(), IndexError> {
        let class = self.class_of(class_id)?;
        let h = self.hot(class);
        let size = self.ctx.array_shallow(h.size, length);
        self.begin(class, size)
    }

    #[inline]
    fn object_array_elements(&mut self, elements: IdSlice<'_>) -> Result<(), IndexError> {
        let mut rest = elements;
        loop {
            let room = BATCH.saturating_sub(self.s.addrs.len()).max(1);
            let take = rest.len().min(room);
            let id = self.ctx.id_size.bytes_usize();
            let (now, later) = rest
                .as_bytes()
                .split_at_checked(take * id)
                .unwrap_or((rest.as_bytes(), &[]));
            let before = self.s.addrs.len();
            self.s.addrs.extend(
                IdSlice::new(now, self.ctx.id_size)
                    .iter()
                    .filter(|&a| a != 0),
            );
            self.stats.null_elements += (take - (self.s.addrs.len() - before)) as u64;
            rest = IdSlice::new(later, self.ctx.id_size);
            if rest.is_empty() {
                return Ok(());
            }
            // Mid-array: resolve what we have and continue the same object in a new run.
            self.flush();
            if let Some(local) = self.open {
                self.s.runs.push(Run {
                    local,
                    start: 0,
                    kind: RUN_CONTINUE,
                });
            }
        }
    }

    #[inline]
    fn primitive_array(
        &mut self,
        _array_id: u64,
        element_type: BasicType,
        length: u32,
    ) -> Result<(), IndexError> {
        let class = self
            .ctx
            .prim_class
            .get(element_type.index())
            .copied()
            .unwrap_or(u32::MAX);
        if class == u32::MAX {
            return Err(IndexError::Internal("primitive array class missing"));
        }
        let size = self.ctx.prim_shallow(element_type, length);
        self.begin(class, size)
    }
}

/// Inputs of pass 2 that come from earlier stages.
#[derive(Debug, Clone, Copy)]
pub struct Pass2Input<'a> {
    pub units: &'a [Unit],
    /// Instances and arrays per unit (from pass 1).
    pub unit_objects: &'a [u32],
    pub layout: &'a HeapLayout,
    pub classes: &'a ClassTable,
    pub index: &'a AddressIndex,
    pub roots: &'a Roots,
    /// Capacity to reserve for `targets` (an upper bound avoids reallocation; untouched
    /// capacity costs address space, not memory).
    pub edge_capacity: u64,
}

/// Options for [`pass2`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pass2Options {
    pub threads: usize,
    pub window: u64,
    /// Bytes of finished edges that may wait for an earlier, slower unit before workers pause
    /// (memory against speed when cores are contended; see [`DEFAULT_PENDING_LIMIT`]).
    pub pending_limit: u64,
}

/// Where pass 2 puts the arrays it keeps: shallow sizes and edge targets, by name. The
/// out-degrees are scratch, not part of the index: they go where [`Outputs::scratch`] says,
/// in RAM or in a scratch file of the index folder.
#[derive(Debug, Clone, Copy)]
pub struct Pass2Outputs<'a, 'o> {
    pub out: &'a Outputs<'o>,
    pub shallow: &'static str,
    pub targets: &'static str,
    /// The checkpoints ([`RawGraph::checkpoints`]).
    pub checkpoints: &'static str,
}

impl Pass2Outputs<'_, '_> {
    /// Everything in RAM.
    pub const RAM: Pass2Outputs<'static, 'static> = Pass2Outputs {
        out: &Outputs::RAM,
        shallow: "shallow",
        targets: "targets",
        checkpoints: "checkpoints",
    };
}

/// Default [`Pass2Options::pending_limit`]. On an idle machine far less is ever pending; under
/// heavy contention (load 15 on 16 cores) an unbounded sink held 100-150 MB on the 2.7 GB dump.
pub const DEFAULT_PENDING_LIMIT: u64 = 64 << 20;

/// Outbound edges of class objects, in class index order, appended to `targets`.
fn class_edges(
    classes: &ClassTable,
    index: &AddressIndex,
    degree: &mut [u32],
    shallow: &mut [u32],
    targets: &mut Vec<u32>,
    stats: &mut Pass2Stats,
) {
    let system = index.system_loader();
    for (i, c) in classes.classes.iter().enumerate() {
        let before = targets.len();
        targets.push(classes.java_lang_class);
        if c.super_address != 0
            && let Some(s) = c.super_index
        {
            targets.push(s);
        }
        let loader = if c.loader_address == 0 {
            system
        } else if let Some(l) = index.raw_id(c.loader_address) {
            l
        } else {
            stats.unresolved_loaders += 1;
            system
        };
        targets.push(loader);
        for st in &c.statics {
            if st.ty != BasicType::Object || st.value == 0 {
                continue;
            }
            match index.raw_id(st.value) {
                Some(t) => targets.push(t),
                None => stats.unresolved_statics += 1,
            }
        }
        if let Some(d) = degree.get_mut(i) {
            *d = u32::try_from(targets.len() - before).unwrap_or(u32::MAX);
        }
        if let Some(s) = shallow.get_mut(i) {
            *s = c.class_shallow;
        }
    }
}

/// Stage 2 over all units.
pub fn pass2<'o, S: DumpSource + ?Sized>(
    src: &S,
    input: &Pass2Input<'_>,
    opts: &Pass2Options,
    out: &Pass2Outputs<'_, 'o>,
) -> Result<RawGraph<'o>, IndexError> {
    pass2_in(src, input, opts, out, &Cancel::new())
}

/// [`pass2`], stopping with [`IndexError::Cancelled`] once `cancel` is set (checked before
/// every unit; a cancel releases the workers waiting on the edge sink like a failed unit).
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub(crate) fn pass2_in<'o, S: DumpSource + ?Sized>(
    src: &S,
    input: &Pass2Input<'_>,
    opts: &Pass2Options,
    out: &Pass2Outputs<'_, 'o>,
    cancel: &Cancel,
) -> Result<RawGraph<'o>, IndexError> {
    let classes = input.classes;
    let index = input.index;
    let l = input.layout;
    // The layouts are read where the class table keeps them; only the few per-class numbers
    // the hot loop needs are gathered into one array (16 bytes per class).
    let hot = classes
        .classes
        .iter()
        .map(|c| ClassHot {
            ref_start: c.ref_start,
            ref_len: c.ref_len,
            size: c.instance_shallow,
            field_bytes: c.field_bytes,
        })
        .collect();
    let mut prim_class = [u32::MAX; 9];
    for ty in BasicType::PRIMITIVES {
        if let (Some(slot), Some(c)) = (
            prim_class.get_mut(ty.index()),
            classes.primitive_array_class(ty),
        ) {
            *slot = c;
        }
    }
    let ctx = Ctx {
        index,
        hot,
        ref_offsets: &classes.ref_offsets,
        prim_class,
        id_size: l.id_size,
        pointer: u64::from(l.pointer_size),
        refs: u64::from(l.ref_size),
        align: u64::from(l.object_alignment),
        roots: input.roots,
        classes,
        heap_range: index.address_range().unwrap_or((1, 0)),
    };

    let n = usize::try_from(index.len()).map_err(|_| IndexError::TooManyObjects)?;
    let class_count = classes.len();
    let mut degree = out
        .out
        .scratch()
        .array::<u32>("degree", n, Backing::HugePages)?;
    let mut shallow = out.out.array::<u32>(out.shallow, n, Backing::HugePages)?;
    let non_class: u64 = input.unit_objects.iter().map(|&c| u64::from(c)).sum();
    let checkpoint_len =
        usize::try_from(non_class.div_ceil(CHECKPOINT)).map_err(|_| IndexError::TooManyObjects)?;
    let mut checkpoints = out
        .out
        .array::<u64>(out.checkpoints, checkpoint_len, Backing::Heap)?;
    let cap = usize::try_from(input.edge_capacity).map_err(|_| IndexError::TooManyObjects)?;
    let mut targets = out.out.array::<u32>(out.targets, cap, Backing::HugePages)?;
    let mut class_targets = Vec::new();
    let mut stats = Pass2Stats::default();
    let (class_degree, rest_degree) = degree.split_at_mut(class_count);
    let (class_shallow, rest_shallow) = shallow.split_at_mut(class_count);
    class_edges(
        classes,
        index,
        class_degree,
        class_shallow,
        &mut class_targets,
        &mut stats,
    );
    let first = targets
        .get_mut(..class_targets.len())
        .ok_or(IndexError::Internal("edge capacity too small"))?;
    first.copy_from_slice(&class_targets);
    let class_edge_count = class_targets.len();
    drop(class_targets);

    // One pair of slices per unit, taken by whichever worker processes it.
    let mut slots = Vec::with_capacity(input.units.len());
    let mut d_rest = rest_degree;
    let mut s_rest = rest_shallow;
    let mut c_rest: &mut [u64] = &mut checkpoints;
    let mut base = u32::try_from(class_count).map_err(|_| IndexError::TooManyObjects)?;
    let mut ordinal = 0u64;
    for &count in input.unit_objects {
        let k = count as usize;
        if k > d_rest.len() {
            return Err(IndexError::DumpChanged);
        }
        let (d, dr) = d_rest.split_at_mut(k);
        let (s, sr) = s_rest.split_at_mut(k);
        d_rest = dr;
        s_rest = sr;
        // Checkpoints of the objects `ordinal..ordinal + count`.
        let first = ordinal.div_ceil(CHECKPOINT);
        let end = (ordinal + u64::from(count)).div_ceil(CHECKPOINT);
        let (c, cr) = usize::try_from(end - first)
            .ok()
            .and_then(|n| c_rest.split_at_mut_checked(n))
            .ok_or(IndexError::Internal("checkpoint slots"))?;
        c_rest = cr;
        slots.push(Mutex::new(Some((base, d, s, c, ordinal, first))));
        base += count;
        ordinal += u64::from(count);
    }
    // The synthetic system class loader is what remains: one entry.
    let (Some(sys_d), Some(sys_s)) = (d_rest.first_mut(), s_rest.first_mut()) else {
        return Err(IndexError::Internal("no slot for the system class loader"));
    };

    let sink = Sink {
        state: Mutex::new(SinkState {
            next: 0,
            pending: BTreeMap::new(),
            targets,
            len: class_edge_count,
            spare: Vec::new(),
            overflowed: false,
            aborted: false,
            pending_bytes: 0,
            max_pending_bytes: 0,
        }),
        advanced: Condvar::new(),
        limit: usize::try_from(opts.pending_limit).unwrap_or(usize::MAX),
    };
    let overflow = Mutex::new(Vec::new());
    let unresolved_by_class = Mutex::new(ByClass::default());
    let unit_stats = Mutex::new(Pass2Stats::default());
    let pass2_unit =
        |walker: &mut Walker, scratch: &mut Scratch, hist: &mut Vec<[u64; 2]>, i: usize| {
            let unit = input.units.get(i).ok_or(IndexError::Internal("unit"))?;
            let (base_raw, d, s, c, ordinal0, first_checkpoint) = slots
                .get(i)
                .and_then(|m| m.lock().unwrap_or_else(PoisonError::into_inner).take())
                .ok_or(IndexError::Internal("unit slot taken"))?;
            let thread_cursor = ctx.roots.thread_ids.partition_point(|&t| t < base_raw);
            let mut v = P2 {
                ctx: &ctx,
                sink: &sink,
                unit: i,
                s: scratch,
                hist,
                degree: d,
                shallow: s,
                checkpoints: c,
                ordinal0,
                first_checkpoint,
                overflow: Vec::new(),
                base_raw,
                next: 0,
                open: None,
                thread_cursor,
                next_thread: u32::MAX,
                last_class_id: 0,
                last_class: u32::MAX,
                flushed_class: u32::MAX,
                unresolved_by_class: ByClass::default(),
                stats: Pass2Stats::default(),
            };
            v.set_next_thread();
            let (r0, c0) = (walker.bytes_read, walker.read_calls);
            walker.walk(src, ctx.id_size, unit.start, unit.end, &mut v)?;
            v.finish()?;
            v.stats.bytes_read = walker.bytes_read - r0;
            v.stats.read_calls = walker.read_calls - c0;
            let out = std::mem::take(&mut v.s.out);
            let st = v.stats;
            let of = std::mem::take(&mut v.overflow);
            let ub = std::mem::take(&mut v.unresolved_by_class);
            v.s.out = sink.finish(i, out);
            Ok((st, of, ub))
        };
    let workers = run_units_keep(
        opts.threads,
        input.units.len(),
        || {
            (
                Walker::new(opts.window),
                Scratch::default(),
                vec![[0u64; 2]; class_count],
            )
        },
        |(walker, scratch, hist), i| {
            let r = cancel
                .check()
                .and_then(|()| pass2_unit(walker, scratch, hist, i));
            if r.is_err() {
                sink.abort();
            }
            r
        },
        |_, (st, of, ub)| {
            unit_stats
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .merge(&st);
            if !of.is_empty() {
                overflow
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend(of);
            }
            if !ub.is_empty() {
                let mut all = unresolved_by_class
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for (c, n) in ub {
                    *all.entry(c).or_insert(0) += n;
                }
            }
            Ok(())
        },
    )?;
    let done = sink
        .state
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    if done.next != input.units.len() || !done.pending.is_empty() {
        return Err(IndexError::Internal("units missing from the edge sink"));
    }
    stats.max_pending_bytes = u64::try_from(done.max_pending_bytes).unwrap_or(u64::MAX);
    let mut targets = done.targets;
    let mut edges = done.len;
    // Synthetic system class loader: its only edge is its class.
    match targets.get_mut(edges) {
        Some(slot) if !done.overflowed => *slot = classes.java_lang_class_loader,
        _ => return Err(IndexError::Internal("edge capacity too small")),
    }
    edges += 1;
    *sys_d = 1;
    *sys_s = classes
        .get(classes.java_lang_class_loader)
        .map_or(0, |c| c.instance_shallow);

    let threads = workers.len();
    // The first worker's array becomes the result; the others are added into it.
    let mut per_worker = workers.into_iter().map(|(_, _, h)| h);
    let mut hist = per_worker
        .next()
        .unwrap_or_else(|| vec![[0u64; 2]; class_count]);
    for h in per_worker {
        for (a, b) in hist.iter_mut().zip(&h) {
            a[0] += b[0];
            a[1] += b[1];
        }
    }
    if let Some(h) = hist.get_mut(classes.java_lang_class as usize) {
        h[0] += class_count as u64;
        h[1] += classes
            .classes
            .iter()
            .map(|c| u64::from(c.class_shallow))
            .sum::<u64>();
    }
    if let Some(h) = hist.get_mut(classes.java_lang_class_loader as usize) {
        h[0] += 1;
        h[1] += u64::from(*sys_s);
    }

    let us = unit_stats
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    stats.merge(&us);
    stats.threads = threads;
    let mut shallow_overflow = overflow
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    shallow_overflow.sort_unstable();
    let mut unresolved_by_class: Vec<(u32, u64)> = unresolved_by_class
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .into_iter()
        .map(|(c, n)| (u32::try_from(c).unwrap_or(u32::MAX), n))
        .collect();
    unresolved_by_class.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(RawGraph {
        degree,
        targets,
        edges,
        shallow,
        checkpoints,
        shallow_overflow,
        stats,
        unresolved_by_class,
        histogram: ClassHistogram { per_class: hist },
    })
}

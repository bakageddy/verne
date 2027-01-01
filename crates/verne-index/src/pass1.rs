//! Stage 1: walk every unit once and collect what pass 2 needs before it can resolve
//! references: the set of object addresses (as bitmap fragments, never as a list), class dumps,
//! GC roots, per-unit object counts, and the heap layout facts MAT derives in its first pass
//! (compressed references, object alignment).

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Mutex, PoisonError};

use verne_hprof::{BasicType, ClassDump, FieldDecl, GcRoot, GcRootKind, IdSize, IdSlice, Value};
use verne_store::DumpSource;

use crate::address::{AddressBitmap, ChunkPool, FragmentBuilder};
use crate::cancel::Cancel;
use crate::error::IndexError;
use crate::par::run_units;
use crate::walk::{DEFAULT_WINDOW, Unit, Visitor, Walker};

pub(crate) const GC_ROOT_KINDS: usize = GcRootKind::ALL.len();
const BASIC_TYPES: usize = BasicType::ALL.len();
/// Slots of the per-unit cache of recently seen instance class ids.
const CLASS_CACHE: usize = 256;

/// An empty class cache. Every id is a valid class id, so no single value can mark an empty
/// slot; slot `s` starts with an id that hashes to slot `s + 1`, which no lookup in `s` matches.
fn empty_class_cache() -> [u64; CLASS_CACHE] {
    std::array::from_fn(|s| (((s + 1) % CLASS_CACHE) as u64) << 3)
}

/// Options for [`pass1`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pass1Options {
    /// Worker threads. `0` means one per physical core. Ignored without the `parallel` feature.
    pub threads: usize,
    /// Read window per worker.
    pub window: u64,
    /// Units are cut at a sub-record boundary about every this many bytes for the later passes
    /// (see [`Pass1::units`]).
    pub fine_unit: u64,
}

/// Default [`Pass1Options::fine_unit`]. Segments vary from kilobytes to many megabytes; pass 2
/// hands its output over in unit order, so one long unit holds back everything after it.
pub const DEFAULT_FINE_UNIT: u64 = 1 << 20;

impl Default for Pass1Options {
    fn default() -> Self {
        Self {
            threads: 0,
            window: DEFAULT_WINDOW,
            fine_unit: DEFAULT_FINE_UNIT,
        }
    }
}

/// Counts per sub-record kind and payload totals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubRecordCounts {
    pub sub_records: u64,
    pub instances: u64,
    pub object_arrays: u64,
    /// Primitive arrays, Android arrays without data included.
    pub primitive_arrays: u64,
    pub class_dumps: u64,
    /// GC root sub-records by kind, indexed by [`GcRootKind::index`].
    pub gc_roots: [u64; GC_ROOT_KINDS],
    /// Sum of declared instance field byte lengths.
    pub instance_field_bytes: u64,
    pub object_array_elements: u64,
    /// Primitive array elements by element type, indexed by [`BasicType::index`].
    pub primitive_array_elements: [u64; BASIC_TYPES],
}

impl SubRecordCounts {
    /// Instances, object arrays, primitive arrays and class dumps.
    pub fn objects(&self) -> u64 {
        self.non_class_objects().saturating_add(self.class_dumps)
    }

    /// Instances and arrays.
    pub fn non_class_objects(&self) -> u64 {
        self.instances
            .saturating_add(self.object_arrays)
            .saturating_add(self.primitive_arrays)
    }

    pub fn gc_roots_total(&self) -> u64 {
        self.gc_roots.iter().fold(0, |a, &b| a.saturating_add(b))
    }

    pub fn gc_roots_of(&self, kind: GcRootKind) -> u64 {
        self.gc_roots.get(kind.index()).copied().unwrap_or(0)
    }

    pub fn primitive_elements_of(&self, ty: BasicType) -> u64 {
        self.primitive_array_elements
            .get(ty.index())
            .copied()
            .unwrap_or(0)
    }

    fn merge(&mut self, o: &Self) {
        fn add(a: &mut u64, b: u64) {
            *a = a.saturating_add(b);
        }
        add(&mut self.sub_records, o.sub_records);
        add(&mut self.instances, o.instances);
        add(&mut self.object_arrays, o.object_arrays);
        add(&mut self.primitive_arrays, o.primitive_arrays);
        add(&mut self.class_dumps, o.class_dumps);
        for (a, b) in self.gc_roots.iter_mut().zip(o.gc_roots) {
            add(a, b);
        }
        add(&mut self.instance_field_bytes, o.instance_field_bytes);
        add(&mut self.object_array_elements, o.object_array_elements);
        for (a, b) in self
            .primitive_array_elements
            .iter_mut()
            .zip(o.primitive_array_elements)
        {
            add(a, b);
        }
    }
}

/// A static field value of a class dump. `value` holds the raw bits: the object id for
/// references, the zero-extended big-endian value otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticValue {
    pub name_id: u64,
    pub ty: BasicType,
    pub value: u64,
}

/// What pass 1 keeps of each `CLASS_DUMP`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDumpRecord {
    pub class_id: u64,
    pub super_class_id: u64,
    pub class_loader_id: u64,
    pub signers_id: u64,
    pub protection_domain_id: u64,
    /// Instance size as the JVM declares it.
    pub instance_size: u32,
    /// Declared instance fields of this class only, in declaration order.
    pub fields: Box<[FieldDecl]>,
    pub statics: Box<[StaticValue]>,
}

/// A GC root sub-record, unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawRoot {
    pub kind: GcRootKind,
    pub object_id: u64,
    pub thread_serial: Option<u32>,
    /// Frame number (Java frame, JNI local) or stack depth (Android JNI monitor).
    pub frame: Option<u32>,
}

/// Heap layout facts, derived as MAT does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeapLayout {
    pub id_size: IdSize,
    /// Size of an object header pointer: the identifier size (MAT's `pointerSize`).
    pub pointer_size: u32,
    /// Size of a reference field in the heap: 4 with compressed references, else the
    /// identifier size (MAT's `refSize`).
    pub ref_size: u32,
    /// Whether compressed references were detected (only possible with 8-byte identifiers).
    pub compressed_refs: bool,
    /// Object alignment: GCD of address differences, clamped to 8..=256 (MAT's `objectAlign`).
    pub object_alignment: u32,
    /// Raw GCD of the differences between object addresses (0 with fewer than two objects).
    pub address_gcd: u64,
    pub min_address: Option<u64>,
    pub max_address: Option<u64>,
    /// Whether instance and array addresses strictly ascend in file order across the dump.
    pub non_class_ascending: bool,
    /// Granule of the address bitmap in bytes (8 unless addresses are less aligned).
    pub granule: u64,
}

/// Output of [`pass1`].
#[derive(Debug)]
pub struct Pass1 {
    /// The input units, cut further at sub-record boundaries about every
    /// [`Pass1Options::fine_unit`] bytes. Later passes walk these.
    pub units: Vec<Unit>,
    /// Instances and arrays per unit.
    pub unit_objects: Vec<u32>,
    pub counts: SubRecordCounts,
    /// Class dumps in file order.
    pub class_dumps: Vec<ClassDumpRecord>,
    /// GC roots in file order.
    pub roots: Vec<RawRoot>,
    /// The addresses of all instances and arrays.
    pub bitmap: AddressBitmap,
    pub layout: HeapLayout,
    /// Distinct class ids of instances, first-seen order.
    pub instance_classes: Vec<u64>,
    /// Distinct class ids of object arrays, first-seen order.
    pub array_classes: Vec<u64>,
    /// Which primitive array element types occur, indexed by [`BasicType::index`].
    pub primitive_types: [bool; BASIC_TYPES],
    pub threads: usize,
    pub bytes_read: u64,
    pub read_calls: u64,
}

/// A minimal multiplicative hasher for `u64` keys (class ids), much cheaper than `SipHash`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (n ^ (n >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

pub(crate) type IdMap<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;
pub(crate) type IdSet = HashSet<u64, BuildHasherDefault<IdHasher>>;

/// GCD of address differences against a fixed reference address.
///
/// The GCD of the differences between consecutive sorted addresses equals the GCD of the
/// differences to any one of them, so the order of visits does not matter.
#[derive(Debug, Clone, Copy, Default)]
struct Gcd {
    reference: Option<u64>,
    g: u64,
}

const fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

impl Gcd {
    #[inline]
    fn add(&mut self, a: u64) {
        let Some(r) = self.reference else {
            self.reference = Some(a);
            return;
        };
        // 1 divides everything. (Stopping at 8 or below, where the clamped alignment is fixed,
        // would leave `address_gcd` depending on the visiting order, so on the unit cuts.)
        if self.g == 1 {
            return;
        }
        let d = a.abs_diff(r);
        let divides = if self.g.is_power_of_two() {
            d & (self.g - 1) == 0
        } else {
            self.g != 0 && d % self.g == 0
        };
        if !divides {
            self.g = gcd(self.g, d);
        }
    }

    fn merge(&mut self, o: Self) {
        let Some(r) = o.reference else { return };
        self.add(r);
        if o.g != 0 && self.g != 1 {
            self.g = gcd(self.g, o.g);
        }
    }
}

/// MAT's compressed-reference probe: an object array that starts inside the span the previous
/// object array (in file order) would cover with 8-byte references.
#[derive(Debug, Clone, Copy, Default)]
struct CompressedProbe {
    found: bool,
    first_array: Option<u64>,
    prev_start: u64,
    prev_end: u64,
}

impl CompressedProbe {
    #[inline]
    fn object_array(&mut self, addr: u64, length: u32) {
        if !self.found && addr > self.prev_start && addr < self.prev_end {
            self.found = true;
        }
        self.first_array.get_or_insert(addr);
        self.prev_start = addr;
        self.prev_end = addr.saturating_add(16 + u64::from(length) * 8);
    }
}

/// Per-unit result, merged in unit order.
#[derive(Debug, Default)]
struct UnitResult {
    counts: SubRecordCounts,
    classes: Vec<ClassDumpRecord>,
    roots: Vec<RawRoot>,
    non_class: u32,
    gcd: Gcd,
    or_bits: u64,
    min: u64,
    max: u64,
    first_non_class: Option<u64>,
    last_non_class: Option<u64>,
    non_class_sorted: bool,
    compressed: CompressedProbe,
    /// Distinct instance class ids, first-seen order.
    instance_classes: Vec<u64>,
    array_classes: Vec<u64>,
    primitive_types: [bool; BASIC_TYPES],
    duplicates: u64,
    /// `(offset, non-class objects before it)` of the unit's split points.
    splits: Vec<(u64, u32)>,
    bytes_read: u64,
    read_calls: u64,
}

struct P1Visitor<'b> {
    id8: bool,
    r: UnitResult,
    frag: FragmentBuilder<'b>,
    /// Direct-mapped cache of instance class ids already recorded in `inst`.
    class_cache: [u64; CLASS_CACHE],
    inst: IdSet,
    inst_order: Vec<u64>,
    prev_array_class: Option<u64>,
    arrays: IdSet,
    array_order: Vec<u64>,
}

impl<'b> P1Visitor<'b> {
    fn new(shift: u32, id_size: IdSize, pool: &'b ChunkPool) -> Self {
        Self {
            id8: id_size == IdSize::U8,
            r: UnitResult::default(),
            frag: FragmentBuilder::in_pool(shift, pool),
            class_cache: empty_class_cache(),
            inst: IdSet::default(),
            inst_order: Vec::new(),
            prev_array_class: None,
            arrays: IdSet::default(),
            array_order: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.r = UnitResult {
            min: u64::MAX,
            non_class_sorted: true,
            ..UnitResult::default()
        };
        self.class_cache = empty_class_cache();
        self.prev_array_class = None;
        self.inst.clear();
        self.inst_order.clear();
        self.arrays.clear();
        self.array_order.clear();
    }

    #[inline]
    fn note_address(&mut self, addr: u64) {
        self.r.or_bits |= addr;
        self.r.min = self.r.min.min(addr);
        self.r.max = self.r.max.max(addr);
        self.r.gcd.add(addr);
    }

    #[inline]
    fn note_non_class(&mut self, addr: u64) {
        self.note_address(addr);
        self.frag.insert(addr);
        if self.r.last_non_class.is_some_and(|p| p >= addr) {
            self.r.non_class_sorted = false;
        }
        self.r.first_non_class.get_or_insert(addr);
        self.r.last_non_class = Some(addr);
        self.r.non_class = self.r.non_class.saturating_add(1);
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn note_instance_class(&mut self, class_id: u64) {
        // Truncation is the hash.
        let slot = ((class_id >> 3) as usize) & (CLASS_CACHE - 1);
        if let Some(c) = self.class_cache.get_mut(slot)
            && *c != class_id
        {
            *c = class_id;
            if self.inst.insert(class_id) {
                self.inst_order.push(class_id);
            }
        }
    }

    fn finish(&mut self) -> UnitResult {
        self.r.instance_classes = std::mem::take(&mut self.inst_order);
        // First-seen order, as documented: sorting here would make the merged order, and so
        // the placeholder classes' indices and names, depend on where the units are cut.
        self.r.array_classes = std::mem::take(&mut self.array_order);
        self.r.duplicates = self.frag.duplicates;
        self.frag.duplicates = 0;
        std::mem::take(&mut self.r)
    }
}

fn static_bits(v: Value) -> u64 {
    match v {
        Value::Object(id) => id,
        Value::Boolean(b) => u64::from(b),
        Value::Char(c) => u64::from(c),
        Value::Float(f) => u64::from(f.to_bits()),
        Value::Double(d) => d.to_bits(),
        Value::Byte(b) => u64::from(b.cast_unsigned()),
        Value::Short(s) => u64::from(s.cast_unsigned()),
        Value::Int(i) => u64::from(i.cast_unsigned()),
        Value::Long(l) => l.cast_unsigned(),
    }
}

impl Visitor for P1Visitor<'_> {
    fn split_point(&mut self, offset: u64) {
        self.r.splits.push((offset, self.r.non_class));
    }

    fn class_dump(&mut self, cd: &ClassDump<'_>) -> Result<(), IndexError> {
        let c = &mut self.r.counts;
        c.sub_records += 1;
        c.class_dumps += 1;
        self.note_address(cd.class_id);
        self.r.classes.push(ClassDumpRecord {
            class_id: cd.class_id,
            super_class_id: cd.super_class_id,
            class_loader_id: cd.class_loader_id,
            signers_id: cd.signers_id,
            protection_domain_id: cd.protection_domain_id,
            instance_size: cd.instance_size,
            fields: cd.instance_fields().collect(),
            statics: cd
                .static_fields()
                .map(|s| StaticValue {
                    name_id: s.name_id,
                    ty: s.value.basic_type(),
                    value: static_bits(s.value),
                })
                .collect(),
        });
        Ok(())
    }

    fn root(&mut self, root: &GcRoot) {
        let c = &mut self.r.counts;
        c.sub_records += 1;
        if let Some(n) = c.gc_roots.get_mut(root.kind.index()) {
            *n += 1;
        }
        self.r.roots.push(RawRoot {
            kind: root.kind,
            object_id: root.object_id,
            thread_serial: root.thread_serial,
            frame: root.frame,
        });
    }

    #[inline]
    fn instance(
        &mut self,
        object_id: u64,
        class_id: u64,
        _fields: &[u8],
        declared_len: u32,
    ) -> Result<(), IndexError> {
        let c = &mut self.r.counts;
        c.sub_records += 1;
        c.instances += 1;
        c.instance_field_bytes += u64::from(declared_len);
        self.note_non_class(object_id);
        self.note_instance_class(class_id);
        Ok(())
    }

    #[inline]
    fn object_array(
        &mut self,
        array_id: u64,
        class_id: u64,
        length: u32,
    ) -> Result<(), IndexError> {
        let c = &mut self.r.counts;
        c.sub_records += 1;
        c.object_arrays += 1;
        c.object_array_elements += u64::from(length);
        self.note_non_class(array_id);
        if self.id8 {
            self.r.compressed.object_array(array_id, length);
        }
        if self.prev_array_class != Some(class_id) {
            if self.arrays.insert(class_id) {
                self.array_order.push(class_id);
            }
            self.prev_array_class = Some(class_id);
        }
        Ok(())
    }

    #[inline]
    fn object_array_elements(&mut self, _elements: IdSlice<'_>) -> Result<(), IndexError> {
        Ok(())
    }

    #[inline]
    fn primitive_array(
        &mut self,
        array_id: u64,
        element_type: BasicType,
        length: u32,
    ) -> Result<(), IndexError> {
        let c = &mut self.r.counts;
        c.sub_records += 1;
        c.primitive_arrays += 1;
        let i = element_type.index();
        if let Some(e) = c.primitive_array_elements.get_mut(i) {
            *e += u64::from(length);
        }
        if let Some(t) = self.r.primitive_types.get_mut(i) {
            *t = true;
        }
        self.note_non_class(array_id);
        Ok(())
    }
}

/// Stage 1 over all units.
pub fn pass1<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    units: Vec<Unit>,
    opts: &Pass1Options,
) -> Result<Pass1, IndexError> {
    pass1_in(src, id_size, units, opts, &Cancel::new())
}

/// [`pass1`], stopping with [`IndexError::Cancelled`] once `cancel` is set (checked before
/// every unit).
pub(crate) fn pass1_in<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    units: Vec<Unit>,
    opts: &Pass1Options,
    cancel: &Cancel,
) -> Result<Pass1, IndexError> {
    // Every HotSpot heap address is 8-byte aligned. If a dump has less aligned addresses, the
    // walk is repeated with a finer bitmap granule.
    let first = pass1_with_shift(src, id_size, units, opts, 3, cancel)?;
    let low_bits = first.1 & 7;
    if low_bits == 0 {
        return first.0;
    }
    let shift = low_bits.trailing_zeros();
    let units = match first.0 {
        Ok(p) => p.units,
        Err(_) => first.2,
    };
    cancel.check()?;
    pass1_with_shift(src, id_size, units, opts, shift, cancel)?.0
}

type ShiftAttempt = (Result<Pass1, IndexError>, u64, Vec<Unit>);

#[allow(clippy::too_many_lines)]
fn pass1_with_shift<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    units: Vec<Unit>,
    opts: &Pass1Options,
    shift: u32,
    cancel: &Cancel,
) -> Result<ShiftAttempt, IndexError> {
    let pool = ChunkPool::new(crate::limits::size_cap(src.len()), shift);
    let slots: Vec<Mutex<Option<UnitResult>>> = units.iter().map(|_| Mutex::new(None)).collect();
    let threads = run_units(
        opts.threads,
        units.len(),
        || {
            (
                Walker::with_splits(opts.window, opts.fine_unit),
                P1Visitor::new(shift, id_size, &pool),
            )
        },
        |(walker, v), i| {
            cancel.check()?;
            let Some(u) = units.get(i) else {
                return Err(IndexError::Internal("unit index out of range"));
            };
            v.reset();
            let (r0, c0) = (walker.bytes_read, walker.read_calls);
            walker.walk(src, id_size, u.start, u.end, v)?;
            if v.frag.over_cap {
                return Err(pool.error());
            }
            let mut r = v.finish();
            r.bytes_read = walker.bytes_read - r0;
            r.read_calls = walker.read_calls - c0;
            Ok((r, v.frag.take()))
        },
        |i, (r, fragments)| {
            pool.add(fragments);
            if let Some(slot) = slots.get(i) {
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(r);
            }
            Ok(())
        },
    )?;

    let mut counts = SubRecordCounts::default();
    let mut class_dumps = Vec::new();
    let mut roots = Vec::new();
    let mut fine_units = Vec::with_capacity(units.len());
    let mut unit_objects = Vec::with_capacity(units.len());
    let mut gcd = Gcd::default();
    let mut or_bits = 0u64;
    let (mut min, mut max) = (u64::MAX, 0u64);
    let mut ascending = true;
    let mut prev_non_class: Option<u64> = None;
    let mut probe = CompressedProbe::default();
    let mut inst_seen = IdSet::default();
    let mut instance_classes = Vec::new();
    let mut array_seen = IdSet::default();
    let mut array_classes = Vec::new();
    let mut primitive_types = [false; BASIC_TYPES];
    let mut duplicates = 0u64;
    let (mut bytes_read, mut read_calls) = (0u64, 0u64);
    for (unit, slot) in units.iter().zip(slots) {
        let r = slot
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .ok_or(IndexError::Internal("unit result missing"))?;
        counts.merge(&r.counts);
        class_dumps.extend(r.classes);
        roots.extend(r.roots);
        let (mut start, mut before) = (unit.start, 0u32);
        for &(at, objects) in &r.splits {
            fine_units.push(Unit {
                segment: unit.segment,
                start,
                end: at,
            });
            unit_objects.push(objects - before);
            (start, before) = (at, objects);
        }
        fine_units.push(Unit {
            segment: unit.segment,
            start,
            end: unit.end,
        });
        unit_objects.push(r.non_class - before);
        gcd.merge(r.gcd);
        or_bits |= r.or_bits;
        if r.min <= r.max {
            min = min.min(r.min);
            max = max.max(r.max);
        }
        if !r.non_class_sorted
            || prev_non_class.is_some_and(|p| r.first_non_class.is_some_and(|f| f <= p))
        {
            ascending = false;
        }
        if r.last_non_class.is_some() {
            prev_non_class = r.last_non_class;
        }
        // Continue MAT's sequential probe across the unit boundary.
        if let Some(a) = r.compressed.first_array {
            if !probe.found && a > probe.prev_start && a < probe.prev_end {
                probe.found = true;
            }
            probe.prev_start = r.compressed.prev_start;
            probe.prev_end = r.compressed.prev_end;
        }
        probe.found |= r.compressed.found;
        for c in r.instance_classes {
            if inst_seen.insert(c) {
                instance_classes.push(c);
            }
        }
        for c in r.array_classes {
            if array_seen.insert(c) {
                array_classes.push(c);
            }
        }
        for (a, b) in primitive_types.iter_mut().zip(r.primitive_types) {
            *a |= b;
        }
        duplicates += r.duplicates;
        bytes_read += r.bytes_read;
        read_calls += r.read_calls;
    }
    let granule_mask = (1u64 << shift) - 1;
    if or_bits & granule_mask != 0 {
        // Addresses below the granule: the caller repeats with a finer one.
        return Ok((
            Err(IndexError::Internal("granule too coarse")),
            or_bits,
            units,
        ));
    }
    let merger = pool.into_merger();
    duplicates += merger.duplicates;
    if duplicates > 0 {
        return Err(IndexError::DuplicateAddresses { count: duplicates });
    }
    let bitmap = AddressBitmap::build(merger, shift)?;
    if u64::from(bitmap.len()) != counts.non_class_objects() {
        return Err(IndexError::Internal(
            "bitmap count differs from object count",
        ));
    }
    let pointer_size = u32::try_from(id_size.bytes()).unwrap_or(8);
    let compressed_refs = id_size == IdSize::U8 && probe.found;
    let object_alignment = u32::try_from(gcd.g.clamp(8, 256)).unwrap_or(8);
    let layout = HeapLayout {
        id_size,
        pointer_size,
        ref_size: if compressed_refs { 4 } else { pointer_size },
        compressed_refs,
        object_alignment,
        address_gcd: gcd.g,
        min_address: (min <= max).then_some(min),
        max_address: (min <= max).then_some(max),
        non_class_ascending: ascending,
        granule: 1 << shift,
    };
    Ok((
        Ok(Pass1 {
            units: fine_units,
            unit_objects,
            counts,
            class_dumps,
            roots,
            bitmap,
            layout,
            instance_classes,
            array_classes,
            primitive_types,
            threads,
            bytes_read,
            read_calls,
        }),
        or_bits,
        Vec::new(),
    ))
}

/// Field byte length of the last instance (in file order) of each class in `classes`.
///
/// MAT sizes a placeholder class from it (`reportInstanceWithClass`); only needed when some
/// instances have a class without a `CLASS_DUMP`, so it is a separate walk.
pub(crate) fn last_instance_sizes<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    units: &[Unit],
    classes: &IdSet,
    threads: usize,
    window: u64,
    cancel: &Cancel,
) -> Result<IdMap<u32>, IndexError> {
    struct V<'a> {
        classes: &'a IdSet,
        last: IdMap<u32>,
    }
    impl Visitor for V<'_> {
        fn class_dump(&mut self, _cd: &ClassDump<'_>) -> Result<(), IndexError> {
            Ok(())
        }
        fn root(&mut self, _root: &GcRoot) {}
        fn instance(&mut self, _id: u64, c: u64, _f: &[u8], n: u32) -> Result<(), IndexError> {
            if self.classes.contains(&c) {
                self.last.insert(c, n);
            }
            Ok(())
        }
        fn object_array(&mut self, _id: u64, _c: u64, _n: u32) -> Result<(), IndexError> {
            Ok(())
        }
        fn object_array_elements(&mut self, _e: IdSlice<'_>) -> Result<(), IndexError> {
            Ok(())
        }
        fn primitive_array(&mut self, _id: u64, _t: BasicType, _n: u32) -> Result<(), IndexError> {
            Ok(())
        }
    }
    let slots: Vec<Mutex<Option<IdMap<u32>>>> = units.iter().map(|_| Mutex::new(None)).collect();
    run_units(
        threads,
        units.len(),
        || Walker::new(window),
        |walker, i| {
            cancel.check()?;
            let u = units.get(i).ok_or(IndexError::Internal("unit"))?;
            let mut v = V {
                classes,
                last: IdMap::default(),
            };
            walker.walk(src, id_size, u.start, u.end, &mut v)?;
            Ok(v.last)
        },
        |i, last| {
            if let Some(slot) = slots.get(i) {
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(last);
            }
            Ok(())
        },
    )?;
    let mut out = IdMap::default();
    for slot in slots {
        if let Some(m) = slot.into_inner().unwrap_or_else(PoisonError::into_inner) {
            out.extend(m);
        }
    }
    Ok(out)
}

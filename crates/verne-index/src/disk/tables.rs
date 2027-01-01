//! The small structured data of each stage, one blob per stage (see `codec` for the
//! encoding): everything that is not a large array.
//!
//! Decoding builds the pipeline's own types (`ClassTable`, `Roots`, ...), so every query has
//! one code path for built and opened indexes. That is a copy of a few megabytes at most (the
//! class table and its field declarations; 2.4 MB on a 2.7 GB dump), made once per process
//! and only when asked for; strings are borrowed where the types allow.

use verne_hprof::{
    BasicType, FieldDecl, GcRootKind, Header, IdSize, LoadClass, StackFrame, StartThread, Version,
};

use super::codec::{Dec, Enc};
use crate::address::AddressIndex;
use crate::classes::{ClassInfo, ClassTable};
use crate::error::IndexError;
use crate::index::{FullStage, GraphStage, UnreachableClass};
use crate::pass1::{GC_ROOT_KINDS, HeapLayout, StaticValue, SubRecordCounts};
use crate::pass2::Pass2Stats;
use crate::roots::{GcRootEntry, Roots, ThreadLocal};
use crate::scan::{Scan, StackTraces, TraceEntry};
use crate::walk::Unit;

const GRAPH_KIND: u32 = 1;
const FULL_KIND: u32 = 2;
/// Version of both blobs' layouts. Bump on any change.
pub(crate) const TABLES_VERSION: u32 = 1;

/// The graph stage's small tables, decoded.
#[derive(Debug)]
pub struct Tables {
    pub header: Header,
    pub objects: u32,
    pub layout: HeapLayout,
    pub counts: SubRecordCounts,
    pub pass2: Pass2Stats,
    pub classes: ClassTable,
    pub roots: Roots,
    pub units: Vec<Unit>,
    pub unit_objects: Vec<u32>,
    pub unresolved_by_class: Vec<(u32, u64)>,
    pub shallow_overflow: Vec<(u32, u64)>,
    /// `LOAD_CLASS`, `STACK_FRAME`, `STACK_TRACE` and `START_THREAD` records of the dump.
    pub load_classes: Vec<LoadClass>,
    pub frames: Vec<StackFrame>,
    pub traces: StackTraces,
    pub threads: Vec<StartThread>,
    /// Scalars of the stored address index and string table.
    pub(crate) address: AddressScalars,
    pub(crate) string_duplicates: u64,
    /// Front-end workers used to build the stage.
    pub workers: u32,
}

/// What the stored address index needs besides its arrays.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AddressScalars {
    pub(crate) shift: u32,
    pub(crate) len: u32,
    pub(crate) dir_min_key: u64,
    pub(crate) class_zero: Option<u32>,
}

/// The full stage's small tables, decoded.
#[derive(Debug)]
pub struct FullTables {
    pub reachable: u32,
    pub reachable_bytes: u64,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    pub unreachable: Vec<UnreachableClass>,
}

fn version_code(v: Version) -> u8 {
    match v {
        Version::V1_0_1 => 1,
        Version::V1_0_2 => 2,
        Version::V1_0_3 => 3,
    }
}

fn bad(what: &'static str) -> IndexError {
    IndexError::BadIndex(what)
}

fn id_size_of(n: u32) -> Result<IdSize, IndexError> {
    IdSize::from_u32(n).ok_or_else(|| bad("identifier size"))
}

fn basic_type(code: u8) -> Result<BasicType, IndexError> {
    BasicType::from_u8(code).ok_or_else(|| bad("field type"))
}

fn root_kind(tag: u8) -> Result<GcRootKind, IndexError> {
    GcRootKind::from_tag(tag).ok_or_else(|| bad("root kind"))
}

fn usize_of(v: u64) -> Result<usize, IndexError> {
    usize::try_from(v).map_err(|_| bad("length"))
}

/// Encodes the graph stage's tables.
pub(crate) fn encode_graph(g: &GraphStage<'_>, scan: &Scan) -> Vec<u8> {
    let mut e = Enc::new(GRAPH_KIND, TABLES_VERSION);
    let h = &scan.header;
    e.u8(version_code(h.version));
    e.u32(u32::try_from(h.id_size.bytes()).unwrap_or(8));
    e.u64(h.timestamp_ms);
    e.u32(g.objects);
    encode_layout(&mut e, &g.layout);
    encode_counts(&mut e, &g.counts);
    encode_pass2(&mut e, &g.pass2);
    encode_classes(&mut e, &g.classes);
    encode_roots(&mut e, &g.roots);
    e.len(g.units.len());
    for u in &g.units {
        e.u64(u.segment as u64);
        e.u64(u.start);
        e.u64(u.end);
    }
    e.u32s(&g.unit_objects);
    encode_pairs(&mut e, &g.unresolved_by_class);
    encode_pairs(&mut e, &g.shallow_overflow);
    e.len(scan.classes.len());
    for c in &scan.classes {
        e.u32(c.class_serial);
        e.u64(c.class_id);
        e.u32(c.stack_trace_serial);
        e.u64(c.name_id);
    }
    e.len(scan.frames.len());
    for f in &scan.frames {
        e.u64(f.frame_id);
        e.u64(f.method_name_id);
        e.u64(f.method_signature_id);
        e.u64(f.source_file_id);
        e.u32(f.class_serial);
        e.i32(f.line);
    }
    e.u64s(&scan.traces.frame_ids);
    e.len(scan.traces.traces.len());
    for t in &scan.traces.traces {
        e.u32(t.serial);
        e.u32(t.thread_serial);
        e.u64(t.start as u64);
        e.u64(t.len as u64);
    }
    e.len(scan.threads.len());
    for t in &scan.threads {
        e.u32(t.thread_serial);
        e.u64(t.thread_id);
        e.u32(t.stack_trace_serial);
        e.u64(t.name_id);
        e.u64(t.group_name_id);
        e.u64(t.parent_group_name_id);
    }
    encode_address(&mut e, &g.address_index);
    e.u64(scan.strings.duplicates());
    e.u32(u32::try_from(g.threads).unwrap_or(u32::MAX));
    e.finish()
}

/// Decodes what [`encode_graph`] wrote.
#[allow(clippy::too_many_lines)] // one field after another, in the order they were written
pub(crate) fn decode_graph(data: &[u8]) -> Result<Tables, IndexError> {
    let mut d = Dec::new(data, GRAPH_KIND, TABLES_VERSION)?;
    let version = match d.u8()? {
        1 => Version::V1_0_1,
        2 => Version::V1_0_2,
        3 => Version::V1_0_3,
        _ => return Err(bad("format version")),
    };
    let header = Header {
        version,
        id_size: id_size_of(d.u32()?)?,
        timestamp_ms: d.u64()?,
    };
    let objects = d.u32()?;
    let layout = decode_layout(&mut d)?;
    let counts = decode_counts(&mut d)?;
    let pass2 = decode_pass2(&mut d)?;
    let classes = decode_classes(&mut d)?;
    let roots = decode_roots(&mut d)?;
    let n = d.len(24)?;
    let mut units = Vec::with_capacity(n);
    for _ in 0..n {
        units.push(Unit {
            segment: usize_of(d.u64()?)?,
            start: d.u64()?,
            end: d.u64()?,
        });
    }
    let unit_objects = d.u32s()?;
    let unresolved_by_class = decode_pairs(&mut d)?;
    let shallow_overflow = decode_pairs(&mut d)?;
    let n = d.len(24)?;
    let mut load_classes = Vec::with_capacity(n);
    for _ in 0..n {
        load_classes.push(LoadClass {
            class_serial: d.u32()?,
            class_id: d.u64()?,
            stack_trace_serial: d.u32()?,
            name_id: d.u64()?,
        });
    }
    let n = d.len(40)?;
    let mut frames = Vec::with_capacity(n);
    for _ in 0..n {
        frames.push(StackFrame {
            frame_id: d.u64()?,
            method_name_id: d.u64()?,
            method_signature_id: d.u64()?,
            source_file_id: d.u64()?,
            class_serial: d.u32()?,
            line: d.i32()?,
        });
    }
    let frame_ids = d.u64s()?;
    let n = d.len(24)?;
    let mut traces = Vec::with_capacity(n);
    for _ in 0..n {
        traces.push(TraceEntry {
            serial: d.u32()?,
            thread_serial: d.u32()?,
            start: usize_of(d.u64()?)?,
            len: usize_of(d.u64()?)?,
        });
    }
    let n = d.len(40)?;
    let mut threads = Vec::with_capacity(n);
    for _ in 0..n {
        threads.push(StartThread {
            thread_serial: d.u32()?,
            thread_id: d.u64()?,
            stack_trace_serial: d.u32()?,
            name_id: d.u64()?,
            group_name_id: d.u64()?,
            parent_group_name_id: d.u64()?,
        });
    }
    let address = AddressScalars {
        shift: d.u32()?,
        len: d.u32()?,
        dir_min_key: d.u64()?,
        class_zero: d.opt_u32()?,
    };
    let string_duplicates = d.u64()?;
    let workers = d.u32()?;
    d.end()?;
    Ok(Tables {
        header,
        objects,
        layout,
        counts,
        pass2,
        classes,
        roots,
        units,
        unit_objects,
        unresolved_by_class,
        shallow_overflow,
        load_classes,
        frames,
        traces: StackTraces { frame_ids, traces },
        threads,
        address,
        string_duplicates,
        workers,
    })
}

/// Encodes the full stage's tables.
pub(crate) fn encode_full(f: &FullStage<'_>) -> Vec<u8> {
    let mut e = Enc::new(FULL_KIND, TABLES_VERSION);
    e.u32(f.reachable);
    e.u64(f.reachable_bytes);
    e.u64(f.unreachable_objects);
    e.u64(f.unreachable_bytes);
    e.len(f.unreachable.len());
    for u in &f.unreachable {
        e.u32(u.class);
        e.u64(u.objects);
        e.u64(u.shallow_bytes);
    }
    e.finish()
}

/// Decodes what [`encode_full`] wrote.
pub(crate) fn decode_full(data: &[u8]) -> Result<FullTables, IndexError> {
    let mut d = Dec::new(data, FULL_KIND, TABLES_VERSION)?;
    let reachable = d.u32()?;
    let reachable_bytes = d.u64()?;
    let unreachable_objects = d.u64()?;
    let unreachable_bytes = d.u64()?;
    let n = d.len(20)?;
    let mut unreachable = Vec::with_capacity(n);
    for _ in 0..n {
        unreachable.push(UnreachableClass {
            class: d.u32()?,
            objects: d.u64()?,
            shallow_bytes: d.u64()?,
        });
    }
    d.end()?;
    Ok(FullTables {
        reachable,
        reachable_bytes,
        unreachable_objects,
        unreachable_bytes,
        unreachable,
    })
}

fn encode_pairs(e: &mut Enc, v: &[(u32, u64)]) {
    e.len(v.len());
    for &(a, b) in v {
        e.u32(a);
        e.u64(b);
    }
}

fn decode_pairs(d: &mut Dec<'_>) -> Result<Vec<(u32, u64)>, IndexError> {
    let n = d.len(12)?;
    (0..n).map(|_| Ok((d.u32()?, d.u64()?))).collect()
}

fn encode_layout(e: &mut Enc, l: &HeapLayout) {
    e.u32(u32::try_from(l.id_size.bytes()).unwrap_or(8));
    e.u32(l.pointer_size);
    e.u32(l.ref_size);
    e.bool(l.compressed_refs);
    e.u32(l.object_alignment);
    e.u64(l.address_gcd);
    e.opt_u64(l.min_address);
    e.opt_u64(l.max_address);
    e.bool(l.non_class_ascending);
    e.u64(l.granule);
}

fn decode_layout(d: &mut Dec<'_>) -> Result<HeapLayout, IndexError> {
    Ok(HeapLayout {
        id_size: id_size_of(d.u32()?)?,
        pointer_size: d.u32()?,
        ref_size: d.u32()?,
        compressed_refs: d.bool()?,
        object_alignment: d.u32()?,
        address_gcd: d.u64()?,
        min_address: d.opt_u64()?,
        max_address: d.opt_u64()?,
        non_class_ascending: d.bool()?,
        granule: d.u64()?,
    })
}

fn encode_counts(e: &mut Enc, c: &SubRecordCounts) {
    e.u64(c.sub_records);
    e.u64(c.instances);
    e.u64(c.object_arrays);
    e.u64(c.primitive_arrays);
    e.u64(c.class_dumps);
    e.u64s(&c.gc_roots);
    e.u64(c.instance_field_bytes);
    e.u64(c.object_array_elements);
    e.u64s(&c.primitive_array_elements);
}

fn decode_counts(d: &mut Dec<'_>) -> Result<SubRecordCounts, IndexError> {
    let mut c = SubRecordCounts {
        sub_records: d.u64()?,
        instances: d.u64()?,
        object_arrays: d.u64()?,
        primitive_arrays: d.u64()?,
        class_dumps: d.u64()?,
        ..SubRecordCounts::default()
    };
    let roots = d.u64s()?;
    if roots.len() != GC_ROOT_KINDS {
        return Err(bad("root counts"));
    }
    c.gc_roots.copy_from_slice(&roots);
    c.instance_field_bytes = d.u64()?;
    c.object_array_elements = d.u64()?;
    let prim = d.u64s()?;
    if prim.len() != c.primitive_array_elements.len() {
        return Err(bad("array counts"));
    }
    c.primitive_array_elements.copy_from_slice(&prim);
    Ok(c)
}

fn encode_pass2(e: &mut Enc, s: &Pass2Stats) {
    for v in [
        s.null_fields,
        s.null_elements,
        s.unresolved_refs,
        s.unresolved_fields,
        s.unresolved_elements,
        s.unresolved_inside_heap,
        s.unresolved_outside_heap,
        s.unresolved_statics,
        s.unresolved_loaders,
        s.short_instances,
        s.long_instances,
        s.thread_local_edges,
        // Depends on scheduling; kept in meta.json instead, so the blob is the same on every
        // build of a dump.
        0,
        // Bytes read and read calls depend on how the dump was read (0 from a mapping), so
        // they are not kept either: a mapped and a positional build give the same files.
        0,
        0,
        s.threads as u64,
    ] {
        e.u64(v);
    }
}

fn decode_pass2(d: &mut Dec<'_>) -> Result<Pass2Stats, IndexError> {
    Ok(Pass2Stats {
        null_fields: d.u64()?,
        null_elements: d.u64()?,
        unresolved_refs: d.u64()?,
        unresolved_fields: d.u64()?,
        unresolved_elements: d.u64()?,
        unresolved_inside_heap: d.u64()?,
        unresolved_outside_heap: d.u64()?,
        unresolved_statics: d.u64()?,
        unresolved_loaders: d.u64()?,
        short_instances: d.u64()?,
        long_instances: d.u64()?,
        thread_local_edges: d.u64()?,
        max_pending_bytes: d.u64()?,
        bytes_read: d.u64()?,
        read_calls: d.u64()?,
        threads: usize_of(d.u64()?)?,
    })
}

fn encode_classes(e: &mut Enc, t: &ClassTable) {
    e.len(t.classes.len());
    for c in &t.classes {
        e.u64(c.address);
        e.str(&c.name);
        e.opt_u64(c.name_id);
        e.u64(c.super_address);
        e.opt_u32(c.super_index);
        e.u64(c.loader_address);
        e.u32(c.declared_instance_size);
        e.len(c.fields.len());
        for f in &c.fields {
            e.u64(f.name_id);
            e.u8(f.ty as u8);
        }
        e.len(c.statics.len());
        for s in &c.statics {
            e.u64(s.name_id);
            e.u8(s.ty as u8);
            e.u64(s.value);
        }
        e.bool(c.is_array);
        e.bool(c.placeholder);
        e.u32(c.instance_shallow);
        e.u32(c.class_shallow);
        e.u32(c.field_bytes);
        e.u32(c.ref_start);
        e.u32(c.ref_len);
    }
    e.u32s(&t.ref_offsets);
    e.u32(t.java_lang_class);
    e.u32(t.java_lang_class_loader);
    e.opt_u32(t.java_lang_object);
    for p in t.primitive_arrays {
        e.opt_u32(p);
    }
    e.u64(t.duplicate_class_dumps);
    e.u32(t.placeholders);
}

fn decode_classes(d: &mut Dec<'_>) -> Result<ClassTable, IndexError> {
    let n = d.len(64)?;
    let mut classes = Vec::with_capacity(n);
    for _ in 0..n {
        let address = d.u64()?;
        // The names are copied into the class table's `String`s (see the module doc).
        let name = d.str()?.to_owned();
        let name_id = d.opt_u64()?;
        let super_address = d.u64()?;
        let super_index = d.opt_u32()?;
        let loader_address = d.u64()?;
        let declared_instance_size = d.u32()?;
        let nf = d.len(9)?;
        let mut fields = Vec::with_capacity(nf);
        for _ in 0..nf {
            fields.push(FieldDecl {
                name_id: d.u64()?,
                ty: basic_type(d.u8()?)?,
            });
        }
        let ns = d.len(17)?;
        let mut statics = Vec::with_capacity(ns);
        for _ in 0..ns {
            statics.push(StaticValue {
                name_id: d.u64()?,
                ty: basic_type(d.u8()?)?,
                value: d.u64()?,
            });
        }
        classes.push(ClassInfo {
            address,
            name,
            name_id,
            super_address,
            super_index,
            loader_address,
            declared_instance_size,
            fields: fields.into_boxed_slice(),
            statics: statics.into_boxed_slice(),
            is_array: d.bool()?,
            placeholder: d.bool()?,
            instance_shallow: d.u32()?,
            class_shallow: d.u32()?,
            field_bytes: d.u32()?,
            ref_start: d.u32()?,
            ref_len: d.u32()?,
        });
    }
    let ref_offsets = d.u32s()?;
    let java_lang_class = d.u32()?;
    let java_lang_class_loader = d.u32()?;
    let java_lang_object = d.opt_u32()?;
    let mut primitive_arrays = [None; 9];
    for p in &mut primitive_arrays {
        *p = d.opt_u32()?;
    }
    Ok(ClassTable {
        classes,
        ref_offsets,
        java_lang_class,
        java_lang_class_loader,
        java_lang_object,
        primitive_arrays,
        duplicate_class_dumps: d.u64()?,
        placeholders: d.u32()?,
    })
}

fn encode_roots(e: &mut Enc, r: &Roots) {
    e.len(r.entries.len());
    for x in &r.entries {
        e.u32(x.object);
        e.u8(x.kind.tag());
        e.opt_u32(x.thread_serial);
        e.opt_u32(x.frame);
    }
    e.len(r.thread_locals.len());
    for x in &r.thread_locals {
        e.u32(x.thread);
        e.u32(x.object);
        e.u8(x.kind.tag());
        e.u32(x.thread_serial);
        e.opt_u32(x.frame);
    }
    e.u32s(&r.thread_ids);
    e.u32s(&r.local_starts);
    e.u32s(&r.local_objects);
    e.u64(r.missing_objects);
    e.u64(r.lost_thread_locals);
    e.u64(r.synthesized_sticky_classes);
}

fn decode_roots(d: &mut Dec<'_>) -> Result<Roots, IndexError> {
    let n = d.len(15)?;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        entries.push(GcRootEntry {
            object: d.u32()?,
            kind: root_kind(d.u8()?)?,
            thread_serial: d.opt_u32()?,
            frame: d.opt_u32()?,
        });
    }
    let n = d.len(18)?;
    let mut thread_locals = Vec::with_capacity(n);
    for _ in 0..n {
        thread_locals.push(ThreadLocal {
            thread: d.u32()?,
            object: d.u32()?,
            kind: root_kind(d.u8()?)?,
            thread_serial: d.u32()?,
            frame: d.opt_u32()?,
        });
    }
    Ok(Roots {
        entries,
        thread_locals,
        thread_ids: d.u32s()?,
        local_starts: d.u32s()?,
        local_objects: d.u32s()?,
        missing_objects: d.u64()?,
        lost_thread_locals: d.u64()?,
        synthesized_sticky_classes: d.u64()?,
    })
}

fn encode_address(e: &mut Enc, a: &AddressIndex) {
    let p = a.parts();
    e.u32(p.bitmap.shift);
    e.u32(p.bitmap.len);
    e.u64(p.bitmap.dir_min_key);
    e.opt_u32(p.class_zero);
}

//! Tests over builder-made dumps: scan, pass 1, address index, class table, roots, pass 2.

use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{
    BasicType, GcRoot, GcRootKind, IdSize, LoadClass, StackFrame, StartThread, Value, tag,
};
use verne_store::{MemorySource, PositionalOnly};

use crate::address::{FragmentBuilder, FragmentMerger};
use crate::*;

// ---------------------------------------------------------------------------------------------
// Scan and pass 1.

const FIELDS: &[(u64, BasicType)] = &[(0x201, BasicType::Object), (0x202, BasicType::Int)];

/// Strings big enough to cross the scan's 8 MiB read chunks, segments between metadata records.
pub(crate) fn metadata_dump(id_size: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id_size);
    let filler = "x".repeat(1000);
    for i in 0..10_000u64 {
        b.utf8(0x1_0000 + i, &filler);
    }
    b.utf8(0x10, "Foo").utf8(0x11, "main");
    b.load_class(&LoadClass {
        class_serial: 1,
        class_id: 0x1000,
        stack_trace_serial: 1,
        name_id: 0x10,
    });
    b.stack_frame(&StackFrame {
        frame_id: 0x20,
        method_name_id: 0x11,
        method_signature_id: 0x11,
        source_file_id: 0,
        class_serial: 1,
        line: 7,
    });
    b.stack_trace(1, 1, &[0x20]);
    b.start_thread(&StartThread {
        thread_serial: 1,
        thread_id: 0x5000,
        stack_trace_serial: 1,
        name_id: 0x11,
        group_name_id: 0,
        parent_group_name_id: 0,
    });
    b.begin_segment()
        .class_dump(&ClassDumpSpec {
            class_id: 0x1000,
            instance_size: 12,
            instance_fields: FIELDS,
            static_fields: &[(0x201, Value::Int(1))],
            ..ClassDumpSpec::default()
        })
        .simple_root(GcRootKind::StickyClass, 0x1000);
    b.begin_segment();
    for k in 0..100u64 {
        b.instance(
            0x10_0000 + k * 16,
            1,
            0x1000,
            &[Value::Object(0), Value::Int(3)],
        );
    }
    b.object_array(0x20_0000, 1, 0x1001, &[0x10_0000, 0]);
    // Metadata between segments exercises the probe-read path.
    b.utf8(0x12, "late");
    b.begin_segment()
        .primitive_array(
            0x30_0000,
            0,
            BasicType::Char,
            &[Value::Char(1), Value::Char(2)],
        )
        .primitive_array(0x30_0040, 0, BasicType::Long, &[Value::Long(1)])
        .primitive_array(0x18_0000, 0, BasicType::Byte, &[Value::Byte(1)]);
    b.end_segment().end_thread(1).heap_dump_end();
    b.finish()
}

fn units_of(src: &MemorySource, s: &Scan) -> Vec<Unit> {
    plan_units(src, s.header.id_size, &s.segments, &UnitOptions::default()).unwrap()
}

#[test]
fn scan_collects_metadata_and_segments() {
    for id in [IdSize::U4, IdSize::U8] {
        let data = metadata_dump(id);
        let src = PositionalOnly(MemorySource::new(data.clone()));
        let s = scan(&src).unwrap();
        assert_eq!(s.header.id_size, id);
        assert_eq!(s.file_len, u64::try_from(data.len()).unwrap());
        assert_eq!(s.strings.len(), 10_003);
        assert_eq!(s.strings.get(0x10), Some(&b"Foo"[..]));
        assert_eq!(s.strings.get_str(0x12).as_deref(), Some("late"));
        assert_eq!(s.strings.get(0x1_0000 + 9_999).map(<[u8]>::len), Some(1000));
        assert_eq!(s.strings.get(0x9), None);
        assert_eq!(s.classes.len(), 1);
        assert_eq!(s.frames.len(), 1);
        assert_eq!(s.traces.get(1).unwrap().frame_ids, [0x20]);
        assert_eq!(s.threads.len(), 1);
        assert_eq!(s.ended_threads.len(), 1);
        assert_eq!(s.segments.len(), 3);
        assert!(s.heap_dump_end_seen);
        assert_eq!(s.truncated_at, None);
        assert_eq!(s.tags.count(tag::UTF8), 10_003);
        assert_eq!(s.tags.count(tag::HEAP_DUMP_SEGMENT), 3);
        assert!(s.read_calls >= 2);
        assert_same_scan(&scan(&src.0).unwrap(), &s);
        for seg in &s.segments {
            let at = usize::try_from(seg.record_offset).unwrap();
            assert_eq!(data[at], tag::HEAP_DUMP_SEGMENT);
        }
    }
}

#[test]
fn scan_reports_truncation_and_bad_records() {
    let data = metadata_dump(IdSize::U8);
    // END_THREAD (13 bytes) and HEAP_DUMP_END (9) follow the last segment; cut into it.
    let cut = data.len() - 30;
    let s = scan(&MemorySource::new(data[..cut].to_vec())).unwrap();
    assert!(s.truncated_at.is_some());
    assert_eq!(s.segments.len(), 2);

    // A LOAD_CLASS with a short body is a parse error with an absolute offset.
    let mut b = HprofBuilder::new(IdSize::U8);
    b.utf8(1, "a").record(tag::LOAD_CLASS, &[0; 5]);
    let bad = b.finish();
    let err = scan(&MemorySource::new(bad.clone())).unwrap_err();
    let IndexError::Hprof(e) = err else {
        panic!("{err}")
    };
    assert!(e.offset > 31 && e.offset < u64::try_from(bad.len()).unwrap());

    assert!(scan(&MemorySource::new(b"not a dump".to_vec())).is_err());
    assert!(scan(&MemorySource::new(Vec::new())).is_err());
}

#[test]
fn pass1_counts_layout_and_addresses() {
    for id in [IdSize::U4, IdSize::U8] {
        let src = MemorySource::new(metadata_dump(id));
        let s = scan(&src).unwrap();
        let p = pass1(&src, id, units_of(&src, &s), &Pass1Options::default()).unwrap();
        let c = &p.counts;
        assert_eq!(
            (
                c.instances,
                c.object_arrays,
                c.primitive_arrays,
                c.class_dumps
            ),
            (100, 1, 3, 1)
        );
        assert_eq!(c.objects(), 105);
        assert_eq!(c.non_class_objects(), 104);
        assert_eq!(c.gc_roots_of(GcRootKind::StickyClass), 1);
        assert_eq!(c.gc_roots_total(), 1);
        assert_eq!(c.instance_field_bytes, 100 * (id.bytes() + 4));
        assert_eq!(c.object_array_elements, 2);
        assert_eq!(c.primitive_elements_of(BasicType::Char), 2);
        assert_eq!(c.primitive_elements_of(BasicType::Long), 1);
        assert_eq!(c.primitive_elements_of(BasicType::Byte), 1);
        assert_eq!(c.sub_records, 106);
        assert_eq!(p.class_dumps.len(), 1);
        let cd = &p.class_dumps[0];
        assert_eq!((cd.class_id, cd.instance_size), (0x1000, 12));
        assert_eq!(cd.fields.len(), 2);
        assert_eq!(cd.statics.len(), 1);
        assert_eq!(p.unit_objects, [0, 101, 3]);
        assert_eq!(p.instance_classes, [0x1000]);
        assert_eq!(p.array_classes, [0x1001]);

        let l = &p.layout;
        assert_eq!(
            (l.min_address, l.max_address),
            (Some(0x1000), Some(0x30_0040))
        );
        assert_eq!(l.address_gcd, 16);
        assert_eq!(l.object_alignment, 16);
        // The third segment's last array lies below the second one's addresses.
        assert!(!l.non_class_ascending);
        assert!(!l.compressed_refs);
        assert_eq!(u64::from(l.ref_size), id.bytes());
        assert_eq!(p.bitmap.len(), 104);
        // Chunks 0x1 (instances, byte[]), 0x2 (array), 0x3 (char[], long[]).
        assert_eq!(p.bitmap.chunks(), 3);
        assert!(p.bitmap.contains(0x18_0000));
        assert!(!p.bitmap.contains(0x1000), "classes are not in the bitmap");
    }
}

#[test]
fn pass1_is_deterministic_across_thread_counts() {
    let src = MemorySource::new(metadata_dump(IdSize::U8));
    let s = scan(&src).unwrap();
    let run = |threads| {
        pass1(
            &src,
            IdSize::U8,
            units_of(&src, &s),
            &Pass1Options {
                threads,
                ..Pass1Options::default()
            },
        )
        .unwrap()
    };
    let one = run(1);
    for threads in [2, 4] {
        let many = run(threads);
        assert_eq!(one.counts, many.counts);
        assert_eq!(one.class_dumps, many.class_dumps);
        assert_eq!(one.unit_objects, many.unit_objects);
        assert_eq!(one.layout, many.layout);
        assert!(one.bitmap.iter().eq(many.bitmap.iter()));
    }
}

#[test]
fn pass1_reports_bad_bodies_with_absolute_offsets() {
    let data = metadata_dump(IdSize::U8);
    let src = MemorySource::new(data.clone());
    let s = scan(&src).unwrap();
    // Corrupt the first sub-record tag of the second segment.
    let mut bad = data;
    let at = usize::try_from(s.segments[1].body_offset).unwrap();
    bad[at] = 0x42;
    let src = MemorySource::new(bad);
    let err = pass1(
        &src,
        IdSize::U8,
        units_of(&src, &s),
        &Pass1Options::default(),
    )
    .unwrap_err();
    let IndexError::Hprof(e) = err else {
        panic!("{err}")
    };
    assert_eq!(e.offset, s.segments[1].body_offset);
}

#[test]
fn pass1_rejects_duplicate_addresses() {
    for second_segment in [false, true] {
        let mut b = HprofBuilder::new(IdSize::U8);
        b.begin_segment();
        b.primitive_array(0x10_0000, 0, BasicType::Int, &[]);
        b.primitive_array(0x10_0010, 0, BasicType::Int, &[]);
        if second_segment {
            b.begin_segment();
        }
        b.primitive_array(0x10_0000, 0, BasicType::Int, &[]);
        let src = MemorySource::new(b.finish());
        let s = scan(&src).unwrap();
        let err = pass1(
            &src,
            IdSize::U8,
            units_of(&src, &s),
            &Pass1Options::default(),
        );
        assert!(
            matches!(err, Err(IndexError::DuplicateAddresses { count: 1 })),
            "{err:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Address bitmap and index.

fn bitmap_of(addrs: &[u64], split: usize) -> AddressBitmap {
    let mut merger = FragmentMerger::default();
    for part in addrs.chunks(split.max(1)) {
        let mut f = FragmentBuilder::new(3);
        for &a in part {
            f.insert(a);
        }
        assert_eq!(f.duplicates, 0);
        merger.add(f.take());
    }
    assert_eq!(merger.duplicates, 0);
    AddressBitmap::build(merger, 3).unwrap()
}

/// Deterministic pseudo-random numbers (xorshift).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn check_bitmap(sorted: &[u64], bm: &AddressBitmap) {
    check_bitmap_any(sorted, bm);
    check_bitmap_any(sorted, &bm.view());
    // Stored without the alignment padding and read back: the same answers.
    let stored = AddressBitmap::from_parts(bm.parts()).unwrap();
    check_bitmap_any(sorted, &stored);
    assert_eq!(stored.parts().bits, bm.parts().bits);
}

fn check_bitmap_any<S: verne_store::Storage>(sorted: &[u64], bm: &AddressBitmap<S>) {
    assert_eq!(bm.len() as usize, sorted.len());
    assert!(bm.iter().eq(sorted.iter().copied()));
    for (i, &a) in sorted.iter().enumerate() {
        let r = u32::try_from(i).unwrap();
        assert_eq!(bm.rank(a), Some(r), "rank of {a:#x}");
        assert_eq!(bm.select(r), Some(a));
        assert!(bm.contains(a));
        // Neighbours that are not in the set.
        for probe in [a + 8, a.wrapping_sub(8), a + 4, a + 1] {
            if sorted.binary_search(&probe).is_err() {
                assert_eq!(bm.rank(probe), None, "{probe:#x}");
            }
        }
    }
    assert_eq!(bm.select(bm.len()), None);
    assert_eq!(bm.rank(0), None);
    assert_eq!(bm.rank(u64::MAX - 7), None);
}

#[test]
fn address_bitmap_rank_select_dense_and_sparse() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // Dense: most granules of a few chunks, crossing every word and block boundary.
    let mut dense: Vec<u64> = (0..(3u64 << 17))
        .filter(|_| !rng.next().is_multiple_of(4))
        .map(|g| 0x7_0000_0000 + g * 8)
        .collect();
    dense.sort_unstable();
    check_bitmap(&dense, &bitmap_of(&dense, 10_000));
    // Fragments of one chunk from several units, in any order, are merged.
    let mut rev: Vec<u64> = dense.clone();
    rev.reverse();
    check_bitmap(&dense, &bitmap_of(&rev, 777));

    // Sparse: chunks terabytes apart (the sorted-keys directory), a few addresses each.
    let mut sparse = Vec::new();
    for base in [
        0x1000_0000u64,
        0x10_0000_0000,
        0x7f00_0000_0000,
        0x7fff_fff0_0000,
    ] {
        for _ in 0..50 {
            sparse.push(base + (rng.next() % (1 << 17)) * 8);
        }
    }
    sparse.sort_unstable();
    sparse.dedup();
    check_bitmap(&sparse, &bitmap_of(&sparse, 33));

    // A full chunk: every granule set.
    let full: Vec<u64> = (0..(1u64 << 17)).map(|g| 0x30_0000 + g * 8).collect();
    check_bitmap(&full, &bitmap_of(&full, 1 << 20));

    let empty = bitmap_of(&[], 1);
    assert!(empty.is_empty());
    assert_eq!(empty.rank(0x1000), None);
    assert_eq!(empty.select(0), None);
}

#[test]
fn address_bitmap_reports_duplicates() {
    let mut f = FragmentBuilder::new(3);
    f.insert(0x1000);
    f.insert(0x1000);
    assert_eq!(f.duplicates, 1);
    let mut m = FragmentMerger::default();
    m.add(f.take());
    let mut g = FragmentBuilder::new(3);
    g.insert(0x1000);
    g.insert(0x2000);
    m.add(g.take());
    assert_eq!(m.duplicates, 1);
}

// ---------------------------------------------------------------------------------------------
// Graph fixtures.

const S_OBJECT: u64 = 1;
const S_CLASS: u64 = 2;
const S_LOADER: u64 = 3;
const S_FOO: u64 = 4;
const S_THREAD: u64 = 5;
const S_OBJ_ARR: u64 = 6;
const S_INT_ARR: u64 = 7;
const S_FIELD: u64 = 8;

const C_OBJECT: u64 = 0x1000;
const C_CLASS: u64 = 0x1100;
const C_LOADER: u64 = 0x1200;
const C_FOO: u64 = 0x1300;
const C_THREAD: u64 = 0x1400;
const C_OBJ_ARR: u64 = 0x1500;
const C_INT_ARR: u64 = 0x1600;

const LOADER: u64 = 0x9000;
const FOO0: u64 = 0x2_0000;
const FOO1: u64 = 0x2_0040;
const FOO2: u64 = 0x2_0080;
const THREAD: u64 = 0x2_00d0;
const OBJ_ARR: u64 = 0x2_0100;
const INT_ARR: u64 = 0x2_0180;

const UNRESOLVED_A: u64 = 0x7777_0000;
const UNRESOLVED_B: u64 = 0x8888_0000;

fn names(b: &mut HprofBuilder) {
    for (s, c, n) in [
        (S_OBJECT, C_OBJECT, "java/lang/Object"),
        (S_CLASS, C_CLASS, "java/lang/Class"),
        (S_LOADER, C_LOADER, "java/lang/ClassLoader"),
        (S_FOO, C_FOO, "Foo"),
        (S_THREAD, C_THREAD, "java/lang/Thread"),
        (S_OBJ_ARR, C_OBJ_ARR, "[Ljava/lang/Object;"),
        (S_INT_ARR, C_INT_ARR, "[I"),
    ] {
        b.utf8(s, n);
        b.load_class(&LoadClass {
            class_serial: u32::try_from(s).unwrap(),
            class_id: c,
            stack_trace_serial: 0,
            name_id: s,
        });
    }
    b.utf8(S_FIELD, "f");
}

fn plain_class(b: &mut HprofBuilder, id: u64, sup: u64) {
    b.class_dump(&ClassDumpSpec {
        class_id: id,
        super_class_id: sup,
        ..ClassDumpSpec::default()
    });
}

fn thread_root(kind: GcRootKind, object_id: u64, serial: u32, frame: u32) -> GcRoot {
    GcRoot {
        kind,
        object_id,
        thread_serial: Some(serial),
        frame: Some(frame),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(0),
    }
}

const FOO_FIELDS: &[(u64, BasicType)] = &[
    (S_FIELD, BasicType::Object),
    (S_FIELD, BasicType::Int),
    (S_FIELD, BasicType::Object),
];

/// Classes in segment 1, objects in segment 2, roots in segment 3.
pub(crate) fn graph_dump(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    let statics = [
        (S_FIELD, Value::Object(FOO1)),
        (S_FIELD, Value::Object(UNRESOLVED_A)),
        (S_FIELD, Value::Int(5)),
        (S_FIELD, Value::Object(0)),
    ];
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        class_loader_id: LOADER,
        instance_size: 20,
        static_fields: &statics,
        instance_fields: FOO_FIELDS,
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_THREAD,
        super_class_id: C_OBJECT,
        // Not an object: the class points at the synthetic system loader.
        class_loader_id: 0xdead_0000,
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    plain_class(&mut b, C_INT_ARR, C_OBJECT);

    b.begin_segment();
    b.instance(LOADER, 0, C_LOADER, &[]);
    b.instance(
        FOO0,
        0,
        C_FOO,
        &[Value::Object(FOO1), Value::Int(7), Value::Object(0)],
    );
    b.instance(
        FOO1,
        0,
        C_FOO,
        &[Value::Object(FOO0), Value::Int(1), Value::Object(FOO0)],
    );
    b.instance(
        FOO2,
        0,
        C_FOO,
        &[
            Value::Object(UNRESOLVED_A),
            Value::Int(0),
            Value::Object(C_FOO),
        ],
    );
    b.instance(THREAD, 0, C_THREAD, &[Value::Object(FOO0)]);
    // FOO1 + 8 lies inside the heap range but is not an object start.
    b.object_array(
        OBJ_ARR,
        0,
        C_OBJ_ARR,
        &[FOO0, 0, C_OBJECT, UNRESOLVED_B, FOO1 + 8],
    );
    b.primitive_array(
        INT_ARR,
        0,
        BasicType::Int,
        &[Value::Int(1), Value::Int(2), Value::Int(3)],
    );

    b.begin_segment();
    b.simple_root(GcRootKind::StickyClass, C_OBJECT);
    // A frame root before its thread's THREAD_OBJECT: an ordinary root.
    b.root(&thread_root(GcRootKind::JavaFrame, FOO1, 1, 0));
    b.root(&thread_root(GcRootKind::ThreadObject, THREAD, 1, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, FOO2, 1, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, FOO2, 1, 1));
    b.root(&thread_root(GcRootKind::JniLocal, INT_ARR, 1, 2));
    // Thread serial 2's thread object is not in the dump: its locals are lost.
    b.root(&thread_root(GcRootKind::ThreadObject, 0x6666_0000, 2, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, FOO1, 2, 0));
    b.simple_root(GcRootKind::JniGlobal, FOO0);
    b.simple_root(GcRootKind::JniGlobal, 0x5555_0000);
    b.end_segment().heap_dump_end();
    b.finish()
}

/// `a` (from a slice) and `b` (from positional reads) describe the same dump.
fn assert_same_scan(a: &Scan, b: &Scan) {
    assert_eq!((a.bytes_read, a.read_calls), (0, 0));
    let mut b = b.clone();
    b.bytes_read = 0;
    b.read_calls = 0;
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
}

/// The front end over `data`, built from the dump's bytes as a slice and again through
/// positional reads with `opts.window`: the two must agree in everything.
fn build(data: Vec<u8>, opts: &FrontOptions) -> FrontEnd<'static> {
    let src = MemorySource::new(data);
    let s = scan(&src).unwrap();
    let sliced = build_raw_graph(&src, &s, opts).unwrap();
    let positional = PositionalOnly(src);
    let ps = scan(&positional).unwrap();
    assert_same_scan(&s, &ps);
    let read = build_raw_graph(&positional, &ps, opts).unwrap();
    assert_same_graph(&sliced, &read);
    assert_eq!(sliced.units, read.units);
    assert_eq!(sliced.unit_objects, read.unit_objects);
    assert_eq!(sliced.layout, read.layout);
    assert_eq!(read.graph.stats.bytes_read > 0, !sliced.units.is_empty());
    assert_eq!(sliced.graph.stats.bytes_read, 0);
    sliced
}

fn opts(threads: usize) -> FrontOptions {
    FrontOptions {
        threads,
        ..FrontOptions::default()
    }
}

fn id_of(fe: &FrontEnd<'_>, addr: u64) -> u32 {
    fe.index
        .raw_id(addr)
        .unwrap_or_else(|| panic!("no object at {addr:#x}"))
}

fn class_named(fe: &FrontEnd<'_>, name: &str) -> u32 {
    let found: Vec<u32> = fe.classes.by_name(name).collect();
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    found[0]
}

fn edges(fe: &FrontEnd<'_>, id: u32) -> Vec<u32> {
    fe.graph.outbound_slow(id).to_vec()
}

/// The histogram agrees with the graph: every object counted once under its first edge (its
/// class), with its shallow size.
fn check_histogram(fe: &FrontEnd<'_>) {
    let g = &fe.graph;
    let n = fe.classes.len();
    let (mut count, mut bytes) = (vec![0u64; n], vec![0u64; n]);
    for (id, w) in (0u32..).zip(g.offsets().windows(2)) {
        let class = g.targets()[usize::try_from(w[0]).unwrap()] as usize;
        let class = if id < fe.index.class_count() {
            fe.classes.java_lang_class as usize
        } else {
            class
        };
        count[class] += 1;
        bytes[class] += g.shallow_of(id).unwrap();
    }
    assert_eq!(g.histogram.len(), n);
    for (c, k, b) in g.histogram.iter() {
        assert_eq!((k, b), (count[c as usize], bytes[c as usize]), "class {c}");
    }
    assert_eq!(g.histogram.total_instances(), g.node_count());
}

fn assert_same_graph(a: &FrontEnd<'_>, b: &FrontEnd<'_>) {
    check_histogram(a);
    check_histogram(b);
    assert_eq!(a.graph.histogram, b.graph.histogram);
    assert_eq!(a.graph.unresolved_by_class, b.graph.unresolved_by_class);
    assert_eq!(a.graph.stats.unresolved_refs, b.graph.stats.unresolved_refs);
    assert_eq!(a.graph.degree(), b.graph.degree());
    assert_eq!(a.graph.targets(), b.graph.targets());
    assert_eq!(a.graph.shallow(), b.graph.shallow());
    assert_eq!(a.graph.shallow_overflow, b.graph.shallow_overflow);
    assert_eq!(a.graph.checkpoints(), b.graph.checkpoints());
    assert_eq!(a.roots.entries, b.roots.entries);
    assert_eq!(a.roots.thread_locals, b.roots.thread_locals);
    assert_eq!(a.counts, b.counts);
    assert!(a.index.addresses().eq(b.index.addresses()));
}

#[test]
fn raw_ids_classes_first_then_file_order() {
    for id in [IdSize::U4, IdSize::U8] {
        let fe = build(graph_dump(id), &opts(1));
        // Seven dumped classes, no placeholders (int[] and Object[] are dumped).
        assert_eq!(fe.classes.len(), 7);
        assert_eq!(fe.classes.placeholders, 0);
        assert_eq!(fe.index.class_count(), 7);
        assert_eq!(fe.index.non_class_count(), 7);
        // Plus the synthetic system class loader.
        assert_eq!(fe.index.len(), 15);
        assert_eq!(fe.graph.node_count(), 15);
        let order = [
            C_OBJECT, C_CLASS, C_LOADER, C_FOO, C_THREAD, C_OBJ_ARR, C_INT_ARR, LOADER, FOO0, FOO1,
            FOO2, THREAD, OBJ_ARR, INT_ARR,
        ];
        for (i, &a) in order.iter().enumerate() {
            let i = u32::try_from(i).unwrap();
            assert_eq!(fe.index.raw_id(a), Some(i), "{a:#x}");
            assert_eq!(fe.index.address(i), Some(a));
        }
        assert_eq!(fe.index.system_loader(), 14);
        assert_eq!(fe.index.address(14), Some(0));
        assert_eq!(fe.index.address(15), None);
        assert_eq!(fe.index.raw_id(0), None, "null is not an object");
        assert_eq!(fe.index.raw_id(UNRESOLVED_A), None);
        assert_eq!(fe.index.raw_id(FOO0 + 8), None);
        assert!(
            fe.index
                .addresses()
                .eq(order.iter().copied().chain(std::iter::once(0)))
        );
        assert!(fe.index.is_address_ordered());
        assert_eq!(fe.classes.get(3).unwrap().name, "Foo");
        assert_eq!(class_named(&fe, "int[]"), 6);
        assert_eq!(fe.classes.primitive_array_class(BasicType::Int), Some(6));
    }
}

#[test]
fn edges_follow_mat_rules() {
    for id in [IdSize::U4, IdSize::U8] {
        let fe = build(graph_dump(id), &opts(1));
        let class = class_named(&fe, "java.lang.Class");
        let object = class_named(&fe, "java.lang.Object");
        let loader_class = class_named(&fe, "java.lang.ClassLoader");
        let foo = class_named(&fe, "Foo");
        let system = fe.index.system_loader();
        let (loader, foo0, foo1, foo2, thread, arr, ints) = (
            id_of(&fe, LOADER),
            id_of(&fe, FOO0),
            id_of(&fe, FOO1),
            id_of(&fe, FOO2),
            id_of(&fe, THREAD),
            id_of(&fe, OBJ_ARR),
            id_of(&fe, INT_ARR),
        );
        // Class objects: java.lang.Class, super (if any), loader, non-null resolvable statics.
        assert_eq!(edges(&fe, object), [class, system]);
        assert_eq!(edges(&fe, loader_class), [class, object, system]);
        assert_eq!(edges(&fe, foo), [class, object, loader, foo1]);
        // Thread's loader is not an object: the synthetic loader stands in.
        assert_eq!(
            edges(&fe, class_named(&fe, "java.lang.Thread")),
            [class, object, system]
        );
        // Instances: class first, then reference fields in declaration order; nulls and
        // unresolved references dropped, duplicates kept.
        assert_eq!(edges(&fe, loader), [loader_class]);
        assert_eq!(edges(&fe, foo0), [foo, foo1]);
        assert_eq!(edges(&fe, foo1), [foo, foo0, foo0]);
        assert_eq!(edges(&fe, foo2), [foo, foo]);
        // A thread object: own edges, then its distinct thread-local objects.
        assert_eq!(
            edges(&fe, thread),
            [class_named(&fe, "java.lang.Thread"), foo0, foo2, ints]
        );
        assert_eq!(fe.roots.locals_of(thread), [foo2, ints]);
        // Object arrays: class, then non-null resolvable elements.
        assert_eq!(
            edges(&fe, arr),
            [class_named(&fe, "java.lang.Object[]"), foo0, object]
        );
        // Primitive arrays: the class only, found by name.
        assert_eq!(edges(&fe, ints), [class_named(&fe, "int[]")]);
        // The synthetic system class loader is a java.lang.ClassLoader.
        assert_eq!(edges(&fe, system), [loader_class]);

        let st = &fe.graph.stats;
        assert_eq!(st.null_fields, 1);
        assert_eq!(st.null_elements, 1);
        // FOO2's first field (outside the heap range), two array elements (one outside, one
        // inside).
        assert_eq!(st.unresolved_refs, 3);
        assert_eq!(st.unresolved_fields, 1);
        assert_eq!(st.unresolved_elements, 2);
        assert_eq!(st.unresolved_inside_heap, 1);
        assert_eq!(st.unresolved_outside_heap, 2);
        assert_eq!(
            fe.graph.unresolved_by_class,
            [(class_named(&fe, "java.lang.Object[]"), 2), (foo, 1)]
        );
        assert_eq!(st.unresolved_statics, 1);
        assert_eq!(st.unresolved_loaders, 1);
        assert_eq!(st.thread_local_edges, 2);
        assert_eq!(
            fe.graph.edge_count(),
            u64::from(fe.graph.degree().iter().sum::<u32>())
        );
        assert_eq!(
            fe.graph.offsets().last().copied(),
            Some(fe.graph.edge_count())
        );
    }
}

#[test]
fn class_histogram_counts_every_object() {
    for id in [IdSize::U4, IdSize::U8] {
        for threads in [1, 4] {
            let fe = build(graph_dump(id), &opts(threads));
            check_histogram(&fe);
            let h = &fe.graph.histogram;
            let foo = class_named(&fe, "Foo");
            let class = fe.classes.java_lang_class;
            let loader = fe.classes.java_lang_class_loader;
            let shallow = |addr| fe.graph.shallow_of(id_of(&fe, addr)).unwrap();
            assert_eq!(h.instances(foo), 3);
            assert_eq!(
                h.shallow_bytes(foo),
                shallow(FOO0) + shallow(FOO1) + shallow(FOO2)
            );
            assert_eq!(h.instances(class), fe.classes.len() as u64);
            // LOADER and the synthetic system class loader.
            assert_eq!(h.instances(loader), 2);
            assert_eq!(
                h.shallow_bytes(loader),
                shallow(LOADER) + fe.graph.shallow_of(fe.index.system_loader()).unwrap()
            );
            // Largest first; classes without instances are left out.
            let top = h.top_by_shallow(100);
            assert!(top.windows(2).all(|w| {
                let (a, b) = (w[0], w[1]);
                (h.shallow_bytes(a), h.instances(a)) >= (h.shallow_bytes(b), h.instances(b))
            }));
            assert_eq!(top.len(), h.classes_with_instances());
            assert_eq!(h.top_by_shallow(2), top[..2]);
        }
    }
}

#[test]
fn roots_follow_mat_rules() {
    let fe = build(graph_dump(IdSize::U8), &opts(1));
    let r = &fe.roots;
    let kinds: Vec<(u32, GcRootKind, Option<u32>)> = r
        .entries
        .iter()
        .map(|e| (e.object, e.kind, e.thread_serial))
        .collect();
    assert_eq!(
        kinds,
        [
            (id_of(&fe, C_OBJECT), GcRootKind::StickyClass, None),
            // Seen before the THREAD_OBJECT of serial 1: stays an ordinary root.
            (id_of(&fe, FOO1), GcRootKind::JavaFrame, Some(1)),
            (id_of(&fe, THREAD), GcRootKind::ThreadObject, Some(1)),
            (id_of(&fe, FOO0), GcRootKind::JniGlobal, None),
        ]
    );
    // The thread object of serial 2 is missing, so is the JNI global's object.
    assert_eq!(r.missing_objects, 2);
    assert_eq!(r.lost_thread_locals, 1);
    assert_eq!(r.synthesized_sticky_classes, 0);
    let locals: Vec<(u32, u32, GcRootKind, Option<u32>)> = r
        .thread_locals
        .iter()
        .map(|t| (t.thread, t.object, t.kind, t.frame))
        .collect();
    let thread = id_of(&fe, THREAD);
    assert_eq!(
        locals,
        [
            (thread, id_of(&fe, FOO2), GcRootKind::JavaFrame, Some(0)),
            (thread, id_of(&fe, FOO2), GcRootKind::JavaFrame, Some(1)),
            (thread, id_of(&fe, INT_ARR), GcRootKind::JniLocal, Some(2)),
        ]
    );
}

#[test]
fn sticky_class_roots_are_synthesized_when_absent() {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        class_loader_id: LOADER,
        ..ClassDumpSpec::default()
    });
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    b.instance(LOADER, 0, C_LOADER, &[]);
    let fe = build(b.finish(), &opts(1));
    let rooted: Vec<u32> = fe.roots.entries.iter().map(|e| e.object).collect();
    // Bootstrap-loaded, non-array classes only: not Foo (own loader), not Object[].
    assert_eq!(rooted, [0, 1, 2]);
    assert_eq!(fe.roots.synthesized_sticky_classes, 3);
    assert!(
        fe.roots
            .entries
            .iter()
            .all(|e| e.kind == GcRootKind::StickyClass)
    );
}

#[test]
fn shallow_sizes_uncompressed() {
    // 8-byte ids, no overlapping arrays: 8-byte references; addresses give alignment 16.
    let fe = build(graph_dump(IdSize::U8), &opts(1));
    let l = &fe.layout;
    assert_eq!(
        (
            l.pointer_size,
            l.ref_size,
            l.compressed_refs,
            l.object_alignment
        ),
        (8, 8, false, 16)
    );
    let sh = |a: u64| fe.graph.shallow_of(id_of(&fe, a)).unwrap();
    // Object header 16; Foo: align(16 + 8 + 4 + 8, 8) = 40, aligned to 16.
    assert_eq!(sh(LOADER), 16);
    assert_eq!(sh(FOO0), 48);
    // Thread: align(16 + 8, 8) = 24 -> 32.
    assert_eq!(sh(THREAD), 32);
    // Object[4]: 8 + 8 + 4 + 4 * 8 = 52 -> 64.
    assert_eq!(sh(OBJ_ARR), 64);
    // int[3]: align(8 + 8 + 4, 8) + 12 = 36 -> 48.
    assert_eq!(sh(INT_ARR), 48);
    // Class objects: their static fields (Foo: 8 + 8 + 4 + 8 = 28 -> 32), others 0.
    assert_eq!(sh(C_FOO), 32);
    assert_eq!(sh(C_OBJECT), 0);
    // The synthetic loader: a ClassLoader instance.
    assert_eq!(fe.graph.shallow_of(fe.index.system_loader()), Some(16));
    assert_eq!(
        fe.classes
            .get(class_named(&fe, "Foo"))
            .unwrap()
            .instance_shallow,
        48
    );
    // Array classes' instance size is the reference size.
    assert_eq!(
        fe.classes
            .get(class_named(&fe, "int[]"))
            .unwrap()
            .instance_shallow,
        8
    );
}

#[test]
fn shallow_sizes_with_four_byte_ids() {
    let fe = build(graph_dump(IdSize::U4), &opts(1));
    let l = &fe.layout;
    assert_eq!(
        (
            l.pointer_size,
            l.ref_size,
            l.compressed_refs,
            l.object_alignment
        ),
        (4, 4, false, 16)
    );
    let sh = |a: u64| fe.graph.shallow_of(id_of(&fe, a)).unwrap();
    // Object 8 -> 16; Foo align(8 + 12, 4) = 20 -> 32; Thread 12 -> 16.
    assert_eq!(sh(LOADER), 16);
    assert_eq!(sh(FOO0), 32);
    assert_eq!(sh(THREAD), 16);
    // Object[4]: 4 + 4 + 4 + 16 = 28 -> 32; int[3]: align(12, 4) + 12 = 24 -> 32.
    assert_eq!(sh(OBJ_ARR), 32);
    assert_eq!(sh(INT_ARR), 32);
    // Foo statics: 4 + 4 + 4 + 4 = 16.
    assert_eq!(sh(C_FOO), 16);
}

#[test]
fn shallow_sizes_compressed() {
    // An object array starting inside the previous one's 8-byte-element extent means 4-byte
    // references (MAT's probe); 8-byte-granular addresses give alignment 8.
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_fields: FOO_FIELDS,
        static_fields: &[(S_FIELD, Value::Object(0)), (S_FIELD, Value::Long(1))],
        ..ClassDumpSpec::default()
    });
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    b.object_array(0x3_0000, 0, C_OBJ_ARR, &[0, 0, 0, 0]);
    // 8 + 4 + 4 + 4 * 4 = 32 bytes with compressed references; 48 with 8-byte ones.
    b.object_array(0x3_0020, 0, C_OBJ_ARR, &[0x3_0000]);
    b.instance(
        0x3_0038,
        0,
        C_FOO,
        &[Value::Object(0), Value::Int(0), Value::Object(0)],
    );
    b.primitive_array(0x3_0050, 0, BasicType::Int, &[Value::Int(1); 3]);
    let fe = build(b.finish(), &opts(1));
    let l = &fe.layout;
    assert_eq!(
        (
            l.pointer_size,
            l.ref_size,
            l.compressed_refs,
            l.object_alignment
        ),
        (8, 4, true, 8)
    );
    let sh = |a: u64| fe.graph.shallow_of(id_of(&fe, a)).unwrap();
    assert_eq!(sh(0x3_0000), 32);
    // 8 + 4 + 4 + 4 = 20 -> 24.
    assert_eq!(sh(0x3_0020), 24);
    // Foo: align(12 + 4 + 4 + 4, 4) = 24.
    assert_eq!(sh(0x3_0038), 24);
    // int[3]: align(16, 4) + 12 = 28 -> 32.
    assert_eq!(sh(0x3_0050), 32);
    // Statics 4 + 8 = 12 -> 16.
    assert_eq!(sh(C_FOO), 16);
    // Compressed-reference arrays still hold 8-byte ids in the dump: edges resolve.
    assert_eq!(
        edges(&fe, id_of(&fe, 0x3_0020)),
        [class_named(&fe, "java.lang.Object[]"), id_of(&fe, 0x3_0000)]
    );
}

#[test]
fn placeholder_classes_follow_mat_order() {
    // No java.lang.Class/ClassLoader dumps, an array class id and an instance class id with
    // no CLASS_DUMP, and a primitive array type without its class.
    let mut b = HprofBuilder::new(IdSize::U8);
    b.utf8(S_OBJECT, "java/lang/Object");
    b.load_class(&LoadClass {
        class_serial: 1,
        class_id: C_OBJECT,
        stack_trace_serial: 0,
        name_id: S_OBJECT,
    });
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    // Its superclass 0x1700 is not dumped either: a placeholder sized from this class.
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: 0x1700,
        instance_size: 14,
        instance_fields: &[(S_FIELD, BasicType::Int)],
        ..ClassDumpSpec::default()
    });
    b.instance(0x4_0000, 0, 0x1800, &[Value::Int(1), Value::Long(2)]);
    b.instance(
        0x4_0020,
        0,
        0x1800,
        &[Value::Int(1), Value::Int(2), Value::Byte(3)],
    );
    b.object_array(0x4_0040, 0, 0x1900, &[0x4_0000]);
    b.primitive_array(0x4_0080, 0, BasicType::Char, &[Value::Char(1)]);
    b.instance(
        0x4_00c0,
        0,
        C_FOO,
        &[Value::Int(1), Value::Long(2), Value::Short(1)],
    );
    let fe = build(b.finish(), &opts(1));
    let names: Vec<(&str, bool)> = fe
        .classes
        .classes
        .iter()
        .map(|c| (c.name.as_str(), c.placeholder))
        .collect();
    assert_eq!(
        names,
        [
            ("java.lang.Object", false),
            ("unknown-name@0x1300", false),
            ("java.lang.Class", true),
            ("java.lang.ClassLoader", true),
            ("unknown-class-0[]", true),
            ("char[]", true),
            ("unknown-class-1", true),
            ("unknown-class-2", true),
        ]
    );
    assert_eq!(fe.classes.placeholders, 6);
    let c = |i: usize| &fe.classes.classes[i];
    // Invented addresses: lowest free multiples of the alignment.
    assert_eq!(c(2).address, 32);
    assert_eq!(c(3).address, 64);
    assert_eq!(c(5).address, 96);
    assert_eq!(
        (c(4).address, c(6).address, c(7).address),
        (0x1900, 0x1800, 0x1700)
    );
    // unknown-class-1 sized from its last instance (9 bytes: int, int, byte).
    let tys = |i: usize| c(i).fields.iter().map(|f| f.ty).collect::<Vec<_>>();
    assert_eq!(tys(6), [BasicType::Int, BasicType::Int, BasicType::Byte]);
    // unknown-class-2 sized from its subclass: 14 - 4 = 10 bytes (int, int, short).
    assert_eq!(tys(7), [BasicType::Int, BasicType::Int, BasicType::Short]);
    assert!(
        (2..8).all(|i| c(i).super_address == C_OBJECT && c(i).loader_address == 0),
        "placeholders extend java.lang.Object, bootstrap loader"
    );
    assert_eq!(c(1).super_index, Some(7));
    // Instances point at their placeholder classes.
    assert_eq!(edges(&fe, id_of(&fe, 0x4_0000)), [6]);
    assert_eq!(edges(&fe, id_of(&fe, 0x4_0040)), [4, id_of(&fe, 0x4_0000)]);
    assert_eq!(edges(&fe, id_of(&fe, 0x4_0080)), [5]);
    // Placeholder class objects: java.lang.Class, java.lang.Object, the system loader.
    assert_eq!(edges(&fe, 6), [2, 0, fe.index.system_loader()]);
    assert_eq!(edges(&fe, fe.index.system_loader()), [3]);
}

#[test]
fn class_id_that_is_an_object_is_an_error() {
    let mut b = HprofBuilder::new(IdSize::U8);
    b.begin_segment();
    b.primitive_array(0x4_0000, 0, BasicType::Int, &[]);
    b.instance(0x4_0010, 0, 0x4_0000, &[]);
    let src = MemorySource::new(b.finish());
    let s = scan(&src).unwrap();
    let err = build_raw_graph(&src, &s, &opts(1)).unwrap_err();
    assert!(
        matches!(err, IndexError::ClassIdIsNotAClass { address: 0x4_0000 }),
        "{err}"
    );
}

// ---------------------------------------------------------------------------------------------
// Address order, windows, units and threads.

/// Many segments; with `descending`, each segment's objects lie below the previous one's.
pub(crate) fn multi_segment_dump(descending: bool, segments: u64, per_segment: u64) -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_fields: FOO_FIELDS,
        ..ClassDumpSpec::default()
    });
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    plain_class(&mut b, C_INT_ARR, C_OBJECT);
    let base = |s: u64| {
        let k = if descending { segments - 1 - s } else { s };
        0x100_0000 + k * 0x10_0000
    };
    for s in 0..segments {
        b.begin_segment();
        let a0 = base(s);
        for i in 0..per_segment {
            let a = a0 + i * 0x40;
            // Point at the previous segment's first object and at the next object.
            let prev = if s == 0 { 0 } else { base(s - 1) };
            match i % 3 {
                0 => b.instance(
                    a,
                    0,
                    C_FOO,
                    &[Value::Object(prev), Value::Int(1), Value::Object(a + 0x40)],
                ),
                1 => b.object_array(a, 0, C_OBJ_ARR, &[a0, prev, 0, a + 0x40]),
                _ => b.primitive_array(a, 0, BasicType::Int, &[Value::Int(1)]),
            };
        }
        if s == segments / 2 {
            b.root(&thread_root(GcRootKind::ThreadObject, a0, 1, 0));
            b.root(&thread_root(GcRootKind::JavaFrame, base(0), 1, 0));
        }
    }
    b.end_segment();
    b.finish()
}

#[test]
fn unsorted_addresses_use_a_permutation() {
    for descending in [false, true] {
        let data = multi_segment_dump(descending, 6, 40);
        let fe = build(data.clone(), &opts(1));
        assert_eq!(fe.index.is_address_ordered(), !descending);
        assert_eq!(fe.layout.non_class_ascending, !descending);
        // Raw ids follow file order either way.
        let mut file_order = Vec::new();
        let src = MemorySource::new(data);
        let s = scan(&src).unwrap();
        let p = pass1(
            &src,
            IdSize::U8,
            units_of(&src, &s),
            &Pass1Options::default(),
        )
        .unwrap();
        assert_eq!(p.bitmap.len(), 240);
        for seg in 0..6u64 {
            let k = if descending { 5 - seg } else { seg };
            for i in 0..40u64 {
                file_order.push(0x100_0000 + k * 0x10_0000 + i * 0x40);
            }
        }
        let c = fe.index.class_count();
        for (i, &a) in file_order.iter().enumerate() {
            let id = c + u32::try_from(i).unwrap();
            assert_eq!(fe.index.raw_id(a), Some(id));
            assert_eq!(fe.index.address(id), Some(a));
        }
        let all: Vec<u64> = fe.index.addresses().collect();
        assert_eq!(
            &all[usize::try_from(c).unwrap()..all.len() - 1],
            &file_order[..]
        );
        // First object of the first segment: class, no prev (null), next object.
        let first = id_of(&fe, file_order[0]);
        assert_eq!(
            edges(&fe, first),
            [class_named(&fe, "Foo"), id_of(&fe, file_order[1])]
        );
        let mut addrs = vec![0u64; 3];
        let mut out = vec![0u32; 3];
        addrs.copy_from_slice(&[file_order[5], 0x1234_5678, file_order[7]]);
        assert_eq!(fe.index.resolve(&addrs, &mut out), 1);
        assert_eq!(
            out,
            [
                id_of(&fe, file_order[5]),
                u32::MAX,
                id_of(&fe, file_order[7])
            ]
        );
    }
}

#[test]
fn graph_is_identical_across_threads_windows_and_units() {
    for descending in [false, true] {
        let data = multi_segment_dump(descending, 12, 300);
        let base = build(data.clone(), &opts(1));
        for threads in [2, 3, 8] {
            for window in [DEFAULT_WINDOW, MIN_WINDOW, 1000] {
                for pending_limit in [DEFAULT_PENDING_LIMIT, 0] {
                    let fe = build(
                        data.clone(),
                        &FrontOptions {
                            threads,
                            window,
                            pending_limit,
                            ..FrontOptions::default()
                        },
                    );
                    assert_same_graph(&base, &fe);
                }
            }
        }
        // Thread locals across units: the thread object sits in segment 6.
        let t = id_of(
            &base,
            0x100_0000 + if descending { 5 } else { 6 } * 0x10_0000,
        );
        assert_eq!(base.roots.locals_of(t).len(), 1);
    }
}

/// Objects larger than any small window: a big byte[], a big Object[], a wide instance.
pub(crate) fn large_objects_dump(legacy: bool) -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.utf8(0x99, "[B");
    b.load_class(&LoadClass {
        class_serial: 99,
        class_id: 0x1a00,
        stack_trace_serial: 0,
        name_id: 0x99,
    });
    if legacy {
        b.begin_heap_dump();
    } else {
        b.begin_segment();
    }
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    // Foo -> 0x1310 -> 0x1320 -> Object, 40 fields each: every class dump fits a 512-byte
    // window, the 960-byte instance does not.
    let wide: Vec<(u64, BasicType)> = (0..40)
        .map(|i| {
            (
                S_FIELD,
                if i % 2 == 0 {
                    BasicType::Object
                } else {
                    BasicType::Long
                },
            )
        })
        .collect();
    for (id, sup) in [(0x1320, C_OBJECT), (0x1310, 0x1320), (C_FOO, 0x1310)] {
        b.class_dump(&ClassDumpSpec {
            class_id: id,
            super_class_id: sup,
            instance_fields: &wide,
            ..ClassDumpSpec::default()
        });
    }
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    if !legacy {
        b.begin_segment();
    }
    plain_class(&mut b, 0x1a00, C_OBJECT);
    let mut next = 0x50_0000u64;
    let mut objects = Vec::new();
    for round in 0..4u64 {
        let bytes = vec![Value::Byte(7); 5000 + usize::try_from(round).unwrap()];
        b.primitive_array(next, 0, BasicType::Byte, &bytes);
        objects.push(next);
        next += 0x2000;
        let elems: Vec<u64> = (0..3000u64)
            .map(|i| match i % 4 {
                0 => 0,
                1 => objects[0],
                2 => 0xbad_0000,
                _ => objects[usize::try_from(i).unwrap() % objects.len()],
            })
            .collect();
        b.object_array(next, 0, C_OBJ_ARR, &elems);
        objects.push(next);
        next += 0x10000;
        let fields: Vec<Value> = (0..120u64)
            .map(|i| {
                if i % 2 == 0 {
                    Value::Object(if i % 4 == 0 { objects[0] } else { 0 })
                } else {
                    Value::Long(-1)
                }
            })
            .collect();
        b.instance(next, 0, C_FOO, &fields);
        objects.push(next);
        next += 0x400;
        for i in 0..50 {
            b.primitive_array(next, 0, BasicType::Byte, &[Value::Byte(i)]);
            next += 0x20;
        }
        if !legacy {
            b.begin_segment();
        }
    }
    b.end_segment();
    b.finish()
}

/// An object array longer than pass 2's address batch, holding unresolved references on both
/// sides of the batch boundaries, then an instance holding one.
pub(crate) fn unresolved_dump() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_size: 20,
        instance_fields: FOO_FIELDS,
        ..ClassDumpSpec::default()
    });
    let arr = 0x10_0000u64;
    let foo = 0x20_0000u64;
    let elems: Vec<u64> = (0..40_000u64)
        .map(|i| match i % 10 {
            // Inside the array itself: in the heap range, not an object start.
            3 => arr + 8,
            7 => 0xbad_0000_0000,
            _ => foo,
        })
        .collect();
    b.object_array(arr, 0, C_OBJ_ARR, &elems);
    b.instance(
        foo,
        0,
        C_FOO,
        &[Value::Object(0x10), Value::Int(0), Value::Object(arr)],
    );
    b.simple_root(GcRootKind::JniGlobal, arr);
    b.end_segment().heap_dump_end();
    b.finish()
}

#[test]
fn unresolved_references_are_broken_down() {
    for threads in [1, 4] {
        let fe = build(unresolved_dump(), &opts(threads));
        let st = &fe.graph.stats;
        assert_eq!(st.unresolved_refs, 8001);
        assert_eq!(st.unresolved_elements, 8000);
        assert_eq!(st.unresolved_fields, 1);
        // 0x10 is below the lowest object address (the class objects at 0x1000 and up).
        assert_eq!(st.unresolved_inside_heap, 4000);
        assert_eq!(st.unresolved_outside_heap, 4001);
        assert_eq!(
            fe.graph.unresolved_by_class,
            [
                (class_named(&fe, "java.lang.Object[]"), 8000),
                (class_named(&fe, "Foo"), 1)
            ]
        );
        let arr = id_of(&fe, 0x10_0000);
        assert_eq!(edges(&fe, arr).len(), 1 + 32_000);
    }
}

#[test]
fn large_objects_and_legacy_heap_dump() {
    let reference = build(large_objects_dump(false), &opts(1));
    assert_eq!(reference.counts.primitive_arrays, 4 * 51);
    assert_eq!(reference.counts.object_array_elements, 4 * 3000);
    assert_eq!(reference.graph.stats.unresolved_refs, 4 * 750);
    assert_eq!(reference.graph.stats.null_elements, 4 * 750);
    for legacy in [false, true] {
        let data = large_objects_dump(legacy);
        for (window, split_above, unit_target) in [
            (DEFAULT_WINDOW, DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET),
            (512, DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET),
            (512, 1000, 700),
            (4096, 1000, 20_000),
        ] {
            for threads in [1, 4] {
                let fe = build(
                    data.clone(),
                    &FrontOptions {
                        threads,
                        window,
                        split_above,
                        unit_target,
                        ..FrontOptions::default()
                    },
                );
                let cfg = (
                    legacy,
                    window,
                    split_above,
                    unit_target,
                    threads,
                    fe.units.len(),
                );
                assert_eq!(
                    fe.counts.objects(),
                    reference.counts.objects(),
                    "{cfg:?} {:?}",
                    fe.units
                );
                assert_eq!(fe.graph.degree(), reference.graph.degree());
                assert_eq!(fe.graph.targets(), reference.graph.targets());
                assert_eq!(fe.graph.shallow(), reference.graph.shallow());
                if legacy && split_above == 1000 {
                    assert!(fe.units.len() > 4, "{} units", fe.units.len());
                }
            }
        }
    }
}

#[test]
fn walker_rejects_sub_records_longer_than_the_window() {
    // A GC root or class dump never straddles; a class dump longer than the window is an error
    // rather than a silent skip.
    let mut b = HprofBuilder::new(IdSize::U8);
    b.begin_segment();
    let statics: Vec<(u64, Value)> = (0..100).map(|_| (1, Value::Long(0))).collect();
    b.class_dump(&ClassDumpSpec {
        class_id: 0x1000,
        static_fields: &statics,
        ..ClassDumpSpec::default()
    });
    let src = MemorySource::new(b.finish());
    let s = scan(&src).unwrap();
    let opts = Pass1Options {
        window: MIN_WINDOW,
        ..Pass1Options::default()
    };
    let read = PositionalOnly(src.clone());
    let err = pass1(&read, IdSize::U8, units_of(&src, &s), &opts).unwrap_err();
    assert!(matches!(err, IndexError::SubRecordTooLarge { .. }), "{err}");
    // A slice has no window.
    let p = pass1(&src, IdSize::U8, units_of(&src, &s), &opts).unwrap();
    assert_eq!(p.counts.class_dumps, 1);
}

#[test]
fn class_table_handles_duplicates_and_layouts() {
    let fe = build(graph_dump(IdSize::U8), &opts(1));
    let foo = fe.classes.get(class_named(&fe, "Foo")).unwrap();
    // Reference offsets within the HPROF field bytes: fields 0 and 2 (after an int).
    assert_eq!(fe.classes.ref_offsets(class_named(&fe, "Foo")), [0, 12]);
    assert_eq!(foo.field_bytes, 20);
    assert_eq!(foo.loader_address, LOADER);
    assert_eq!(foo.super_index, Some(class_named(&fe, "java.lang.Object")));
    assert_eq!(foo.statics.len(), 4);
    assert_eq!(fe.classes.duplicate_class_dumps, 0);
    assert_eq!(
        display_name(b"[[Ljava/lang/String;"),
        "java.lang.String[][]"
    );
    assert_eq!(display_name(b"[J"), "long[]");
    assert_eq!(
        display_name(b"java/util/HashMap$Node"),
        "java.util.HashMap$Node"
    );
    assert_eq!(primitive_array_name(BasicType::Boolean), "boolean[]");
}

#[test]
fn pass1_cuts_fine_units() {
    let src = MemorySource::new(multi_segment_dump(false, 3, 300));
    let s = scan(&src).unwrap();
    let coarse = units_of(&src, &s);
    for (window, fine_unit) in [
        (DEFAULT_WINDOW, 1000),
        (4096, 4096),
        (4096, 1000),
        (1000, 4096),
    ] {
        let opts = Pass1Options {
            window,
            fine_unit,
            ..Pass1Options::default()
        };
        let p = pass1(&PositionalOnly(&src), IdSize::U8, coarse.clone(), &opts).unwrap();
        let sliced = pass1(&src, IdSize::U8, coarse.clone(), &opts).unwrap();
        assert_eq!(p.units, sliced.units, "{window} {fine_unit}");
        assert_eq!(p.unit_objects, sliced.unit_objects, "{window} {fine_unit}");
        assert!(
            p.units.len() > 2 * coarse.len(),
            "{window} {fine_unit}: {} units",
            p.units.len()
        );
        assert_eq!(p.units.len(), p.unit_objects.len());
        for w in p.units.windows(2) {
            assert!(w[0].end == w[1].start || w[0].segment != w[1].segment);
        }
        assert_eq!(
            p.unit_objects.iter().map(|&n| u64::from(n)).sum::<u64>(),
            p.counts.non_class_objects()
        );
    }
}

/// Everything a visitor sees, for comparing the walker with the parser; and the whole records
/// handed to `object_at`, by offset (compared separately: a window walk may not have them).
#[derive(Debug, Default)]
struct Log(Vec<String>, Vec<(u64, Vec<u8>)>);

impl PartialEq for Log {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}

impl crate::walk::Visitor for Log {
    fn class_dump(&mut self, cd: &verne_hprof::ClassDump<'_>) -> Result<(), IndexError> {
        self.0.push(format!("class {:#x}", cd.class_id));
        Ok(())
    }
    fn root(&mut self, r: &GcRoot) {
        self.0.push(format!("root {:?} {:#x}", r.kind, r.object_id));
    }
    fn instance(&mut self, id: u64, c: u64, f: &[u8], n: u32) -> Result<(), IndexError> {
        self.0.push(format!("inst {id:#x} {c:#x} {n} {f:?}"));
        Ok(())
    }
    fn object_array(&mut self, id: u64, c: u64, n: u32) -> Result<(), IndexError> {
        self.0.push(format!("oarr {id:#x} {c:#x} {n}"));
        Ok(())
    }
    fn object_array_elements(&mut self, e: verne_hprof::IdSlice<'_>) -> Result<(), IndexError> {
        // Element chunking depends on the window; log one entry per element.
        for x in &e {
            self.0.push(format!("elem {x:#x}"));
        }
        Ok(())
    }
    fn primitive_array(&mut self, id: u64, ty: BasicType, n: u32) -> Result<(), IndexError> {
        self.0.push(format!("parr {id:#x} {ty:?} {n}"));
        Ok(())
    }
    fn object_at(&mut self, offset: u64, record: Option<&[u8]>) {
        self.0.push(format!("at {offset}"));
        if let Some(r) = record {
            self.1.push((offset, r.to_vec()));
        }
    }
}

fn parser_log(data: &[u8]) -> Log {
    use crate::walk::Visitor as _;
    use verne_hprof::SubRecord;
    let src = MemorySource::new(data.to_vec());
    let s = scan(&src).unwrap();
    let id_size = s.header.id_size;
    let mut log = Log::default();
    for seg in &s.segments {
        let start = usize::try_from(seg.body_offset).unwrap();
        let end = start + usize::try_from(seg.body_len).unwrap();
        for rec in verne_hprof::SubRecords::new(&data[start..end], id_size) {
            let (at, rec) = rec.unwrap();
            if !matches!(
                rec,
                SubRecord::ClassDump(_) | SubRecord::GcRoot(_) | SubRecord::HeapDumpInfo { .. }
            ) {
                let from = start + usize::try_from(at).unwrap();
                let verne_hprof::SubRecordLen::Known(len) =
                    verne_hprof::sub_record_len(&data[from..end], id_size).unwrap()
                else {
                    panic!("length of the record at {at}");
                };
                let len = usize::try_from(len).unwrap();
                log.object_at(seg.body_offset + at, Some(&data[from..from + len]));
            }
            match rec {
                SubRecord::ClassDump(cd) => log.class_dump(&cd).unwrap(),
                SubRecord::GcRoot(r) => log.root(&r),
                SubRecord::Instance(i) => {
                    let n = u32::try_from(i.field_bytes.len()).unwrap();
                    log.instance(i.object_id, i.class_id, i.field_bytes, n)
                        .unwrap();
                }
                SubRecord::ObjectArray(o) => {
                    let n = u32::try_from(o.elements.len_u64()).unwrap();
                    log.object_array(o.array_id, o.array_class_id, n).unwrap();
                    log.object_array_elements(o.elements).unwrap();
                }
                SubRecord::PrimitiveArray(p) => {
                    log.primitive_array(p.array_id, p.element_type, p.length)
                        .unwrap();
                }
                SubRecord::PrimitiveArrayNoData {
                    array_id,
                    element_type,
                    length,
                    ..
                } => log.primitive_array(array_id, element_type, length).unwrap(),
                SubRecord::HeapDumpInfo { .. } => {}
            }
        }
    }
    log
}

#[test]
fn walker_matches_parser() {
    let mut dumps = vec![
        metadata_dump(IdSize::U4),
        metadata_dump(IdSize::U8),
        graph_dump(IdSize::U4),
        graph_dump(IdSize::U8),
        large_objects_dump(false),
        large_objects_dump(true),
        multi_segment_dump(true, 4, 100),
    ];
    // Android extensions go through the parser path of the walker.
    let mut b = HprofBuilder::new(IdSize::U4);
    b.begin_segment()
        .heap_dump_info(1, 0)
        .primitive_array_nodata(0x100, 0, BasicType::Int, 7)
        .primitive_array(0x200, 0, BasicType::Short, &[Value::Short(1)]);
    dumps.push(b.finish());
    for data in dumps {
        let want = parser_log(&data);
        let src = MemorySource::new(data.clone());
        let s = scan(&src).unwrap();
        let read = PositionalOnly(&src);
        let sources: [(&dyn verne_store::DumpSource, &str); 2] =
            [(&src, "slice"), (&read, "positional")];
        for (from, how) in sources {
            for window in [DEFAULT_WINDOW, 4096, 1024] {
                let mut w = crate::walk::Walker::with_splits(window, 700);
                let mut got = Log::default();
                for seg in &s.segments {
                    let end = seg.body_offset + seg.body_len;
                    w.walk(from, s.header.id_size, seg.body_offset, end, &mut got)
                        .unwrap();
                }
                assert_eq!(got, want, "{how}, window {window}");
                // Records in hand are the records; with a slice, every one is in hand.
                for (at, r) in &got.1 {
                    let k = want.1.binary_search_by_key(at, |w| w.0).unwrap();
                    assert_eq!(r, &want.1[k].1, "{how}, window {window}, record at {at}");
                }
                if how == "slice" {
                    assert_eq!(got.1.len(), want.1.len());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The full pipeline.

fn index_of(data: &[u8], threads: usize) -> (FrontEnd<'static>, HeapIndex) {
    let src = MemorySource::new(data.to_vec());
    let s = scan(&src).unwrap();
    let fe = build_raw_graph(&src, &s, &opts(threads)).unwrap();
    let io = IndexOptions {
        front: opts(threads),
        ..IndexOptions::default()
    };
    let mut stages = Vec::new();
    let hi = build_index(&src, &s, &io, &mut |st| stages.push(st)).unwrap();
    assert_eq!(stages.first(), Some(&"front"));
    assert_eq!(stages.last(), Some(&"done"));
    (fe, hi)
}

/// Checks every array of `hi` against the raw graph of `fe` with the naive dominator
/// definition.
#[allow(clippy::many_single_char_names, clippy::too_many_lines)]
fn check_index(fe: &FrontEnd<'_>, hi: &HeapIndex) {
    use verne_graph::reference::idom_naive;
    use verne_graph::{Csr, NONE, Offsets, VIRTUAL_ROOT};

    let g = &fe.graph;
    let offsets = Offsets::<Vec<u32>, Vec<u64>>::from_degrees(g.degree()).unwrap();
    let csr = Csr::new(offsets.view(), g.targets()).unwrap();
    let roots: Vec<u32> = fe.roots.entries.iter().map(|r| r.object).collect();
    let idom = idom_naive(csr, &roots);
    let n = idom.len();
    let nodes = u32::try_from(n).unwrap();
    let reached: Vec<u32> = (0..nodes).filter(|&i| idom[i as usize].is_some()).collect();
    assert_eq!(hi.objects, nodes);
    assert_eq!(hi.reachable as usize, reached.len());
    assert_eq!(hi.outbound.edge_count(), g.edge_count());
    assert_eq!(&*hi.shallow, g.shallow());

    // Naive retained sizes and counts: every node adds itself to all its dominators.
    let mut ret = vec![0u64; n];
    let mut cnt = vec![0u32; n];
    for &w in &reached {
        let size = g.shallow_of(w).unwrap();
        let mut d = w;
        loop {
            ret[d as usize] += size;
            cnt[d as usize] += 1;
            match idom[d as usize] {
                Some(x) if x != NONE => d = x,
                _ => break,
            }
        }
    }

    for id in 0..nodes {
        let i = id as usize;
        assert_eq!(hi.outbound.of(id), g.outbound_slow(id));
        assert_eq!(hi.class_of(id), g.outbound_slow(id).first().copied());
        assert_eq!(hi.address_of(id), fe.index.address(id));
        assert_eq!(hi.shallow_of(id), g.shallow_of(id));
        let Some(dom) = idom[i] else {
            assert_eq!(hi.idom[i], NONE, "{id} is unreachable");
            assert_eq!(hi.dom_pos[i], NONE);
            assert_eq!(hi.retained_set(id), &[] as &[u32]);
            assert!(!hi.is_reachable(id));
            continue;
        };
        let want = if dom == NONE { VIRTUAL_ROOT } else { dom };
        assert_eq!(hi.idom[i], want, "idom of {id}");
        assert_eq!(hi.retained[i], ret[i], "retained of {id}");
        assert_eq!(hi.subtree[i], cnt[i], "subtree of {id}");
        assert_eq!(hi.dom_order[hi.dom_pos[i] as usize], id);
        // The retained set is exactly the nodes with `id` on their dominator chain.
        let mut set: Vec<u32> = hi.retained_set(id).to_vec();
        set.sort_unstable();
        let want_set: Vec<u32> = reached
            .iter()
            .copied()
            .filter(|&w| {
                let mut d = w;
                loop {
                    if d == id {
                        return true;
                    }
                    match idom[d as usize] {
                        Some(x) if x != NONE => d = x,
                        _ => return false,
                    }
                }
            })
            .collect();
        assert_eq!(set, want_set, "retained set of {id}");
        // Inbound: reachable sources, ascending.
        let mut want_in: Vec<u32> = reached
            .iter()
            .flat_map(|&u| {
                g.outbound_slow(u)
                    .iter()
                    .filter(move |&&t| t == id)
                    .map(move |_| u)
            })
            .collect();
        want_in.sort_unstable();
        assert_eq!(hi.inbound.of(id), want_in.as_slice(), "inbound of {id}");
    }

    // Unreachable summary.
    let unreached: Vec<u32> = (0..nodes).filter(|&i| idom[i as usize].is_none()).collect();
    assert_eq!(hi.unreachable_objects, unreached.len() as u64);
    let bytes: u64 = unreached.iter().map(|&i| g.shallow_of(i).unwrap()).sum();
    assert_eq!(hi.unreachable_bytes, bytes);
    assert_eq!(
        hi.unreachable.iter().map(|u| u.objects).sum::<u64>(),
        hi.unreachable_objects
    );
    let reachable: u64 = reached.iter().map(|&i| g.shallow_of(i).unwrap()).sum();
    assert_eq!(hi.reachable_bytes, reachable);
    let top: u64 = (0..nodes)
        .filter(|&v| hi.idom[v as usize] == VIRTUAL_ROOT)
        .map(|v| hi.retained[v as usize])
        .sum();
    assert_eq!(top, reachable);
    assert_eq!(hi.roots.entries, fe.roots.entries);

    // Per-class summaries: reachable histogram, and retained size of the instances that no
    // instance of the same class dominates.
    let classes = hi.classes.len();
    let mut want_hist = vec![[0u64; 2]; classes];
    let mut want_ret = vec![0u64; classes];
    for &w in &reached {
        let c = g.outbound_slow(w)[0];
        want_hist[c as usize][0] += 1;
        want_hist[c as usize][1] += g.shallow_of(w).unwrap();
        let mut d = idom[w as usize].unwrap();
        let mut covered = false;
        while d != NONE {
            covered |= g.outbound_slow(d)[0] == c;
            d = idom[d as usize].unwrap();
        }
        if !covered {
            want_ret[c as usize] += ret[w as usize];
        }
    }
    assert_eq!(hi.reachable_histogram, want_hist);
    assert_eq!(hi.class_retained, want_ret);
}

fn assert_same_index(a: &HeapIndex, b: &HeapIndex) {
    assert_eq!(&*a.idom, &*b.idom);
    assert_eq!(&*a.retained, &*b.retained);
    assert_eq!(&*a.subtree, &*b.subtree);
    assert_eq!(&*a.dom_pos, &*b.dom_pos);
    assert_eq!(&*a.dom_order, &*b.dom_order);
    assert_eq!(&*a.outbound.targets, &*b.outbound.targets);
    assert_eq!(&*a.inbound.targets, &*b.inbound.targets);
    assert_eq!(a.unreachable, b.unreachable);
}

#[test]
fn full_pipeline_matches_naive_dominators() {
    for id in [IdSize::U4, IdSize::U8] {
        let (fe, hi) = index_of(&graph_dump(id), 1);
        check_index(&fe, &hi);
        assert!(hi.unreachable_objects > 0);
    }
    for descending in [false, true] {
        let data = multi_segment_dump(descending, 6, 40);
        let (fe, one) = index_of(&data, 1);
        check_index(&fe, &one);
        let (_, many) = index_of(&data, 4);
        assert_same_index(&one, &many);
    }
}

#[test]
fn full_pipeline_adds_the_size_of_huge_objects_to_their_dominators() {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.utf8(0x98, "[J");
    b.load_class(&LoadClass {
        class_serial: 98,
        class_id: 0x1a10,
        stack_trace_serial: 0,
        name_id: 0x98,
    });
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    plain_class(&mut b, 0x1a10, C_OBJECT);
    // 2^29 longs: 4 GiB of elements, more than a u32 shallow size holds.
    b.primitive_array_nodata(0x3_0000, 0, BasicType::Long, 1 << 29);
    b.object_array(0x2_0000, 0, C_OBJ_ARR, &[0x3_0000]);
    b.simple_root(GcRootKind::JniGlobal, 0x2_0000);
    b.end_segment();
    let data = b.finish();
    let (fe, hi) = index_of(&data, 1);
    assert_eq!(fe.graph.shallow_overflow.len(), 1);
    check_index(&fe, &hi);
    let holder = id_of(&fe, 0x2_0000);
    let big = id_of(&fe, 0x3_0000);
    let big_size = hi.shallow_of(big).unwrap();
    assert!(big_size > u64::from(u32::MAX));
    assert_eq!(
        hi.retained[holder as usize],
        hi.shallow_of(holder).unwrap() + big_size
    );
}

#[allow(clippy::too_many_lines)]
pub(crate) fn thread_names_dump() -> Vec<u8> {
    const S_NAME: u64 = 0x80;
    const S_VALUE: u64 = 0x81;
    const S_CODER: u64 = 0x82;
    const S_STRING: u64 = 0x83;
    const S_BYTES: u64 = 0x84;
    const S_CHARS: u64 = 0x85;
    const S_WORKER: u64 = 0x86;
    const C_STRING: u64 = 0x1700;
    const C_BYTES: u64 = 0x1800;
    const C_CHARS: u64 = 0x1900;
    const C_WORKER: u64 = 0x1a00;
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    for (s, c, n) in [
        (S_STRING, C_STRING, "java/lang/String"),
        (S_BYTES, C_BYTES, "[B"),
        (S_CHARS, C_CHARS, "[C"),
        (S_WORKER, C_WORKER, "Worker"),
    ] {
        b.utf8(s, n);
        b.load_class(&LoadClass {
            class_serial: u32::try_from(s).unwrap(),
            class_id: c,
            stack_trace_serial: 0,
            name_id: s,
        });
    }
    b.utf8(S_NAME, "name")
        .utf8(S_VALUE, "value")
        .utf8(S_CODER, "coder");
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    plain_class(&mut b, C_BYTES, C_OBJECT);
    plain_class(&mut b, C_CHARS, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_THREAD,
        super_class_id: C_OBJECT,
        instance_fields: &[(S_FIELD, BasicType::Int), (S_NAME, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_WORKER,
        super_class_id: C_THREAD,
        // A field called `name` in the subclass must not be taken for Thread.name.
        instance_fields: &[(S_NAME, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_STRING,
        super_class_id: C_OBJECT,
        instance_fields: &[(S_VALUE, BasicType::Object), (S_CODER, BasicType::Byte)],
        ..ClassDumpSpec::default()
    });
    let bytes =
        |s: &[u8]| -> Vec<Value> { s.iter().map(|&x| Value::Byte(x.cast_signed())).collect() };
    let latin1: Vec<u8> = vec![b'm', b'a', b'i', b'n', b'-', 0xe9];
    let utf16: Vec<u8> = "வேர்-根".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let chars: Vec<Value> = "jdk8".encode_utf16().map(Value::Char).collect();
    b.primitive_array(0x4_0000, 0, BasicType::Byte, &bytes(&latin1));
    b.primitive_array(0x4_0100, 0, BasicType::Byte, &bytes(&utf16));
    b.primitive_array(0x4_0200, 0, BasicType::Char, &chars);
    b.instance(
        0x5_0000,
        0,
        C_STRING,
        &[Value::Object(0x4_0000), Value::Byte(0)],
    );
    b.instance(
        0x5_0100,
        0,
        C_STRING,
        &[Value::Object(0x4_0100), Value::Byte(1)],
    );
    b.instance(
        0x5_0200,
        0,
        C_STRING,
        &[Value::Object(0x4_0200), Value::Byte(0)],
    );
    b.instance(
        0x6_0000,
        0,
        C_THREAD,
        &[Value::Int(1), Value::Object(0x5_0000)],
    );
    b.instance(
        0x6_0100,
        0,
        C_WORKER,
        &[
            Value::Object(0x5_0000),
            Value::Int(2),
            Value::Object(0x5_0100),
        ],
    );
    b.instance(
        0x6_0200,
        0,
        C_THREAD,
        &[Value::Int(3), Value::Object(0x5_0200)],
    );
    b.instance(0x6_0300, 0, C_THREAD, &[Value::Int(4), Value::Object(0)]);
    for (serial, t) in (1u32..).zip([0x6_0000u64, 0x6_0100, 0x6_0200, 0x6_0300]) {
        b.root(&thread_root(GcRootKind::ThreadObject, t, serial, 0));
    }
    b.end_segment();
    b.finish()
}

/// Threads named through `java.lang.String`: JDK 9+ LATIN1 and UTF16 `byte[]`, JDK 8 `char[]`,
/// and a thread subclass whose own fields come first in the instance data.
#[test]
#[allow(clippy::too_many_lines)]
fn thread_names_are_read_back_from_the_dump() {
    let data = thread_names_dump();
    let src = MemorySource::new(data.clone());
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let read = PositionalOnly(&src);
    let sources: [&dyn verne_store::DumpSource; 2] = [&src, &read];
    for from in sources {
        let mut buf = Vec::new();
        let mut name = |a: u64| hi.thread_name(from, &s, a, &mut buf).unwrap();
        assert_eq!(name(0x6_0000).as_deref(), Some("main-\u{e9}"));
        assert_eq!(name(0x6_0100).as_deref(), Some("வேர்-根"));
        assert_eq!(name(0x6_0200).as_deref(), Some("jdk8"));
        assert_eq!(name(0x6_0300), None);
        assert_eq!(name(0x4_0000), None, "not an instance");
        assert_eq!(name(C_THREAD), None, "class objects have no record");
        // `read_object` copies the record either way.
        let raw = hi.address_index.raw_id(0x5_0000).unwrap();
        let (pos, len) = hi.locate_object(from, &s, raw).unwrap().unwrap();
        assert!(hi.read_object(from, &s, raw, &mut buf).unwrap());
        let at = usize::try_from(pos).unwrap();
        assert_eq!(buf, data[at..at + usize::try_from(len).unwrap()]);
    }
}

#[test]
fn placeholder_sized_from_a_bogus_instance_size_stays_small() {
    // Found by fuzzing: a class dump declaring an instance size of 4 GiB whose superclass has
    // no CLASS_DUMP. The placeholder superclass used to get one int field per 4 bytes of the
    // declared size (a 16 GiB allocation from a 100-byte dump).
    for id in [IdSize::U4, IdSize::U8] {
        let mut b = HprofBuilder::new(id);
        b.begin_segment();
        plain_class(&mut b, C_OBJECT, 0);
        for (k, sup) in [0x1700u64, 0x1740, 0x1780].into_iter().enumerate() {
            b.class_dump(&ClassDumpSpec {
                class_id: C_FOO + 0x40 * k as u64,
                super_class_id: sup,
                instance_size: u32::MAX,
                ..ClassDumpSpec::default()
            });
        }
        let data = b.finish();
        let file_len = data.len();
        let fe = build(data, &opts(1));
        let fields: usize = fe
            .classes
            .classes
            .iter()
            .filter(|c| c.placeholder)
            .map(|c| c.fields.len())
            .sum();
        assert!(fields <= file_len / 4 + 6, "{fields} placeholder fields");
    }
}

#[test]
fn address_gcd_does_not_depend_on_unit_cuts() {
    // Found by fuzzing: pass 1 stopped refining the GCD once it reached 8 or below, so
    // `address_gcd` depended on the order the addresses came in, and so on the unit cuts.
    let mut b = HprofBuilder::new(IdSize::U4);
    b.begin_segment();
    for a in [0x100u64, 0x108, 0x10c, 0x200, 0x204] {
        b.primitive_array(a, 0, BasicType::Byte, &[Value::Byte(1)]);
    }
    let src = MemorySource::new(b.finish());
    let s = scan(&src).unwrap();
    let mut seen = Vec::new();
    for fine_unit in [DEFAULT_FINE_UNIT, 1] {
        let opts = Pass1Options {
            threads: 1,
            fine_unit,
            ..Pass1Options::default()
        };
        let p = pass1(&src, IdSize::U4, units_of(&src, &s), &opts).unwrap();
        seen.push(p.layout.address_gcd);
    }
    assert_eq!(seen, [4, 4]);
}

#[test]
fn instance_class_id_of_all_ones_is_recorded() {
    // Found by fuzzing: pass 1's cache of recent instance class ids marked empty slots with
    // u64::MAX, so an instance whose class id is 0xffff_ffff_ffff_ffff was never recorded as
    // needing a class, and pass 2 then failed with an internal error.
    let mut b = HprofBuilder::new(IdSize::U8);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    b.instance(0x4_0000, 0, u64::MAX, &[]);
    b.instance(0x4_0040, 0, 0, &[]);
    b.simple_root(GcRootKind::JniGlobal, 0x4_0000);
    let src = MemorySource::new(b.finish());
    let s = scan(&src).unwrap();
    let p = pass1(
        &src,
        IdSize::U8,
        units_of(&src, &s),
        &Pass1Options::default(),
    )
    .unwrap();
    assert_eq!(p.instance_classes, [u64::MAX, 0]);
    let fe = build_raw_graph(&src, &s, &opts(1)).unwrap();
    let class = fe.index.class_index(u64::MAX).unwrap();
    assert_eq!(edges(&fe, id_of(&fe, 0x4_0000)), [class]);
}

#[test]
fn array_placeholders_do_not_depend_on_unit_cuts() {
    // Found by fuzzing: pass 1 sorted each unit's object array class ids before merging the
    // units in order, so the order of the `unknown-class-N[]` placeholders (their class
    // indices and names) depended on where the units were cut.
    let mut b = HprofBuilder::new(IdSize::U4);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    b.object_array(0x4_0000, 0, 0x9_0000, &[]);
    b.object_array(0x4_0040, 0, 0x8_0000, &[]);
    b.object_array(0x4_0080, 0, 0x9_0000, &[0x4_0000]);
    b.simple_root(GcRootKind::JniGlobal, 0x4_0080);
    let data = b.finish();
    let mut seen = Vec::new();
    for (split_above, unit_target) in [(DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET), (16, 1)] {
        let fe = build(
            data.clone(),
            &FrontOptions {
                threads: 1,
                split_above,
                unit_target,
                ..FrontOptions::default()
            },
        );
        let order: Vec<u64> = fe
            .classes
            .classes
            .iter()
            .filter(|c| c.is_array && c.placeholder)
            .map(|c| c.address)
            .collect();
        assert_eq!(order, [0x9_0000, 0x8_0000], "units of {unit_target}");
        seen.push(fe);
    }
    assert_same_graph(&seen[0], &seen[1]);
}

#[test]
fn many_placeholder_classes_are_linear() {
    // Found by reading: every placeholder class looked up java.lang.Object by name among all
    // classes, so N instances of N distinct undumped classes took O(N^2) string compares.
    let n = 200_000u64;
    let mut b = HprofBuilder::new(IdSize::U4);
    // No java.lang.Object, so each lookup scanned the whole table.
    b.begin_segment();
    for k in 0..n {
        b.instance(0x100_0000 + k * 16, 0, 0x4000_0000 + k * 8, &[]);
    }
    let t = std::time::Instant::now();
    let fe = build(b.finish(), &opts(1));
    assert_eq!(u64::from(fe.classes.placeholders), n + 2);
    assert!(fe.classes.classes.iter().all(|c| c.super_address == 0));
    // Well under a second on a quiet machine; the quadratic lookup took over 100 s there. The
    // bound leaves room for a loaded one (10.9 s was seen at a load average of 40).
    assert!(
        t.elapsed().as_secs() < 60,
        "{n} placeholders in {:?}",
        t.elapsed()
    );
}

// ---------------------------------------------------------------------------------------------
// Size caps.

/// One instance of `Foo` at each address, after the usual classes.
fn instances_at(addrs: impl IntoIterator<Item = u64>) -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_FOO, C_OBJECT);
    for a in addrs {
        b.instance(a, 0, C_FOO, &[]);
    }
    b.end_segment();
    b.finish()
}

fn pass1_of(data: Vec<u8>, threads: usize) -> Result<Pass1, IndexError> {
    let src = MemorySource::new(data);
    let s = scan(&src).unwrap();
    let opts = Pass1Options {
        threads,
        ..Pass1Options::default()
    };
    pass1(&src, IdSize::U8, units_of(&src, &s), &opts)
}

#[test]
fn scattered_addresses_are_refused_before_the_address_index_grows() {
    const MIB: u64 = 1 << 20;
    // 8-byte granule: about 20 KiB of index per 1 MiB chunk, so 4,000 chunks pass 64 MiB while
    // the dump is 100 KiB.
    for threads in [1, 3] {
        let err = pass1_of(instances_at((1..=4_000).map(|i| i * MIB)), threads);
        match err {
            Err(IndexError::AddressIndexTooLarge { chunks, bytes, cap }) => {
                assert_eq!(cap, MIN_SIZE_CAP);
                assert!(bytes > cap, "{bytes} <= {cap}");
                assert!(chunks > 3_000, "{chunks}");
            }
            other => panic!("{:?}", other.map(|p| p.bitmap.chunks())),
        }
    }
    // An odd address makes the granule one byte: eight times the index per chunk.
    let odd = (1..=500).map(|i| i * MIB).chain([1_000 * MIB + 1]);
    assert!(matches!(
        pass1_of(instances_at(odd), 1),
        Err(IndexError::AddressIndexTooLarge { .. })
    ));
    // Below the cap the same shape builds.
    let p = pass1_of(instances_at((1..=2_000).map(|i| i * MIB)), 3).unwrap();
    assert_eq!(p.bitmap.chunks(), 2_000);
    assert_eq!(p.bitmap.len(), 2_000);

    // Eight segments over the same 2,500 chunks: 20,000 chunk bitmaps in all, past the cap, but
    // 2,500 distinct, below it. Units merge early to stay under the cap, and the index builds.
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_FOO, C_OBJECT);
    b.end_segment();
    for k in 0..8u64 {
        b.begin_segment();
        for i in 1..=2_500u64 {
            b.instance(i * MIB + k * 16, 0, C_FOO, &[]);
        }
        b.end_segment();
    }
    let data = b.finish();
    for threads in [1, 4] {
        let p = pass1_of(data.clone(), threads).unwrap();
        assert_eq!(p.bitmap.chunks(), 2_500);
        assert_eq!(p.bitmap.len(), 20_000);
    }
}

#[test]
fn many_chunks_in_one_unit_are_found_in_constant_time() {
    // Addresses that revisit 20,000 chunks in turn. A linear chunk search scanned every chunk
    // seen so far on each change of chunk: quadratic, 0.25 s here and 25 s at 200,000 chunks.
    const MIB: u64 = 1 << 20;
    let addrs = (0..2u64).flat_map(|k| (1..=20_000u64).map(move |i| i * MIB + k * 64));
    let mut f = FragmentBuilder::new(3);
    for a in addrs {
        f.insert(a);
    }
    assert_eq!(f.duplicates, 0);
    let mut m = FragmentMerger::default();
    m.add(f.take());
    assert_eq!(m.chunks(), 20_000);
}

/// A dump with a chain of `depth` classes, each a subclass of the one before, under a root class
/// with `root_refs` reference fields; every chain class adds one reference field.
fn class_chain_dump(depth: u64, root_refs: u16) -> Vec<u8> {
    const S_F: u64 = 0x90;
    const C_ROOT: u64 = 0x10_0000;
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.utf8(S_F, "f");
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    let root_fields = vec![(S_F, BasicType::Object); usize::from(root_refs)];
    b.class_dump(&ClassDumpSpec {
        class_id: C_ROOT,
        super_class_id: C_OBJECT,
        instance_size: u32::from(root_refs) * 8,
        instance_fields: &root_fields,
        ..ClassDumpSpec::default()
    });
    for i in 1..=depth {
        b.class_dump(&ClassDumpSpec {
            class_id: C_ROOT + i * 0x10,
            super_class_id: C_ROOT + (i - 1) * 0x10,
            instance_size: (u32::from(root_refs) + u32::try_from(i).unwrap()) * 8,
            instance_fields: &[(S_F, BasicType::Int), (S_F, BasicType::Object)],
            ..ClassDumpSpec::default()
        });
    }
    b.end_segment();
    b.finish()
}

#[test]
fn deep_class_chains_get_the_layouts_of_their_whole_chain() {
    let fe = build(class_chain_dump(2_000, 3), &opts(2));
    let map = fe.classes.address_map();
    for i in [0u32, 1, 2, 1_000, 2_000] {
        let c = map.get(0x10_0000 + u64::from(i) * 0x10).unwrap();
        let info = fe.classes.get(c).unwrap();
        // Own int then reference, for each class from this one up; then the root's three.
        let mut want = Vec::new();
        for k in 0..i {
            want.push(k * 12 + 4);
        }
        want.extend([0, 8, 16].map(|o| o + i * 12));
        assert_eq!(fe.classes.ref_offsets(c), want, "class {i}");
        assert_eq!(info.field_bytes, i * 12 + 24, "class {i}");
    }
}

#[test]
fn planning_reports_a_sub_record_longer_than_the_window() {
    // A class dump of 590 KB: planning through a 4 KiB window cannot see where it ends, which is
    // a window too small, not a truncated dump.
    let src = PositionalOnly(MemorySource::new(class_chain_dump(1, u16::MAX)));
    let s = scan(&src).unwrap();
    let small = UnitOptions {
        window: 4096,
        split_above: 0,
        unit_target: 1,
    };
    assert!(matches!(
        plan_units(&src, IdSize::U8, &s.segments, &small),
        Err(IndexError::SubRecordTooLarge { window: 4096, .. })
    ));
    let big = UnitOptions {
        split_above: 0,
        unit_target: 1,
        ..UnitOptions::default()
    };
    assert!(
        plan_units(&src, IdSize::U8, &s.segments, &big)
            .unwrap()
            .len()
            > 1
    );
}

#[test]
fn class_layouts_past_the_cap_are_refused_before_they_are_built() {
    // 300 classes under a class with 65,535 reference fields: 20 million offsets, 79 MB of
    // layouts from a 700 KB dump (200,000 classes would take 50 GB).
    let data = class_chain_dump(300, u16::MAX);
    let src = MemorySource::new(data);
    let s = scan(&src).unwrap();
    match build_raw_graph(&src, &s, &opts(1)) {
        Err(IndexError::ClassLayoutTooLarge {
            offsets,
            bytes,
            cap,
        }) => {
            assert_eq!(offsets, 301 * 65_535 + 300 * 301 / 2);
            assert_eq!(bytes, offsets * 4);
            assert_eq!(cap, MIN_SIZE_CAP);
        }
        other => panic!("{:?}", other.map(|fe| fe.classes.len())),
    }
    // 200 classes stay below it.
    let fe = build(class_chain_dump(200, u16::MAX), &opts(1));
    let last = fe
        .classes
        .address_map()
        .get(0x10_0000 + 200 * 0x10)
        .unwrap();
    assert_eq!(fe.classes.ref_offsets(last).len(), 200 + 65_535);
}

#[test]
fn dumps_over_the_object_limit_are_refused_before_the_graph_is_built() {
    let data = class_chain_dump(5, 1);
    let n = u64::from(build(data.clone(), &opts(1)).index.len());
    let src = MemorySource::new(data);
    let s = scan(&src).unwrap();
    let limit = |max| FrontOptions {
        max_objects: Some(max),
        ..opts(1)
    };
    assert_eq!(
        u64::from(build_raw_graph(&src, &s, &limit(n)).unwrap().index.len()),
        n
    );
    match build_raw_graph(&src, &s, &limit(n - 1)) {
        Err(IndexError::ObjectLimit { objects, max }) => {
            assert_eq!((objects, max), (n, n - 1));
        }
        other => panic!("{:?}", other.map(|fe| fe.index.len())),
    }
    let io = IndexOptions {
        front: limit(n - 1),
        ..IndexOptions::default()
    };
    let mut stages = Vec::new();
    assert!(matches!(
        build_index(&src, &s, &io, &mut |st| stages.push(st)),
        Err(IndexError::ObjectLimit { .. })
    ));
    assert_eq!(stages, ["front"]);
}

#[test]
fn class_cycles_are_reported() {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, 0x5000, 0x5010);
    plain_class(&mut b, 0x5010, 0x5020);
    plain_class(&mut b, 0x5020, 0x5000);
    plain_class(&mut b, 0x5030, 0x5020);
    b.end_segment();
    let src = MemorySource::new(b.finish());
    let s = scan(&src).unwrap();
    assert!(matches!(
        build_raw_graph(&src, &s, &opts(1)),
        Err(IndexError::ClassCycle { .. })
    ));
}

#[test]
fn many_huge_objects_under_a_deep_dominator_chain() {
    // A chain of 3,000 arrays, each holding the next and a 4 GiB Android no-data array: the
    // extras used to be added along the whole chain once per huge object (4.5 million steps
    // here, quadratic in the dump's size); now each chain object is visited once.
    const DEPTH: u64 = 3_000;
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.utf8(0x98, "[J");
    b.load_class(&LoadClass {
        class_serial: 98,
        class_id: 0x1a10,
        stack_trace_serial: 0,
        name_id: 0x98,
    });
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_CLASS, C_OBJECT);
    plain_class(&mut b, C_LOADER, C_OBJECT);
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    plain_class(&mut b, 0x1a10, C_OBJECT);
    let holder = |i: u64| 0x100_0000 + i * 0x40;
    let big = |i: u64| 0x900_0000 + i * 0x40;
    for i in 0..DEPTH {
        let next = if i + 1 < DEPTH { holder(i + 1) } else { 0 };
        b.object_array(holder(i), 0, C_OBJ_ARR, &[next, big(i)]);
        b.primitive_array_nodata(big(i), 0, BasicType::Long, 1 << 29);
    }
    b.simple_root(GcRootKind::JniGlobal, holder(0));
    b.end_segment();
    let data = b.finish();
    let (fe, hi) = index_of(&data, 2);
    assert_eq!(fe.graph.shallow_overflow.len() as u64, DEPTH);
    let huge = hi.shallow_of(id_of(&fe, big(0))).unwrap();
    for i in [0, 1, DEPTH / 2, DEPTH - 1] {
        let h = id_of(&fe, holder(i));
        let below = DEPTH - i;
        assert_eq!(
            hi.retained[h as usize],
            below * (huge + hi.shallow_of(h).unwrap()),
            "holder {i}"
        );
    }
}

/// Checkpoint location agrees with the walk of the object's unit for every object: object
/// counts around multiples of [`CHECKPOINT`], several segments (so the walk crosses segment
/// headers), GC roots between objects, tiny units, 1, 2 and 8 workers, through a slice and
/// through positional reads.
#[test]
fn checkpoints_locate_every_object() {
    let k = CHECKPOINT;
    for (segments, per) in [
        (1, 1),
        (1, k - 1),
        (1, k),
        (1, k + 1),
        (2, k),
        (3, 2 * k - 1),
        (3, 2 * k + 1),
        (5, k / 2 + 1),
        (12, 300),
    ] {
        let data = multi_segment_dump(false, segments, per);
        let src = MemorySource::new(data);
        let s = scan(&src).unwrap();
        let read = PositionalOnly(&src);
        for (threads, fine_unit) in [(1, DEFAULT_FINE_UNIT), (2, 200), (8, 64)] {
            let io = IndexOptions {
                front: FrontOptions {
                    threads,
                    fine_unit,
                    ..FrontOptions::default()
                },
                ..IndexOptions::default()
            };
            let hi = build_index(&src, &s, &io, &mut |_| {}).unwrap();
            let view = hi.view(&s.strings).unwrap();
            let classes = hi.address_index.class_count();
            let objects = u64::from(hi.address_index.system_loader() - classes);
            assert_eq!(objects, segments * per);
            let what = format!("{segments}x{per}, {threads} workers, units of {fine_unit}");
            assert_eq!(view.checkpoints.len() as u64, objects.div_ceil(k), "{what}");
            if fine_unit < DEFAULT_FINE_UNIT && per > 2 {
                assert!(
                    view.units.len() > usize::try_from(segments).unwrap(),
                    "{what}"
                );
            }
            for (j, &at) in view.checkpoints.iter().enumerate() {
                let raw = classes + u32::try_from(j as u64 * k).unwrap();
                let walked = view.locate_object_by_unit(&src, raw).unwrap().unwrap();
                assert_eq!(at, walked.0, "{what}: checkpoint {j}");
            }
            let sources: [(&dyn verne_store::DumpSource, &str); 2] =
                [(&src, "slice"), (&read, "positional")];
            for (from, how) in sources {
                let mut locator = ObjectLocator::new();
                for raw in 0..=hi.objects {
                    let want = view.locate_object_by_unit(from, raw).unwrap();
                    assert_eq!(
                        want.is_some(),
                        raw >= classes && u64::from(raw - classes.min(raw)) < objects
                    );
                    assert_eq!(
                        view.locate_object(from, raw).unwrap(),
                        want,
                        "{what} {how} {raw}"
                    );
                    assert_eq!(
                        locator.locate(&view, from, raw).unwrap(),
                        want,
                        "{what} {how} {raw}"
                    );
                }
            }
        }
    }
}

/// The record pass visits every instance and array exactly once, with its class and its whole
/// record, for 1, 2 and 8 workers, tiny units, a slice and positional reads with windows
/// smaller than some records; selecting classes visits only their instances.
#[test]
fn record_pass_visits_every_object_once() {
    use std::sync::Mutex;
    for data in [
        multi_segment_dump(false, 12, 300),
        multi_segment_dump(true, 3, 70),
        large_objects_dump(false),
        large_objects_dump(true),
        graph_dump(IdSize::U4),
    ] {
        let src = MemorySource::new(data.clone());
        let s = scan(&src).unwrap();
        let read = PositionalOnly(&src);
        for (threads, fine_unit) in [(1, DEFAULT_FINE_UNIT), (2, 500), (8, 64)] {
            let io = IndexOptions {
                front: FrontOptions {
                    threads,
                    fine_unit,
                    ..FrontOptions::default()
                },
                ..IndexOptions::default()
            };
            let hi = build_index(&src, &s, &io, &mut |_| {}).unwrap();
            let view = hi.view(&s.strings).unwrap();
            let classes = view.address_index.class_count();
            let loader = view.address_index.system_loader();
            let sources: [(&dyn verne_store::DumpSource, u64); 3] = [
                (&src, DEFAULT_WINDOW),
                (&read, DEFAULT_WINDOW),
                (&read, 700),
            ];
            for (from, window) in sources {
                let opts = RecordOptions { threads, window };
                let seen = Mutex::new(vec![0u32; hi.objects as usize]);
                let states = for_each_record(
                    &view,
                    from,
                    None,
                    None,
                    &opts,
                    || 0u64,
                    |n, r| {
                        *n += 1;
                        assert_eq!(Some(r.class), view.class_of(r.id), "class of {}", r.id);
                        let (at, len) = view.locate_object(&src, r.id).unwrap().unwrap();
                        assert_eq!(r.offset, at);
                        let at = usize::try_from(at).unwrap();
                        assert_eq!(r.bytes, &data[at..at + usize::try_from(len).unwrap()]);
                        seen.lock().unwrap()[r.id as usize] += 1;
                        Ok(())
                    },
                )
                .unwrap();
                assert!(!states.is_empty() && states.len() <= threads.max(1));
                let seen = seen.into_inner().unwrap();
                for (id, &n) in (0u32..).zip(&seen) {
                    let want = u32::from(id >= classes && id < loader);
                    assert_eq!(n, want, "object {id}, {threads} workers, window {window}");
                }
                assert_eq!(states.iter().sum::<u64>(), u64::from(loader - classes));

                // One class: only its instances, as many as the histogram counts.
                let class = view.class_of(loader - 1).unwrap();
                let mut flags = vec![false; view.classes.len()];
                flags[class as usize] = true;
                let counts = for_each_record(
                    &view,
                    from,
                    Some(&flags),
                    None,
                    &opts,
                    || 0u64,
                    |n, r| {
                        assert_eq!(r.class, class);
                        *n += 1;
                        Ok(())
                    },
                )
                .unwrap();
                let class_objects = u64::from(class == view.classes.java_lang_class)
                    * u64::from(classes)
                    + u64::from(class == view.classes.java_lang_class_loader);
                assert_eq!(
                    counts.iter().sum::<u64>(),
                    view.histogram.instances(class) - class_objects
                );
            }
        }
    }
}

/// An error of the visitor stops the pass and is returned.
#[test]
fn record_pass_returns_the_visitors_error() {
    let src = MemorySource::new(multi_segment_dump(false, 4, 100));
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let view = hi.view(&s.strings).unwrap();
    for threads in [1, 3] {
        let err = for_each_record(
            &view,
            &src,
            None,
            None,
            &RecordOptions {
                threads,
                ..RecordOptions::default()
            },
            || (),
            |(), r| {
                if r.id % 50 == 7 {
                    Err(IndexError::Internal("stop"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(matches!(err, IndexError::Internal("stop")), "{err}");
    }
}

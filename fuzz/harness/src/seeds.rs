//! Seed dumps: small valid files of several shapes, made with the `testkit` builder so that no
//! binary file is committed. `cargo run -p verne-fuzz-harness --bin seeds` writes them out.

use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{
    BasicType, GcRoot, GcRootKind, IdSize, LoadClass, StackFrame, StartThread, Value, Version, tag,
};

const S_OBJECT: u64 = 0x101;
const S_CLASS: u64 = 0x102;
const S_LOADER: u64 = 0x103;
const S_FOO: u64 = 0x104;
const S_THREAD: u64 = 0x105;
const S_OBJ_ARR: u64 = 0x106;
const S_INT_ARR: u64 = 0x107;
const S_STRING: u64 = 0x108;
const S_FIELD: u64 = 0x110;
const S_VALUE: u64 = 0x111;

const C_OBJECT: u64 = 0x1_0000;
const C_CLASS: u64 = 0x1_0040;
const C_LOADER: u64 = 0x1_0080;
const C_FOO: u64 = 0x1_00c0;
const C_THREAD: u64 = 0x1_0100;
const C_OBJ_ARR: u64 = 0x1_0140;
const C_INT_ARR: u64 = 0x1_0180;
const C_STRING: u64 = 0x1_01c0;

const LOADER: u64 = 0x2_0000;
const FOO0: u64 = 0x2_0040;
const FOO1: u64 = 0x2_0080;
const FOO2: u64 = 0x2_00c0;
const THREAD: u64 = 0x2_0100;
const OBJ_ARR: u64 = 0x2_0140;
const INT_ARR: u64 = 0x2_0180;
const NAME: u64 = 0x2_01c0;
const NAME_CHARS: u64 = 0x2_0200;

fn names(b: &mut HprofBuilder) {
    for (s, c, n) in [
        (S_OBJECT, C_OBJECT, "java/lang/Object"),
        (S_CLASS, C_CLASS, "java/lang/Class"),
        (S_LOADER, C_LOADER, "java/lang/ClassLoader"),
        (S_FOO, C_FOO, "Foo"),
        (S_THREAD, C_THREAD, "java/lang/Thread"),
        (S_OBJ_ARR, C_OBJ_ARR, "[Ljava/lang/Object;"),
        (S_INT_ARR, C_INT_ARR, "[I"),
        (S_STRING, C_STRING, "java/lang/String"),
    ] {
        b.utf8(s, n);
        b.load_class(&LoadClass {
            class_serial: u32::try_from(s).unwrap_or(0),
            class_id: c,
            stack_trace_serial: 0,
            name_id: s,
        });
    }
    b.utf8(S_FIELD, "f").utf8(S_VALUE, "value");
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

/// Classes, objects and roots in three segments; thread roots, statics, unresolved references.
fn graph(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    b.stack_frame(&StackFrame {
        frame_id: 0x900,
        method_name_id: S_FIELD,
        method_signature_id: S_FIELD,
        source_file_id: 0,
        class_serial: 1,
        line: 3,
    });
    b.stack_trace(1, 1, &[0x900]);
    b.start_thread(&StartThread {
        thread_serial: 1,
        thread_id: THREAD,
        stack_trace_serial: 1,
        name_id: S_FIELD,
        group_name_id: 0,
        parent_group_name_id: 0,
    });
    let statics = [
        (S_FIELD, Value::Object(FOO1)),
        (S_FIELD, Value::Object(0x7777_0000)),
        (S_FIELD, Value::Int(5)),
        (S_FIELD, Value::Long(-1)),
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
        constant_pool: &[(1, Value::Int(9)), (2, Value::Object(FOO0))],
        static_fields: &statics,
        instance_fields: FOO_FIELDS,
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_THREAD,
        super_class_id: C_OBJECT,
        class_loader_id: 0xdead_0000,
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_STRING,
        super_class_id: C_OBJECT,
        instance_size: 8,
        instance_fields: &[(S_VALUE, BasicType::Object), (S_FIELD, BasicType::Int)],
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
            Value::Object(0x7777_0000),
            Value::Int(0),
            Value::Object(C_FOO),
        ],
    );
    b.instance(THREAD, 0, C_THREAD, &[Value::Object(NAME)]);
    b.object_array(
        OBJ_ARR,
        0,
        C_OBJ_ARR,
        &[FOO0, 0, C_OBJECT, 0x8888_0000, FOO1 + 8],
    );
    b.primitive_array(
        INT_ARR,
        0,
        BasicType::Int,
        &[Value::Int(1), Value::Int(2), Value::Int(3)],
    );
    b.instance(
        NAME,
        0,
        C_STRING,
        &[Value::Object(NAME_CHARS), Value::Int(0)],
    );
    b.primitive_array(
        NAME_CHARS,
        0,
        BasicType::Byte,
        &[Value::Byte(0x6d), Value::Byte(0x61)],
    );

    b.begin_segment();
    b.simple_root(GcRootKind::StickyClass, C_OBJECT);
    b.root(&thread_root(GcRootKind::JavaFrame, FOO1, 1, 0));
    b.root(&thread_root(GcRootKind::ThreadObject, THREAD, 1, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, FOO2, 1, 0));
    b.root(&thread_root(GcRootKind::JniLocal, INT_ARR, 1, 2));
    b.root(&thread_root(GcRootKind::NativeStack, FOO0, 1, 0));
    b.root(&thread_root(GcRootKind::ThreadBlock, FOO0, 1, 0));
    b.root(&thread_root(GcRootKind::ThreadObject, 0x6666_0000, 2, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, FOO1, 2, 0));
    b.simple_root(GcRootKind::JniGlobal, FOO0);
    b.simple_root(GcRootKind::MonitorUsed, OBJ_ARR);
    b.simple_root(GcRootKind::Unknown, 0x5555_0000);
    b.end_segment().end_thread(1).heap_dump_end();
    b.finish()
}

/// 8-byte ids with object arrays spaced for 4-byte references (MAT's compressed-oops probe).
fn compressed() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_size: 8,
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    // 16 + 4 * 4 = 32 bytes apart: inside the span 8-byte references would need.
    let base = 0x8_0000_0000u64;
    for k in 0..4u64 {
        let a = base + k * 32;
        b.object_array(a, 0, C_OBJ_ARR, &[base, a, 0, base + 0x1000]);
    }
    b.instance(base + 0x1000, 0, C_FOO, &[Value::Object(base)]);
    b.simple_root(GcRootKind::JniGlobal, base);
    b.simple_root(GcRootKind::StickyClass, C_FOO);
    b.end_segment().heap_dump_end();
    b.finish()
}

/// `JAVA PROFILE 1.0.1` with one legacy `HEAP_DUMP` record holding everything.
fn legacy(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::with_header(Version::V1_0_1, id, 1_700_000_000_000);
    names(&mut b);
    b.begin_heap_dump();
    plain_class(&mut b, C_OBJECT, 0);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_size: 20,
        instance_fields: FOO_FIELDS,
        ..ClassDumpSpec::default()
    });
    b.instance(
        FOO0,
        0,
        C_FOO,
        &[Value::Object(FOO1), Value::Int(1), Value::Object(FOO0)],
    );
    b.instance(
        FOO1,
        0,
        C_FOO,
        &[Value::Object(0), Value::Int(2), Value::Object(FOO0)],
    );
    // A payload longer than the smallest read window.
    let big: Vec<Value> = (0..200).map(Value::Int).collect();
    b.primitive_array(INT_ARR, 0, BasicType::Int, &big);
    let elems: Vec<u64> = (0..100)
        .map(|i| if i % 2 == 0 { FOO0 } else { FOO1 })
        .collect();
    b.object_array(OBJ_ARR, 0, C_OBJ_ARR, &elems);
    b.simple_root(GcRootKind::JniGlobal, FOO0);
    b.simple_root(GcRootKind::JniGlobal, OBJ_ARR);
    b.end_segment();
    b.finish()
}

/// Instances and arrays whose classes have no `CLASS_DUMP`; a dumped class whose superclass is
/// missing; every primitive array type without a name.
fn placeholders(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    b.begin_segment();
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: 0x9_0000,
        instance_size: 24,
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.instance(
        0x3_0000,
        0,
        C_FOO,
        &[Value::Object(0x3_0040), Value::Long(0), Value::Long(0)],
    );
    b.instance(
        0x3_0040,
        0,
        0x9_1000,
        &[Value::Int(1), Value::Short(2), Value::Byte(3)],
    );
    b.object_array(0x3_0080, 0, 0x9_2000, &[0x3_0000, 0x3_0040]);
    let prims = [
        (BasicType::Boolean, Value::Boolean(true)),
        (BasicType::Char, Value::Char(65)),
        (BasicType::Float, Value::Float(1.5)),
        (BasicType::Double, Value::Double(2.5)),
        (BasicType::Byte, Value::Byte(-1)),
        (BasicType::Short, Value::Short(-2)),
        (BasicType::Int, Value::Int(-3)),
        (BasicType::Long, Value::Long(-4)),
    ];
    for (k, (ty, v)) in (0u64..).zip(prims) {
        b.primitive_array(0x3_1000 + k * 0x40, 0, ty, &[v, v]);
    }
    b.simple_root(GcRootKind::JniGlobal, 0x3_0080);
    b.end_segment();
    b.finish()
}

/// Metadata records of every kind, an unknown tag and no heap at all.
fn metadata(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    b.utf8_bytes(0x120, &[0xc0, 0x80, 0xff]);
    b.unload_class(3);
    b.stack_frame(&StackFrame {
        frame_id: 0x900,
        method_name_id: S_FIELD,
        method_signature_id: S_VALUE,
        source_file_id: S_FOO,
        class_serial: 4,
        line: -3,
    });
    b.stack_trace(7, 1, &[0x900, 0x900]);
    b.stack_trace(8, 2, &[]);
    b.start_thread(&StartThread {
        thread_serial: 5,
        thread_id: 0x44,
        stack_trace_serial: 7,
        name_id: S_FIELD,
        group_name_id: S_VALUE,
        parent_group_name_id: 0,
    });
    b.end_thread(5);
    b.record(tag::HEAP_SUMMARY, &[0; 24]);
    b.record(0x77, &[1, 2, 3]);
    b.heap_dump_end();
    b.finish()
}

/// `JAVA PROFILE 1.0.3` with Android sub-records.
fn android() -> Vec<u8> {
    let mut b = HprofBuilder::with_header(Version::V1_0_3, IdSize::U4, 0);
    names(&mut b);
    b.begin_heap_dump();
    b.heap_dump_info(1, S_FIELD);
    plain_class(&mut b, C_OBJECT, 0);
    b.primitive_array_nodata(0x4_0000, 0, BasicType::Int, 7);
    b.primitive_array(0x4_0040, 0, BasicType::Short, &[Value::Short(1)]);
    b.heap_dump_info(2, S_VALUE);
    for (k, kind) in (0u64..).zip([
        GcRootKind::InternedString,
        GcRootKind::Finalizing,
        GcRootKind::Debugger,
        GcRootKind::ReferenceCleanup,
        GcRootKind::VmInternal,
        GcRootKind::Unreachable,
    ]) {
        b.simple_root(kind, 0x4_0000 + (k % 2) * 0x40);
    }
    b.root(&thread_root(GcRootKind::JniMonitor, 0x4_0000, 1, 3));
    b.end_segment().heap_dump_end();
    b.finish()
}

/// Objects in descending address order over several segments (the permutation path).
fn descending(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_size: 4,
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    for seg in 0..3u64 {
        b.begin_segment();
        for k in 0..6u64 {
            let a = 0x10_0000 - (seg * 6 + k) * 0x18;
            let next = if k == 0 { 0 } else { a + 0x18 };
            b.instance(a, 0, C_FOO, &[Value::Object(next)]);
        }
    }
    b.begin_segment();
    b.simple_root(GcRootKind::JniGlobal, 0x10_0000);
    b.end_segment();
    b.finish()
}

/// A deep superclass chain with fields at every level.
fn hierarchy(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    let mut sup = C_OBJECT;
    for k in 0..8u64 {
        let c = 0x5_0000 + k * 0x40;
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            instance_size: u32::try_from(id.bytes()).unwrap_or(8)
                * u32::try_from(k + 1).unwrap_or(1),
            instance_fields: &[(S_FIELD, BasicType::Object)],
            static_fields: &[(S_FIELD, Value::Object(c))],
            ..ClassDumpSpec::default()
        });
        sup = c;
    }
    let fields: Vec<Value> = (0..8).map(|_| Value::Object(0x6_0000)).collect();
    b.instance(0x6_0000, 0, sup, &fields);
    b.simple_root(GcRootKind::StickyClass, sup);
    b.end_segment();
    b.finish()
}

/// Shapes for the leak report: threads with and without stack traces, a trace serial that
/// points nowhere, frames with bogus class serials and frame numbers past the trace, a linked
/// list that drains memory and one array that retains most of the heap.
fn threads(id: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    for (frame, class_serial) in [(0x900u64, 1u32), (0x901, 999), (0x902, 0)] {
        b.stack_frame(&StackFrame {
            frame_id: frame,
            method_name_id: S_FIELD,
            method_signature_id: 0x5555,
            source_file_id: 0,
            class_serial,
            line: -1,
        });
    }
    b.stack_trace(1, 1, &[0x900, 0x901, 0x902, 0x903]);
    b.stack_trace(2, 2, &[]);
    for (serial, thread, trace) in [(1u32, THREAD, 1u32), (2, 0x2_1000, 2), (3, 0x2_1040, 77)] {
        b.start_thread(&StartThread {
            thread_serial: serial,
            thread_id: thread,
            stack_trace_serial: trace,
            name_id: S_FIELD,
            group_name_id: 0,
            parent_group_name_id: 0,
        });
    }
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    b.class_dump(&ClassDumpSpec {
        class_id: C_THREAD,
        super_class_id: C_OBJECT,
        instance_size: 2 * u32::try_from(id.bytes()).unwrap_or(8),
        instance_fields: &[(S_FIELD, BasicType::Object), (S_VALUE, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_FOO,
        super_class_id: C_OBJECT,
        instance_size: u32::try_from(id.bytes()).unwrap_or(8),
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_STRING,
        super_class_id: C_OBJECT,
        instance_size: u32::try_from(id.bytes()).unwrap_or(8),
        instance_fields: &[(S_VALUE, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    b.begin_segment();
    // Thread 1 holds a linked list of Foo, thread 2 a big array, thread 3 nothing.
    b.instance(
        THREAD,
        0,
        C_THREAD,
        &[Value::Object(0x3_0000), Value::Object(NAME)],
    );
    b.instance(
        0x2_1000,
        0,
        C_THREAD,
        &[Value::Object(INT_ARR), Value::Object(0)],
    );
    b.instance(
        0x2_1040,
        0,
        C_THREAD,
        &[Value::Object(THREAD), Value::Object(0x1234)],
    );
    for k in 0..12u64 {
        let next = if k == 11 {
            0
        } else {
            0x3_0000 + (k + 1) * 0x20
        };
        b.instance(0x3_0000 + k * 0x20, 0, C_FOO, &[Value::Object(next)]);
    }
    b.instance(NAME, 0, C_STRING, &[Value::Object(NAME_CHARS)]);
    b.primitive_array(
        NAME_CHARS,
        0,
        BasicType::Char,
        &[Value::Char(0x61), Value::Char(0x62)],
    );
    let big: Vec<Value> = (0..300).map(Value::Int).collect();
    b.primitive_array(INT_ARR, 0, BasicType::Int, &big);
    b.object_array(OBJ_ARR, 0, C_OBJ_ARR, &[THREAD, THREAD, 0x3_0040]);
    b.begin_segment();
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: THREAD,
        thread_serial: Some(1),
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: Some(1),
    });
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: 0x2_1000,
        thread_serial: Some(2),
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: Some(77),
    });
    b.root(&thread_root(GcRootKind::JavaFrame, 0x3_0000, 1, 0));
    b.root(&thread_root(GcRootKind::JavaFrame, 0x3_0080, 1, 9));
    b.root(&thread_root(GcRootKind::JavaFrame, INT_ARR, 2, u32::MAX));
    b.root(&thread_root(GcRootKind::JniLocal, OBJ_ARR, 1, 2));
    b.root(&thread_root(GcRootKind::JavaFrame, 0x2_1040, 3, 0));
    b.simple_root(GcRootKind::JniGlobal, 0x2_1040);
    b.end_segment().heap_dump_end();
    b.finish()
}

/// Instances one per 1 MiB address range: 9 MB of address index from an 11 KB file. A mutant
/// with one odd address (a one-byte granule) would need 74 MB, past the 64 MiB cap.
fn scattered(id: IdSize) -> Vec<u8> {
    const MIB: u64 = 1 << 20;
    let mut b = HprofBuilder::new(id);
    names(&mut b);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_FOO, C_OBJECT);
    for i in 1..=450u64 {
        b.instance(i * MIB, 0, C_FOO, &[]);
    }
    b.simple_root(GcRootKind::JniGlobal, MIB);
    b.end_segment();
    b.finish()
}

/// A 300-class chain under a class with 2,000 reference fields: every class repeats its
/// chain's layout, 600,000 offsets in all.
fn wide_hierarchy() -> Vec<u8> {
    let id = IdSize::U4;
    let mut b = HprofBuilder::new(id);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    let root = 0x5_0000;
    let fields = vec![(S_FIELD, BasicType::Object); 2_000];
    b.class_dump(&ClassDumpSpec {
        class_id: root,
        super_class_id: C_OBJECT,
        instance_size: 8_000,
        instance_fields: &fields,
        ..ClassDumpSpec::default()
    });
    let mut sup = root;
    for k in 1..=300u64 {
        let c = root + k * 0x40;
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            instance_size: 8_000 + u32::try_from(k).unwrap_or(0) * 4,
            instance_fields: &[(S_FIELD, BasicType::Object)],
            ..ClassDumpSpec::default()
        });
        sup = c;
    }
    let values: Vec<Value> = (0..2_300).map(|_| Value::Object(0x20_0000)).collect();
    b.instance(0x20_0000, 0, sup, &values);
    b.simple_root(GcRootKind::JniGlobal, 0x20_0000);
    b.end_segment();
    b.finish()
}

/// A chain of 500 arrays, each holding the next and an Android no-data array of 4 GiB: every
/// huge object adds to the retained size of the whole chain above it.
fn huge_chain() -> Vec<u8> {
    const LONGS: u64 = 0x1_01f0;
    let mut b = HprofBuilder::new(IdSize::U4);
    names(&mut b);
    b.utf8(0x120, "[J");
    b.load_class(&LoadClass {
        class_serial: 0x120,
        class_id: LONGS,
        stack_trace_serial: 0,
        name_id: 0x120,
    });
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    plain_class(&mut b, C_OBJ_ARR, C_OBJECT);
    plain_class(&mut b, LONGS, C_OBJECT);
    let holder = |i: u64| 0x10_0000 + i * 0x20;
    let big = |i: u64| 0x80_0000 + i * 0x20;
    for i in 0..500 {
        let next = if i + 1 < 500 { holder(i + 1) } else { 0 };
        b.object_array(holder(i), 0, C_OBJ_ARR, &[next, big(i)]);
        b.primitive_array_nodata(big(i), 0, BasicType::Long, 1 << 29);
    }
    b.simple_root(GcRootKind::JniGlobal, holder(0));
    b.end_segment();
    b.finish()
}

/// Edge cases of the empty heap.
fn empty() -> Vec<Vec<u8>> {
    let header_only = HprofBuilder::new(IdSize::U8).finish();
    let mut b = HprofBuilder::new(IdSize::U4);
    b.begin_segment().end_segment().heap_dump_end();
    let empty_segment = b.finish();
    let mut b = HprofBuilder::new(IdSize::U4);
    b.begin_segment();
    plain_class(&mut b, C_OBJECT, 0);
    b.end_segment();
    let class_only = b.finish();
    vec![header_only, empty_segment, class_only]
}

/// All seeds, with a file name for each.
pub fn all() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for (id, suffix) in [(IdSize::U4, "id4"), (IdSize::U8, "id8")] {
        out.push((format!("graph-{suffix}"), graph(id)));
        out.push((format!("legacy-{suffix}"), legacy(id)));
        out.push((format!("placeholders-{suffix}"), placeholders(id)));
        out.push((format!("metadata-{suffix}"), metadata(id)));
        out.push((format!("descending-{suffix}"), descending(id)));
        out.push((format!("hierarchy-{suffix}"), hierarchy(id)));
        out.push((format!("threads-{suffix}"), threads(id)));
    }
    out.push(("scattered-id8".to_owned(), scattered(IdSize::U8)));
    out.push(("wide-hierarchy-id4".to_owned(), wide_hierarchy()));
    out.push(("huge-chain-id4".to_owned(), huge_chain()));
    out.push(("compressed-id8".to_owned(), compressed()));
    out.push(("android-id4".to_owned(), android()));
    for (i, d) in empty().into_iter().enumerate() {
        out.push((format!("empty-{i}"), d));
    }
    out
}

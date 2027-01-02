//! Decoding objects read back from the dump ([`verne_engine::Objects`]) on dumps made with the
//! testkit builder: every field type, inherited and shadowed fields, statics, every array type,
//! strings in both JVM encodings, 4- and 8-byte identifiers, compressed references; and the
//! labelled references against the index's own lists.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::float_cmp,
    clippy::too_many_lines
)]

use verne_engine::{
    AllReferences, Body, DumpReader, InspectOptions, MatExcludes, ObjectKind, Objects, PathOptions,
    PathStatus, ValueView, Via, first_vias_to, for_each_outgoing, incoming, inspect, merged_paths,
    outgoing, path_to_root, primitive_element,
};
use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRoot, GcRootKind, IdSize, LoadClass, Value};
use verne_index::{IndexOptions, build_index, scan};
use verne_store::MemorySource;

const C_OBJECT: u64 = 0x1000;
const C_CLASS: u64 = 0x1100;
const C_LOADER: u64 = 0x1200;
const C_STRING: u64 = 0x1300;
const C_BASE: u64 = 0x1400;
const C_LEAF: u64 = 0x1500;
const C_OBJS: u64 = 0x1600;
const C_THREAD: u64 = 0x1700;
const C_WEAK: u64 = 0x1800;

const LEAF: u64 = 0x2_0000;
const MARKER: u64 = 0x2_0100;
const LATIN1: u64 = 0x2_0200;
const UTF16: u64 = 0x2_0300;
const OBJS: u64 = 0x2_1000;
const OBJS2: u64 = 0x2_1010;
const THREAD: u64 = 0x2_2000;
const WEAK: u64 = 0x2_3000;
const WEAK_TARGET: u64 = 0x2_3100;
/// Primitive arrays: one per type, from here in steps of 0x100.
const PRIMS: u64 = 0x3_0000;

/// Names: (string id, text).
const NAMES: &[(u64, &str)] = &[
    (100, "id"),
    (101, "z"),
    (102, "b"),
    (103, "c"),
    (104, "s"),
    (105, "i"),
    (106, "j"),
    (107, "f"),
    (108, "d"),
    (109, "ref"),
    (110, "shadow"),
    (111, "leafOnly"),
    (112, "value"),
    (113, "coder"),
    (114, "S_INT"),
    (115, "S_REF"),
    (116, "S_DOUBLE"),
    (117, "S_NULL"),
    (118, "name"),
    (119, "referent"),
];

fn base_fields() -> Vec<(u64, BasicType)> {
    vec![
        (100, BasicType::Int),
        (101, BasicType::Boolean),
        (102, BasicType::Byte),
        (103, BasicType::Char),
        (104, BasicType::Short),
        (105, BasicType::Int),
        (106, BasicType::Long),
        (107, BasicType::Float),
        (108, BasicType::Double),
        (109, BasicType::Object),
        (110, BasicType::Int),
    ]
}

/// The string bytes of `text` in the encoding asked for: `char[]` (JDK 8), or `byte[]` with a
/// LATIN1 or little-endian UTF16 coder (JDK 9+).
fn string_array(b: &mut HprofBuilder, at: u64, text: &str, jdk8: bool, force_utf16: bool) {
    if jdk8 {
        let chars: Vec<Value> = text.encode_utf16().map(Value::Char).collect();
        b.primitive_array(at, 0, BasicType::Char, &chars);
    } else if force_utf16 {
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        b.primitive_array_raw(
            at,
            0,
            BasicType::Byte,
            u32::try_from(bytes.len()).unwrap(),
            &bytes,
        );
    } else {
        let bytes: Vec<u8> = text
            .chars()
            .map(|c| u8::try_from(u32::from(c)).unwrap())
            .collect();
        b.primitive_array_raw(
            at,
            0,
            BasicType::Byte,
            u32::try_from(bytes.len()).unwrap(),
            &bytes,
        );
    }
}

fn dump(id_size: IdSize, jdk8: bool, compressed: bool) -> Vec<u8> {
    let mut b = HprofBuilder::new(id_size);
    let classes = [
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_STRING, "java/lang/String"),
        (C_BASE, "com/example/Base"),
        (C_LEAF, "com/example/Leaf"),
        (C_OBJS, "[Ljava/lang/Object;"),
        (C_THREAD, "java/lang/Thread"),
        (C_WEAK, "java/lang/ref/WeakReference"),
    ];
    for (serial, (c, n)) in (1u32..).zip(classes) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    for &(id, s) in NAMES {
        b.utf8(id, s);
    }
    b.begin_segment();
    for (c, sup) in [
        (C_OBJECT, 0),
        (C_CLASS, C_OBJECT),
        (C_LOADER, C_OBJECT),
        (C_OBJS, C_OBJECT),
    ] {
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            ..ClassDumpSpec::default()
        });
    }
    let string_fields: &[(u64, BasicType)] = if jdk8 {
        &[(112, BasicType::Object)]
    } else {
        &[(112, BasicType::Object), (113, BasicType::Byte)]
    };
    b.class_dump(&ClassDumpSpec {
        class_id: C_STRING,
        super_class_id: C_OBJECT,
        instance_fields: string_fields,
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_THREAD,
        super_class_id: C_OBJECT,
        instance_fields: &[(118, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_WEAK,
        super_class_id: C_OBJECT,
        instance_fields: &[(119, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    let base = base_fields();
    b.class_dump(&ClassDumpSpec {
        class_id: C_BASE,
        super_class_id: C_OBJECT,
        instance_fields: &base,
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_LEAF,
        super_class_id: C_BASE,
        static_fields: &[
            (114, Value::Int(-7)),
            (115, Value::Object(MARKER)),
            (116, Value::Double(-1024.0625)),
            (117, Value::Object(0)),
        ],
        instance_fields: &[(110, BasicType::Int), (111, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    // Leaf: own fields first (shadow = 2, leafOnly = LATIN1), then Base's.
    b.instance(
        LEAF,
        0,
        C_LEAF,
        &[
            Value::Int(2),
            Value::Object(LATIN1),
            Value::Int(3),
            Value::Boolean(true),
            Value::Byte(-12),
            Value::Char(0x416),
            Value::Short(-1234),
            Value::Int(123_456_789),
            Value::Long(-1_234_567_890_123),
            Value::Float(3.5),
            Value::Double(-2.25),
            Value::Object(MARKER),
            Value::Int(1),
        ],
    );
    b.instance(MARKER, 0, C_OBJECT, &[]);
    let latin1 = "Grüße, café";
    let utf16 = "தமிழ் 日本語 \u{1F600}";
    let (la, ua) = (LATIN1 + 0x80, UTF16 + 0x80);
    if jdk8 {
        b.instance(LATIN1, 0, C_STRING, &[Value::Object(la)]);
        b.instance(UTF16, 0, C_STRING, &[Value::Object(ua)]);
    } else {
        b.instance(LATIN1, 0, C_STRING, &[Value::Object(la), Value::Byte(0)]);
        b.instance(UTF16, 0, C_STRING, &[Value::Object(ua), Value::Byte(1)]);
    }
    string_array(&mut b, la, latin1, jdk8, false);
    string_array(&mut b, ua, utf16, jdk8, true);
    // Object arrays: [MARKER, null, LEAF, 0xdead (no object), MARKER]; the second one starts
    // within the first's 8-byte span when `compressed`, which is how MAT detects compressed
    // references.
    b.object_array(OBJS, 0, C_OBJS, &[MARKER, 0, LEAF, 0xdead_0000, MARKER]);
    let second = if compressed { OBJS2 } else { OBJS2 + 0x1000 };
    b.object_array(second, 0, C_OBJS, &[LEAF]);
    let mut at = PRIMS;
    for ty in BasicType::PRIMITIVES {
        let values: Vec<Value> = (0..5u8)
            .map(|i| match ty {
                BasicType::Boolean => Value::Boolean(i % 2 == 1),
                BasicType::Char => Value::Char(u16::from(b'A' + i)),
                BasicType::Float => Value::Float(f32::from(i) + 0.5),
                BasicType::Double => Value::Double(f64::from(i) - 0.25),
                BasicType::Byte => Value::Byte(i8::try_from(i).unwrap() - 2),
                BasicType::Short => Value::Short(i16::from(i) * -300),
                BasicType::Int => Value::Int(i32::from(i) * 100_000),
                BasicType::Long => Value::Long(i64::from(i) << 40),
                BasicType::Object => unreachable!(),
            })
            .collect();
        b.primitive_array(at, 0, ty, &values);
        at += 0x100;
    }
    b.instance(THREAD, 0, C_THREAD, &[Value::Object(UTF16)]);
    b.instance(WEAK, 0, C_WEAK, &[Value::Object(WEAK_TARGET)]);
    b.instance(WEAK_TARGET, 0, C_OBJECT, &[]);
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: THREAD,
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(0),
    });
    b.root(&GcRoot {
        kind: GcRootKind::JavaFrame,
        object_id: MARKER,
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(0),
    });
    for o in [LEAF, OBJS, WEAK] {
        b.simple_root(GcRootKind::JniGlobal, o);
    }
    b.simple_root(GcRootKind::StickyClass, C_LEAF);
    b.end_segment().heap_dump_end();
    b.finish()
}

struct Case {
    id_size: IdSize,
    jdk8: bool,
    compressed: bool,
}

const CASES: [Case; 3] = [
    Case {
        id_size: IdSize::U4,
        jdk8: true,
        compressed: false,
    },
    Case {
        id_size: IdSize::U8,
        jdk8: false,
        compressed: false,
    },
    Case {
        id_size: IdSize::U8,
        jdk8: false,
        compressed: true,
    },
];

fn prim_name(v: &ValueView<'_>) -> Value {
    match v {
        ValueView::Primitive(p) => *p,
        other => panic!("not a primitive: {other:?}"),
    }
}

#[test]
fn decodes_every_kind_of_object() {
    for case in &CASES {
        let src = MemorySource::new(dump(case.id_size, case.jdk8, case.compressed));
        let s = scan(&src).unwrap();
        let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
        let view = hi.view(&s.strings).unwrap();
        assert_eq!(view.layout.compressed_refs, case.compressed);
        let reader = DumpReader::new(&view, &src);
        let objects = Objects::new(&view, &reader);
        let id = |a: u64| view.address_index.raw_id(a).unwrap();

        // Fields: own first, then the superclass's, with the declaring class; `shadow` twice.
        let leaf = inspect(&objects, id(LEAF), &InspectOptions::default()).unwrap();
        assert_eq!(
            leaf.class_chain,
            ["com.example.Leaf", "com.example.Base", "java.lang.Object"]
        );
        let got: Vec<(&str, String, &str)> = leaf
            .fields
            .iter()
            .map(|f| (f.declared_in, f.name.to_string(), f.ty.name()))
            .collect();
        let mut want = vec![
            ("com.example.Leaf", "shadow".to_owned(), "int"),
            ("com.example.Leaf", "leafOnly".to_owned(), "object"),
        ];
        for (n, ty) in base_fields() {
            let name = NAMES.iter().find(|x| x.0 == n).unwrap().1.to_owned();
            want.push(("com.example.Base", name, ty.name()));
        }
        assert_eq!(got, want);
        let values: Vec<&ValueView<'_>> = leaf.fields.iter().map(|f| &f.value).collect();
        assert_eq!(prim_name(values[0]), Value::Int(2));
        assert_eq!(prim_name(values[2]), Value::Int(3));
        assert_eq!(prim_name(values[3]), Value::Boolean(true));
        assert_eq!(prim_name(values[4]), Value::Byte(-12));
        assert_eq!(prim_name(values[5]), Value::Char(0x416));
        assert_eq!(prim_name(values[6]), Value::Short(-1234));
        assert_eq!(prim_name(values[7]), Value::Int(123_456_789));
        assert_eq!(prim_name(values[8]), Value::Long(-1_234_567_890_123));
        assert_eq!(prim_name(values[9]), Value::Float(3.5));
        assert_eq!(prim_name(values[10]), Value::Double(-2.25));
        assert_eq!(prim_name(values[12]), Value::Int(1));
        match values[11] {
            ValueView::Object(b) => {
                assert_eq!(b.address, MARKER);
                assert_eq!(b.class, "java.lang.Object");
            }
            v => panic!("{v:?}"),
        }
        // A reference to a string carries its text.
        match values[1] {
            ValueView::Object(b) => {
                let t = b.string.as_ref().unwrap();
                assert_eq!(t.text, "Grüße, café");
                assert!(t.complete);
            }
            v => panic!("{v:?}"),
        }

        // Strings in both encodings, cut at a limit.
        let s16 = objects.string(id(UTF16), 100).unwrap().unwrap();
        assert_eq!(s16.text, "தமிழ் 日本語 \u{1F600}");
        assert_eq!(
            s16.length,
            "தமிழ் 日本語 \u{1F600}".encode_utf16().count() as u64
        );
        let cut = objects.string(id(LATIN1), 4).unwrap().unwrap();
        assert_eq!(cut.text, "Grüß");
        assert!(!cut.complete);
        assert_eq!(cut.length, 11);
        let thread = inspect(&objects, id(THREAD), &InspectOptions::default()).unwrap();
        assert_eq!(thread.object.kind, ObjectKind::Thread);
        assert_eq!(thread.thread_name.as_deref(), Some(s16.text.as_str()));

        // Statics of the class object.
        let class = inspect(&objects, id(C_LEAF), &InspectOptions::default()).unwrap();
        let details = class.class.unwrap();
        assert_eq!(details.name, "com.example.Leaf");
        assert_eq!(
            details.superclass.unwrap().describes,
            Some("com.example.Base")
        );
        assert_eq!(details.instances, 1);
        let statics: Vec<(String, &ValueView<'_>)> = details
            .statics
            .iter()
            .map(|f| (f.name.to_string(), &f.value))
            .collect();
        assert_eq!(statics[0].0, "S_INT");
        assert_eq!(prim_name(statics[0].1), Value::Int(-7));
        assert!(matches!(statics[1].1, ValueView::Object(b) if b.address == MARKER));
        assert_eq!(prim_name(statics[2].1), Value::Double(-1024.0625));
        assert_eq!(statics[3].1, &ValueView::Null);

        // Object arrays: nulls and addresses that are no object.
        let arr = inspect(&objects, id(OBJS), &InspectOptions::default()).unwrap();
        let a = arr.array.unwrap();
        assert_eq!((a.element_type, a.length), ("object", 5));
        assert!(matches!(&a.elements[0].value, ValueView::Object(b) if b.address == MARKER));
        assert_eq!(a.elements[1].value, ValueView::Null);
        assert_eq!(a.elements[3].value, ValueView::Unresolved(0xdead_0000));
        let few = inspect(
            &objects,
            id(OBJS),
            &InspectOptions {
                elements: 2,
                ..InspectOptions::default()
            },
        )
        .unwrap();
        assert_eq!(few.array.unwrap().elements.len(), 2);

        // Every primitive array type.
        let mut at = PRIMS;
        for ty in BasicType::PRIMITIVES {
            let mut buf = Vec::new();
            let o = objects.read(id(at), 3, &mut buf).unwrap();
            let Body::PrimitiveArray {
                element,
                length,
                data,
            } = o.body
            else {
                panic!("{ty:?}");
            };
            assert_eq!((element, length), (ty, 5));
            assert_eq!(data.len(), 3 * usize::from(ty.size(case.id_size)));
            let second = primitive_element(element, data, 1).unwrap();
            let want = match ty {
                BasicType::Boolean => Value::Boolean(true),
                BasicType::Char => Value::Char(u16::from(b'B')),
                BasicType::Float => Value::Float(1.5),
                BasicType::Double => Value::Double(0.75),
                BasicType::Byte => Value::Byte(-1),
                BasicType::Short => Value::Short(-300),
                BasicType::Int => Value::Int(100_000),
                BasicType::Long => Value::Long(1 << 40),
                BasicType::Object => unreachable!(),
            };
            assert_eq!(second, want, "{ty:?}");
            at += 0x100;
        }
    }
}

#[test]
fn labelled_references_are_the_stored_ones() {
    for case in &CASES {
        let src = MemorySource::new(dump(case.id_size, case.jdk8, case.compressed));
        let s = scan(&src).unwrap();
        let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
        let view = hi.view(&s.strings).unwrap();
        let reader = DumpReader::new(&view, &src);
        let objects = Objects::new(&view, &reader);
        for id in 0..view.objects {
            let mut got = Vec::new();
            for_each_outgoing(&objects, id, |_, t| {
                got.push(t);
                true
            })
            .unwrap();
            assert_eq!(got, view.outbound_of(id), "object {id}");
        }
        let id = |a: u64| view.address_index.raw_id(a).unwrap();
        let page = outgoing(&objects, id(OBJS), 0, 10, 0).unwrap();
        let vias: Vec<Via<'_>> = page.references.iter().map(|r| r.via).collect();
        assert_eq!(
            vias,
            [
                Via::Class,
                Via::Element { index: 0 },
                Via::Element { index: 2 },
                Via::Element { index: 4 }
            ]
        );
        // The first reference to each child, in one walk: a field, elements (the marker is
        // held twice by the array, the first wins) and children not referred to.
        let leaf = first_vias_to(&objects, id(LEAF), &[id(UTF16), id(MARKER), id(LATIN1)])
            .unwrap()
            .into_iter()
            .map(|v| v.map(|v| v.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(leaf, [None, Some("ref".into()), Some("leafOnly".into())]);
        let objs = first_vias_to(&objects, id(OBJS), &[id(LEAF), id(MARKER), id(UTF16)]).unwrap();
        assert_eq!(
            objs,
            [
                Some(Via::Element { index: 2 }),
                Some(Via::Element { index: 0 }),
                None
            ]
        );
        let page = outgoing(&objects, id(OBJS), 2, 1, 0).unwrap();
        assert_eq!(page.references[0].via, Via::Element { index: 2 });
        assert_eq!(page.total, 4);
        // The thread's frame root is an edge from the thread object.
        let page = outgoing(&objects, id(THREAD), 0, 10, 0).unwrap();
        assert!(page.references.iter().any(|r| matches!(
            r.via,
            Via::ThreadRoot {
                root_kind: "java_frame",
                frame: Some(0)
            }
        ) && r.object.address == MARKER));
        // Incoming: the marker is held by the leaf's `ref`, the array twice, a static and the
        // thread.
        let inc = incoming(&objects, id(MARKER), 0, 100, 0).unwrap();
        let mut labels: Vec<String> = inc
            .references
            .iter()
            .map(|r| format!("{}:{}", r.object.class, r.via))
            .collect();
        labels.sort();
        assert_eq!(
            labels,
            [
                "com.example.Leaf:ref",
                "java.lang.Class:static S_REF",
                "java.lang.Object[]:[0]",
                "java.lang.Object[]:[4]",
                "java.lang.Thread:<java_frame frame 0>",
            ]
        );
    }
}

#[test]
fn paths_leave_out_weak_referents_by_default() {
    let src = MemorySource::new(dump(IdSize::U8, false, false));
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let view = hi.view(&s.strings).unwrap();
    let reader = DumpReader::new(&view, &src);
    let objects = Objects::new(&view, &reader);
    let id = |a: u64| view.address_index.raw_id(a).unwrap();
    let opts = PathOptions::default();
    let none = |_: u32, _: u32| None;
    let mat = MatExcludes::new(objects);
    let p = path_to_root(&objects, &mat, true, &none, id(WEAK_TARGET), &opts).unwrap();
    assert_eq!(p.status, PathStatus::NotFound);
    let p = path_to_root(
        &objects,
        &AllReferences,
        false,
        &none,
        id(WEAK_TARGET),
        &opts,
    )
    .unwrap();
    assert_eq!(p.status, PathStatus::Found);
    let steps: Vec<u64> = p.steps.iter().map(|s| s.object.address).collect();
    assert_eq!(steps, [WEAK, WEAK_TARGET]);
    assert_eq!(p.root_kinds, ["jni_global"]);
    assert!(matches!(p.steps[0].via, Some(Via::Field { name, .. }) if name.0 == b"referent"));

    // The marker: held by a thread's frame, a static, the leaf and an array.
    let p = path_to_root(&objects, &mat, true, &none, id(MARKER), &opts).unwrap();
    assert_eq!(p.status, PathStatus::Found);
    assert_eq!(p.steps.len(), 2);
    let m = merged_paths(&objects, &mat, true, &none, id(MARKER), &opts).unwrap();
    assert_eq!(m.nodes[0].object.address, MARKER);
    assert_eq!(m.nodes[0].parent, None);
    let ends: Vec<u64> = m
        .nodes
        .iter()
        .filter(|n| !n.root_kinds.is_empty())
        .map(|n| n.object.address)
        .collect();
    assert_eq!(m.paths, ends.len() as u64);
    assert!(ends.contains(&THREAD) && ends.contains(&LEAF) && ends.contains(&OBJS));
    let thread = m.nodes.iter().find(|n| n.object.address == THREAD).unwrap();
    assert_eq!(
        thread.thread.as_ref().unwrap().root_kind,
        Some("java_frame")
    );
    for (i, n) in m.nodes.iter().enumerate().skip(1) {
        let parent = usize::try_from(n.parent.unwrap()).unwrap();
        assert!(parent < i);
        assert_eq!(m.nodes[parent].depth + 1, n.depth);
        assert!(n.via.is_some());
    }
}

/// Records lent by the reader are the bytes it reads, for a dump in memory, a mapped file and
/// positional reads of either; and objects, array elements and strings decode the same from
/// all of them.
#[test]
fn lent_and_read_records_are_the_same() {
    use verne_engine::{ObjectReader, RecordBytes};
    use verne_store::{DumpSource, FileSource, PositionalOnly, ReadMode};
    let tmp = tempfile::tempdir().unwrap();
    for (k, case) in CASES.iter().enumerate() {
        let data = dump(case.id_size, case.jdk8, case.compressed);
        let path = tmp.path().join(format!("{k}.hprof"));
        std::fs::write(&path, &data).unwrap();
        let mem = MemorySource::new(data.clone());
        let s = scan(&mem).unwrap();
        let hi = build_index(&mem, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
        let view = hi.view(&s.strings).unwrap();
        let mapped = FileSource::open(&path).unwrap();
        let file = FileSource::open_with(&path, ReadMode::Positional).unwrap();
        let positional = PositionalOnly(mem.clone());
        let sources: [(&dyn DumpSource, bool); 4] = [
            (&mem, true),
            (&mapped, mapped.is_mapped()),
            (&file, false),
            (&positional, false),
        ];
        let readers: Vec<_> = sources
            .iter()
            .map(|&(src, lends)| (DumpReader::new(&view, src), lends))
            .collect();
        let mut decoded = Vec::new();
        for (reader, lends) in &readers {
            let objects = Objects::new(&view, reader);
            let mut all = Vec::new();
            for id in 0..=view.objects {
                for range in [0..u64::MAX, 0..3, 5..40, 17..17] {
                    let mut copy = Vec::new();
                    let len = reader.read_record(id, range.clone(), &mut copy).unwrap();
                    let mut buf = Vec::new();
                    let lent = reader.lend_record(id, range.clone(), &mut buf).unwrap();
                    assert_eq!(lent.map(|l| l.1), len, "{k} {id}");
                    if let Some((got, _)) = lent {
                        assert_eq!(got.bytes(&buf), copy, "{k} {id} {range:?}");
                        assert_eq!(matches!(got, RecordBytes::Lent(_)), *lends, "{k} {id}");
                    }
                    // The index's own borrowing read gives the whole record.
                    let mut ibuf = Vec::new();
                    if range.end == u64::MAX {
                        let rec = view.object_record(sources[0].0, id, &mut ibuf).unwrap();
                        assert_eq!(rec, len.map(|_| &copy[..]), "{k} {id}");
                    }
                }
                let mut buf = Vec::new();
                all.push(format!(
                    "{:?}",
                    objects.read(id, 1000, &mut buf).map(|o| o.body)
                ));
                let mut elements = Vec::new();
                let _ = objects.for_each_element(id, 1, |i, a| {
                    elements.push((i, a));
                    true
                });
                all.push(format!("{elements:?}"));
                all.push(format!("{:?}", objects.string(id, 100).ok().flatten()));
            }
            decoded.push(all);
        }
        for d in &decoded[1..] {
            assert_eq!(d, &decoded[0], "case {k}");
        }
        assert!(decoded[0].iter().any(|d| d.contains("Instance")));
    }
}

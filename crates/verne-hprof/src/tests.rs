//! Round-trip, truncation and corruption tests over builder-made dumps.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::unreadable_literal
)]

use crate::testkit::{ClassDumpSpec, HprofBuilder};
use crate::*;

fn root(kind: GcRootKind, object_id: u64) -> GcRoot {
    let mut r = GcRoot {
        kind,
        object_id,
        thread_serial: None,
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: None,
    };
    match kind {
        GcRootKind::JniGlobal => r.jni_global_ref_id = Some(0x77),
        GcRootKind::JniLocal | GcRootKind::JavaFrame | GcRootKind::JniMonitor => {
            r.thread_serial = Some(3);
            r.frame = Some(u32::MAX);
        }
        GcRootKind::NativeStack | GcRootKind::ThreadBlock => r.thread_serial = Some(4),
        GcRootKind::ThreadObject => {
            r.thread_serial = Some(5);
            r.stack_trace_serial = Some(6);
        }
        _ => {}
    }
    r
}

const CP: &[(u16, Value)] = &[(1, Value::Int(-7)), (2, Value::Object(0x5000))];
const STATICS: &[(u64, Value)] = &[
    (0x101, Value::Object(0x6000)),
    (0x102, Value::Boolean(true)),
    (0x103, Value::Char(0x263a)),
    (0x104, Value::Float(1.5)),
    (0x105, Value::Double(-2.25)),
    (0x106, Value::Byte(-1)),
    (0x107, Value::Short(-300)),
    (0x108, Value::Int(70_000)),
    (0x109, Value::Long(-5_000_000_000)),
];
const FIELDS: &[(u64, BasicType)] = &[
    (0x201, BasicType::Object),
    (0x202, BasicType::Int),
    (0x203, BasicType::Object),
    (0x204, BasicType::Long),
];

fn class_spec() -> ClassDumpSpec<'static> {
    ClassDumpSpec {
        class_id: 0x1000,
        stack_trace_serial: 9,
        super_class_id: 0x900,
        class_loader_id: 0x800,
        signers_id: 0,
        protection_domain_id: 0x700,
        instance_size: 24,
        constant_pool: CP,
        static_fields: STATICS,
        instance_fields: FIELDS,
    }
}

fn prim_values(ty: BasicType) -> Vec<Value> {
    match ty {
        BasicType::Boolean => vec![Value::Boolean(true), Value::Boolean(false)],
        BasicType::Char => vec![Value::Char(65), Value::Char(0xffff)],
        BasicType::Float => vec![Value::Float(0.5)],
        BasicType::Double => vec![Value::Double(1e300), Value::Double(-0.0)],
        BasicType::Byte => vec![Value::Byte(1), Value::Byte(-2), Value::Byte(3)],
        BasicType::Short => vec![Value::Short(i16::MIN)],
        BasicType::Int => vec![Value::Int(i32::MAX), Value::Int(0)],
        BasicType::Long => vec![Value::Long(i64::MIN)],
        BasicType::Object => vec![],
    }
}

/// A small dump with every record and sub-record kind.
fn sample(id_size: IdSize) -> Vec<u8> {
    let mut b = HprofBuilder::with_header(Version::V1_0_2, id_size, 0x0000_0190_1234_5678);
    b.utf8(0x10, "java.lang.Object")
        .utf8(0x11, "main")
        .utf8_bytes(0x12, &[0xc0, 0x80])
        .load_class(&LoadClass {
            class_serial: 1,
            class_id: 0x1000,
            stack_trace_serial: 2,
            name_id: 0x10,
        })
        .unload_class(7)
        .stack_frame(&StackFrame {
            frame_id: 0x20,
            method_name_id: 0x11,
            method_signature_id: 0x10,
            source_file_id: 0,
            class_serial: 1,
            line: -3,
        })
        .stack_trace(2, 5, &[0x20, 0x21])
        .stack_trace(3, 0, &[])
        .start_thread(&StartThread {
            thread_serial: 5,
            thread_id: 0x3000,
            stack_trace_serial: 2,
            name_id: 0x11,
            group_name_id: 0x11,
            parent_group_name_id: 0,
        })
        .record(
            tag::HEAP_SUMMARY,
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
                24,
            ],
        )
        .record(0x55, &[0xde, 0xad]);
    b.begin_segment();
    for kind in GcRootKind::ALL {
        b.root(&root(kind, 0x4000 + u64::from(kind.tag())));
    }
    b.class_dump(&class_spec());
    b.class_dump(&ClassDumpSpec {
        class_id: 0x1001,
        ..ClassDumpSpec::default()
    });
    b.begin_segment();
    b.instance(
        0x5000,
        1,
        0x1000,
        &[
            Value::Object(0x5001),
            Value::Int(3),
            Value::Object(0),
            Value::Long(9),
        ],
    )
    .instance_raw(0x5001, 1, 0x1001, &[])
    .object_array(0x5002, 1, 0x1002, &[0x5000, 0, 0x5001])
    .object_array(0x5003, 1, 0x1002, &[]);
    let mut next = 0x6000;
    for ty in BasicType::PRIMITIVES {
        b.primitive_array(next, 0, ty, &prim_values(ty));
        next += 1;
    }
    b.primitive_array_raw(next, 0, BasicType::Int, 0, &[]);
    b.primitive_array_nodata(0x7000, 0, BasicType::Byte, 1_000_000)
        .heap_dump_info(1, 0x11);
    b.end_segment().end_thread(5);
    // A legacy HEAP_DUMP record too.
    b.begin_heap_dump()
        .simple_root(GcRootKind::StickyClass, 0x1000)
        .end_segment()
        .heap_dump_end();
    b.finish()
}

/// Walks a whole dump, rendering every event. Returns the events and the first error.
fn walk(data: &[u8]) -> (Vec<String>, Option<Error>) {
    let mut out = Vec::new();
    let (header, len) = match parse_header(data) {
        Ok(h) => h,
        Err(e) => return (out, Some(e)),
    };
    out.push(format!("{header:?} {len}"));
    let Some(rest) = data.get(len..) else {
        return (out, None);
    };
    for item in Records::new(rest, header.id_size) {
        let (at, h, rec) = match item {
            Ok(x) => x,
            Err(e) => return (out, Some(e)),
        };
        out.push(format!("{at} {h:?} {rec:?}"));
        if let Record::HeapDump { body, .. } = rec {
            let mut offset_check = 0;
            for sub in SubRecords::new(body, header.id_size) {
                let (off, s) = match sub {
                    Ok(x) => x,
                    Err(e) => return (out, Some(e)),
                };
                assert_eq!(off, offset_check);
                let tail = &body[usize::try_from(off).unwrap()..];
                let Ok(SubRecordLen::Known(n)) = sub_record_len(tail, header.id_size) else {
                    panic!("length probe failed for {s:?}");
                };
                offset_check += n;
                out.push(format!("  {off} {s:?}"));
                if let SubRecord::ClassDump(c) = s {
                    out.push(format!(
                        "    cp {:?}",
                        c.constant_pool().collect::<Vec<_>>()
                    ));
                    out.push(format!(
                        "    st {:?}",
                        c.static_fields().collect::<Vec<_>>()
                    ));
                    out.push(format!(
                        "    if {:?}",
                        c.instance_fields().collect::<Vec<_>>()
                    ));
                    out.push(format!("    refs {}", c.reference_field_count()));
                }
                if let SubRecord::ObjectArray(a) = s {
                    out.push(format!(
                        "    el {:?}",
                        a.elements.iter().collect::<Vec<_>>()
                    ));
                }
            }
        }
    }
    (out, None)
}

#[test]
fn header_round_trip_and_errors() {
    for (v, s) in [
        (Version::V1_0_1, "JAVA PROFILE 1.0.1"),
        (Version::V1_0_2, "JAVA PROFILE 1.0.2"),
        (Version::V1_0_3, "JAVA PROFILE 1.0.3"),
    ] {
        for id in [IdSize::U4, IdSize::U8] {
            let data = HprofBuilder::with_header(v, id, 42).finish();
            let (h, len) = parse_header(&data).unwrap();
            assert_eq!(
                h,
                Header {
                    version: v,
                    id_size: id,
                    timestamp_ms: 42
                }
            );
            assert_eq!(len, s.len() + 1 + 4 + 8);
            assert_eq!(len, data.len());
        }
    }
    let kind = |d: &[u8]| parse_header(d).unwrap_err().kind;
    assert_eq!(
        kind(b"JAVA PROFILE 1.0.4\0\0\0\0\x08"),
        ErrorKind::UnsupportedVersion
    );
    assert_eq!(
        kind(b"JAVA PROFILE 1.0.2\0\0\0\0\x05\0\0\0\0\0\0\0\0"),
        ErrorKind::InvalidIdSize(5)
    );
    assert_eq!(
        kind(b"PK\x03\x04 not a dump at all, no nul byte here"),
        ErrorKind::BadMagic
    );
    assert_eq!(kind(b"GIF89a\0"), ErrorKind::BadMagic);
    assert!(matches!(kind(b"JAVA PRO"), ErrorKind::UnexpectedEof { .. }));
    assert!(matches!(kind(b""), ErrorKind::UnexpectedEof { .. }));
}

#[test]
fn every_record_round_trips() {
    for id in [IdSize::U4, IdSize::U8] {
        let data = sample(id);
        let (h, len) = parse_header(&data).unwrap();
        assert_eq!(h.timestamp_ms, 0x0000_0190_1234_5678);
        let recs: Vec<_> = Records::new(&data[len..], id).map(Result::unwrap).collect();
        let kinds: Vec<Record<'_>> = recs.iter().map(|r| r.2).collect();
        assert_eq!(
            kinds[0],
            Record::Utf8(Utf8 {
                id: 0x10,
                bytes: b"java.lang.Object"
            })
        );
        assert_eq!(
            kinds[2],
            Record::Utf8(Utf8 {
                id: 0x12,
                bytes: &[0xc0, 0x80]
            })
        );
        assert_eq!(
            kinds[3],
            Record::LoadClass(LoadClass {
                class_serial: 1,
                class_id: 0x1000,
                stack_trace_serial: 2,
                name_id: 0x10
            })
        );
        assert_eq!(
            kinds[4],
            Record::UnloadClass(UnloadClass { class_serial: 7 })
        );
        assert_eq!(
            kinds[5],
            Record::StackFrame(StackFrame {
                frame_id: 0x20,
                method_name_id: 0x11,
                method_signature_id: 0x10,
                source_file_id: 0,
                class_serial: 1,
                line: -3
            })
        );
        let Record::StackTrace(t) = kinds[6] else {
            panic!()
        };
        assert_eq!((t.serial, t.thread_serial), (2, 5));
        assert_eq!(t.frames.iter().collect::<Vec<_>>(), [0x20, 0x21]);
        let Record::StackTrace(t) = kinds[7] else {
            panic!()
        };
        assert!(t.frames.is_empty());
        assert_eq!(
            kinds[8],
            Record::StartThread(StartThread {
                thread_serial: 5,
                thread_id: 0x3000,
                stack_trace_serial: 2,
                name_id: 0x11,
                group_name_id: 0x11,
                parent_group_name_id: 0
            })
        );
        assert!(matches!(
            kinds[9],
            Record::Other {
                tag: tag::HEAP_SUMMARY,
                ..
            }
        ));
        assert_eq!(
            kinds[10],
            Record::Other {
                tag: 0x55,
                body: &[0xde, 0xad]
            }
        );
        assert!(matches!(
            kinds[11],
            Record::HeapDump {
                tag: tag::HEAP_DUMP_SEGMENT,
                ..
            }
        ));
        assert!(matches!(
            kinds[12],
            Record::HeapDump {
                tag: tag::HEAP_DUMP_SEGMENT,
                ..
            }
        ));
        assert_eq!(kinds[13], Record::EndThread(EndThread { thread_serial: 5 }));
        assert!(matches!(
            kinds[14],
            Record::HeapDump {
                tag: tag::HEAP_DUMP,
                ..
            }
        ));
        assert_eq!(kinds[15], Record::HeapDumpEnd);
        assert_eq!(kinds.len(), 16);

        // Segment 1: roots and classes.
        let Record::HeapDump { body, .. } = kinds[11] else {
            panic!()
        };
        let subs: Vec<_> = SubRecords::new(body, id).map(|r| r.unwrap().1).collect();
        for (i, kind) in GcRootKind::ALL.iter().enumerate() {
            assert_eq!(
                subs[i],
                SubRecord::GcRoot(root(*kind, 0x4000 + u64::from(kind.tag())))
            );
        }
        let SubRecord::ClassDump(c) = subs[16] else {
            panic!()
        };
        assert_eq!(
            (
                c.class_id,
                c.stack_trace_serial,
                c.super_class_id,
                c.class_loader_id,
                c.protection_domain_id,
                c.instance_size
            ),
            (0x1000, 9, 0x900, 0x800, 0x700, 24)
        );
        let cp: Vec<_> = c.constant_pool().map(|e| (e.index, e.value)).collect();
        assert_eq!(cp, CP);
        let st: Vec<_> = c.static_fields().map(|s| (s.name_id, s.value)).collect();
        assert_eq!(st, STATICS);
        let fl: Vec<_> = c.instance_fields().map(|f| (f.name_id, f.ty)).collect();
        assert_eq!(fl, FIELDS);
        assert_eq!(c.reference_field_count(), 2);
        assert_eq!(
            (
                c.constant_pool_count(),
                c.static_field_count(),
                c.instance_field_count()
            ),
            (2, 9, 4)
        );
        let SubRecord::ClassDump(c) = subs[17] else {
            panic!()
        };
        assert_eq!(c.class_id, 0x1001);
        assert_eq!(
            c.constant_pool().count() + c.static_fields().count() + c.instance_fields().count(),
            0
        );
        assert_eq!(subs.len(), 18);

        // Segment 2: objects.
        let Record::HeapDump { body, .. } = kinds[12] else {
            panic!()
        };
        let subs: Vec<_> = SubRecords::new(body, id).map(|r| r.unwrap().1).collect();
        let SubRecord::Instance(i) = subs[0] else {
            panic!()
        };
        assert_eq!(
            (i.object_id, i.stack_trace_serial, i.class_id),
            (0x5000, 1, 0x1000)
        );
        let mut bytes = i.field_bytes;
        let mut vals = Vec::new();
        for (_, ty) in FIELDS {
            let (v, rest) = Value::decode(*ty, bytes, id).unwrap();
            vals.push(v);
            bytes = rest;
        }
        assert_eq!(bytes, []);
        assert_eq!(
            vals,
            [
                Value::Object(0x5001),
                Value::Int(3),
                Value::Object(0),
                Value::Long(9)
            ]
        );
        let SubRecord::Instance(i) = subs[1] else {
            panic!()
        };
        assert_eq!(i.field_bytes, []);
        let SubRecord::ObjectArray(a) = subs[2] else {
            panic!()
        };
        assert_eq!((a.array_id, a.array_class_id), (0x5002, 0x1002));
        assert_eq!(a.elements.iter().collect::<Vec<_>>(), [0x5000, 0, 0x5001]);
        let SubRecord::ObjectArray(a) = subs[3] else {
            panic!()
        };
        assert!(a.elements.is_empty());
        for (k, ty) in BasicType::PRIMITIVES.iter().enumerate() {
            let SubRecord::PrimitiveArray(p) = subs[4 + k] else {
                panic!()
            };
            let want = prim_values(*ty);
            assert_eq!(p.element_type, *ty);
            assert_eq!(p.length as usize, want.len());
            let mut d = p.data;
            let mut got = Vec::new();
            while !d.is_empty() {
                let (v, rest) = Value::decode(*ty, d, id).unwrap();
                got.push(v);
                d = rest;
            }
            assert_eq!(got, want);
        }
        let SubRecord::PrimitiveArray(p) = subs[12] else {
            panic!()
        };
        assert_eq!((p.length, p.data.len()), (0, 0));
        assert_eq!(
            subs[13],
            SubRecord::PrimitiveArrayNoData {
                array_id: 0x7000,
                stack_trace_serial: 0,
                element_type: BasicType::Byte,
                length: 1_000_000
            }
        );
        assert_eq!(
            subs[14],
            SubRecord::HeapDumpInfo {
                heap_id: 1,
                name_id: 0x11
            }
        );
        assert_eq!(subs.len(), 15);
        assert!(subs.iter().all(|s| s.tag() != 0));

        let (events, err) = walk(&data);
        assert_eq!(err, None);
        assert!(events.len() > 40);
    }
}

#[test]
fn length_probe_needs_only_headers() {
    for id in [IdSize::U4, IdSize::U8] {
        let data = sample(id);
        let (_, len) = parse_header(&data).unwrap();
        for item in Records::new(&data[len..], id) {
            let (_, _, rec) = item.unwrap();
            let Record::HeapDump { body, .. } = rec else {
                continue;
            };
            let mut subs = SubRecords::new(body, id);
            loop {
                let rest = subs.remaining();
                let Some(item) = subs.next() else { break };
                item.unwrap();
                let total = u64::try_from(rest.len() - subs.remaining().len()).unwrap();
                assert_eq!(sub_record_len(rest, id), Ok(SubRecordLen::Known(total)));
                // Any prefix either already knows the total or asks for more than it has.
                let mut k = 0;
                loop {
                    match sub_record_len(&rest[..k], id).unwrap() {
                        SubRecordLen::Known(n) => {
                            assert_eq!(n, total);
                            break;
                        }
                        SubRecordLen::NeedBytes(n) => {
                            assert!(n > k as u64 && n <= total, "k={k} n={n} total={total}");
                            k = usize::try_from(n).unwrap();
                        }
                    }
                }
                // Instances and arrays are known from the header alone.
                let tag = rest[0];
                if matches!(
                    tag,
                    sub_tag::INSTANCE_DUMP
                        | sub_tag::OBJECT_ARRAY_DUMP
                        | sub_tag::PRIMITIVE_ARRAY_DUMP
                ) {
                    let idb = id.bytes_usize();
                    let hdr = if tag == sub_tag::PRIMITIVE_ARRAY_DUMP {
                        10 + idb
                    } else {
                        9 + 2 * idb
                    };
                    assert_eq!(
                        sub_record_len(&rest[..hdr], id),
                        Ok(SubRecordLen::Known(total))
                    );
                    let h = parse_object_header(&rest[..hdr], id).unwrap().unwrap();
                    assert_eq!(h.header_len, hdr as u64);
                    assert_eq!(h.total_len(), total);
                    assert!(parse_object_header(&rest[..hdr - 1], id).is_err());
                } else {
                    assert_eq!(parse_object_header(rest, id), Ok(None));
                }
            }
        }
    }
    // A 4 GiB primitive array is probed from its 18-byte header.
    let mut b = HprofBuilder::new(IdSize::U8);
    b.primitive_array_raw(1, 0, BasicType::Long, u32::MAX, &[]);
    let bytes = b.finish();
    let (_, len) = parse_header(&bytes).unwrap();
    assert_eq!(
        sub_record_len(&bytes[len..], IdSize::U8),
        Ok(SubRecordLen::Known(18 + u64::from(u32::MAX) * 8))
    );
    assert_eq!(
        sub_record_len(&[0x42], IdSize::U8).unwrap_err().kind,
        ErrorKind::UnknownSubRecordTag(0x42)
    );
    assert_eq!(
        sub_record_len(&[], IdSize::U8),
        Ok(SubRecordLen::NeedBytes(1))
    );
}

#[test]
fn truncation_at_every_length_is_an_error_or_a_prefix() {
    for id in [IdSize::U4, IdSize::U8] {
        let data = sample(id);
        let (full, err) = walk(&data);
        assert_eq!(err, None);
        let mut clean_cuts = 0;
        for cut in 0..data.len() {
            let (events, err) = walk(&data[..cut]);
            assert!(events.len() <= full.len());
            // Everything parsed before the error is exactly what the full walk saw.
            assert_eq!(events[..], full[..events.len()], "cut at {cut}");
            if let Some(e) = err {
                assert!(
                    matches!(e.kind, ErrorKind::UnexpectedEof { .. }),
                    "cut at {cut}: {e}"
                );
            } else {
                clean_cuts += 1;
            }
        }
        // Only cuts on record boundaries (or the empty tail after the header) parse cleanly.
        assert!(clean_cuts < 20, "{clean_cuts}");
    }
}

#[test]
fn flipping_any_byte_never_panics() {
    for id in [IdSize::U4, IdSize::U8] {
        let data = sample(id);
        let mut copy = data.clone();
        for i in 0..data.len() {
            for mask in [0xff, 0x01, 0x80] {
                copy[i] ^= mask;
                let _ = walk_lenient(&copy);
                copy[i] ^= mask;
            }
        }
    }
}

/// Like `walk`, but without assertions that only hold for valid input.
fn walk_lenient(data: &[u8]) -> usize {
    let mut n = 0;
    let Ok((h, len)) = parse_header(data) else {
        return 0;
    };
    for item in Records::new(data.get(len..).unwrap_or_default(), h.id_size) {
        let Ok((_, _, rec)) = item else { break };
        n += 1;
        if let Record::HeapDump { body, .. } = rec {
            let mut rest = body;
            let _ = sub_record_len(rest, h.id_size);
            for sub in SubRecords::new(body, h.id_size) {
                let Ok((off, s)) = sub else { break };
                rest = &body[usize::try_from(off).unwrap()..];
                let _ = sub_record_len(rest, h.id_size);
                if let SubRecord::ClassDump(c) = s {
                    n += c.constant_pool().count()
                        + c.static_fields().count()
                        + c.instance_fields().count();
                }
                if let SubRecord::ObjectArray(a) = s {
                    n += a.elements.iter().count();
                }
                n += 1;
            }
            let _ = rest;
        }
    }
    n
}

#[test]
fn record_header_and_fixed_body_errors() {
    assert_eq!(
        parse_record_header(&[1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap_err()
            .kind,
        ErrorKind::UnexpectedEof { needed: 9 }
    );
    let h = parse_record_header(&[0x1c, 0, 0, 0, 7, 0xff, 0xff, 0xff, 0xff]).unwrap();
    assert_eq!(
        h,
        RecordHeader {
            tag: 0x1c,
            time_offset_us: 7,
            body_len: 0xffff_ffff
        }
    );
    assert_eq!(h.total_len(), 0xffff_ffff + 9);
    assert!(matches!(
        parse_end_thread(&[0, 0, 0, 1, 0]).unwrap_err().kind,
        ErrorKind::InvalidRecordLength {
            tag: tag::END_THREAD,
            len: 5
        }
    ));
    assert!(parse_load_class(&[0; 10], IdSize::U8).is_err());
    // A stack trace claiming 2^32-1 frames in a short body.
    assert!(
        parse_stack_trace(
            &[0, 0, 0, 1, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff],
            IdSize::U8
        )
        .is_err()
    );
    assert_eq!(tag::name(tag::HEAP_DUMP_SEGMENT), Some("HEAP_DUMP_SEGMENT"));
    assert_eq!(tag::name(0x99), None);
    let e = Error::new(ErrorKind::UnknownSubRecordTag(0x42), 10).rebased(100);
    assert_eq!(
        e.to_string(),
        "unknown heap dump sub-record tag 0x42 at offset 110"
    );
}

#[test]
fn bad_sub_records_are_errors() {
    let id = IdSize::U8;
    // Unknown tag.
    let mut it = SubRecords::new(&[0x42, 0, 0], id);
    let e = it.next().unwrap().unwrap_err();
    assert_eq!(
        (e.kind, e.offset),
        (ErrorKind::UnknownSubRecordTag(0x42), 0)
    );
    assert!(it.next().is_none());
    // Primitive array of type object.
    let mut b = HprofBuilder::new(id);
    b.primitive_array_raw(1, 0, BasicType::Object, 0, &[]);
    let bytes = b.finish();
    let (_, len) = parse_header(&bytes).unwrap();
    let e = SubRecords::new(&bytes[len..], id)
        .next()
        .unwrap()
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidBasicType(2));
    // Class dump with a bad field type.
    let mut b = HprofBuilder::new(id);
    b.class_dump(&ClassDumpSpec {
        instance_fields: &[(1, BasicType::Int)],
        ..ClassDumpSpec::default()
    });
    let mut bytes = b.finish();
    *bytes.last_mut().unwrap() = 3;
    let e = SubRecords::new(&bytes[len..], id)
        .next()
        .unwrap()
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidBasicType(3));
}

#[test]
fn length_probe_rejects_what_the_parser_rejects() {
    // Found by fuzzing: an Android no-data primitive array with element type 0. The parser
    // rejects it; the length probe used to report its length as known.
    for id in [IdSize::U4, IdSize::U8] {
        for code in [0u8, 2, 3, 12] {
            let mut rec = vec![sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP];
            rec.extend(vec![0; id.bytes_usize()]);
            rec.extend([0, 0, 0, 0, 0, 0, 0, 5, code]);
            let parsed = SubRecords::new(&rec, id).next().unwrap().unwrap_err();
            assert_eq!(parsed.kind, ErrorKind::InvalidBasicType(code));
            let probed = sub_record_len(&rec, id).unwrap_err();
            assert_eq!(probed, parsed);
            // A good type still probes from the header.
            *rec.last_mut().unwrap() = BasicType::Int.code();
            let n = u64::try_from(rec.len()).unwrap();
            assert_eq!(sub_record_len(&rec, id), Ok(SubRecordLen::Known(n)));
            assert_eq!(
                sub_record_len(&rec[..rec.len() - 1], id),
                Ok(SubRecordLen::NeedBytes(n))
            );
        }
    }
}

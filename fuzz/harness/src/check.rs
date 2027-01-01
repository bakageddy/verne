//! One check per fuzz target. Each panics when an invariant breaks; an `Err` from the code
//! under test is fine.

use std::collections::HashSet;

use verne_hprof::{
    BasicType, ClassDump, ErrorKind, IdSize, ObjectHeaderKind, RECORD_HEADER_LEN, Record, Records,
    SubRecord, SubRecordLen, SubRecords, Value, parse_header, parse_object_header, parse_record,
    sub_record_len, tag,
};
use verne_index::{
    ClassDumpRecord, DEFAULT_FINE_UNIT, DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET, DEFAULT_WINDOW,
    FrontEnd, FrontOptions, HeapIndex, IndexError, IndexOptions, MIN_WINDOW, Pass1Options, RawRoot,
    Scan, StaticValue, SubRecordCounts, UnitOptions, build_index, build_raw_graph, pass1,
    plan_units, scan,
};
use verne_store::{Backing, DumpSource, MemorySource, PositionalOnly};

fn u(n: usize) -> u64 {
    n as u64
}

fn us(n: u64) -> usize {
    usize::try_from(n).expect("offset fits usize")
}

// ---------------------------------------------------------------------------------------------
// Target 1: header and top-level records.

const TAGS: &[u8] = &[
    tag::UTF8,
    tag::LOAD_CLASS,
    tag::UNLOAD_CLASS,
    tag::STACK_FRAME,
    tag::STACK_TRACE,
    tag::START_THREAD,
    tag::END_THREAD,
    tag::HEAP_DUMP,
    tag::HEAP_DUMP_SEGMENT,
    tag::HEAP_DUMP_END,
    tag::ALLOC_SITES,
    0x99,
];

fn check_record_body(t: u8, body: &[u8], id: IdSize, rec: &Record<'_>) {
    let idn = id.bytes_usize();
    match rec {
        Record::Utf8(s) => {
            assert_eq!(t, tag::UTF8);
            assert_eq!(s.bytes, &body[idn..]);
        }
        Record::LoadClass(_) => assert_eq!(body.len(), 8 + 2 * idn),
        Record::UnloadClass(_) | Record::EndThread(_) => assert_eq!(body.len(), 4),
        Record::StackFrame(_) => assert_eq!(body.len(), 8 + 4 * idn),
        Record::StackTrace(st) => {
            assert_eq!(body.len(), 12 + st.frames.len() * idn);
            assert_eq!(st.frames.iter().count(), st.frames.len());
        }
        Record::StartThread(_) => assert_eq!(body.len(), 8 + 4 * idn),
        Record::HeapDump { tag: ht, body: b } => {
            assert!(tag::is_heap_dump(*ht));
            assert_eq!(*ht, t);
            assert_eq!(*b, body);
        }
        Record::HeapDumpEnd => assert_eq!(t, tag::HEAP_DUMP_END),
        Record::Other { tag: ot, body: b } => {
            assert_eq!(*ot, t);
            assert_eq!(*b, body);
        }
    }
}

/// `parse_header`, the `Records` iterator and every record body parser.
pub fn records(data: &[u8]) {
    for id in [IdSize::U4, IdSize::U8] {
        for &t in TAGS {
            match parse_record(t, data, id) {
                Ok(rec) => check_record_body(t, data, id, &rec),
                Err(e) => assert!(e.offset <= u(data.len()), "{e} past the body"),
            }
        }
    }
    let (h, len) = match parse_header(data) {
        Ok(x) => x,
        Err(e) => {
            assert!(e.offset <= u(data.len()) + 1, "{e}");
            return;
        }
    };
    assert!(len <= data.len());
    let rest = &data[len..];
    let mut it = Records::new(rest, h.id_size);
    let mut expect = 0u64;
    loop {
        let Some(item) = it.next() else {
            assert_eq!(expect, u(rest.len()), "records stopped early");
            break;
        };
        match item {
            Ok((at, hdr, rec)) => {
                assert_eq!(at, expect);
                let body = us(at) + RECORD_HEADER_LEN;
                let end = body + us(hdr.body_len);
                assert!(end <= rest.len());
                check_record_body(hdr.tag, &rest[body..end], h.id_size, &rec);
                expect = u(end);
            }
            Err(e) => {
                assert!(e.offset >= expect && e.offset <= u(rest.len()), "{e}");
                assert!(it.next().is_none(), "records continued after an error");
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Targets 2 and 3: heap sub-records, and `sub_record_len` / `parse_object_header` against the
// full parse.

/// `SubRecords` over every heap dump body (or over `data[1..]` when `data` is not a dump, with
/// the id size from `data[0]`), the class dump iterators, and the length protocols.
pub fn sub_records(data: &[u8]) {
    if let Ok((h, len)) = parse_header(data) {
        for (_, _, rec) in Records::new(&data[len..], h.id_size).map_while(Result::ok) {
            if let Record::HeapDump { body, .. } = rec {
                check_body(body, h.id_size);
            }
        }
    } else if let Some((&b0, body)) = data.split_first() {
        let id = if b0 & 1 == 0 { IdSize::U4 } else { IdSize::U8 };
        check_body(body, id);
    }
}

fn check_body(body: &[u8], id: IdSize) {
    let mut it = SubRecords::new(body, id);
    loop {
        let at = it.offset();
        let rest = &body[us(at)..];
        let Some(item) = it.next() else {
            assert!(rest.is_empty(), "sub-records stopped early");
            return;
        };
        match item {
            Ok((got_at, rec)) => {
                assert_eq!(got_at, at);
                let n = it.offset() - at;
                assert!(n > 0);
                check_sub_record(rest, id, &rec, n);
            }
            Err(e) => {
                assert!(e.offset >= at && e.offset <= u(body.len()), "{e} at {at}");
                assert!(it.next().is_none(), "sub-records continued after an error");
                check_len_protocol(rest, id, None);
                if let Ok(Some(h)) = parse_object_header(rest, id) {
                    assert!(
                        h.total_len() > u(rest.len()),
                        "object header says {h:?} fits in {} bytes, parser said {e}",
                        rest.len()
                    );
                }
                return;
            }
        }
    }
}

fn check_sub_record(rest: &[u8], id: IdSize, rec: &SubRecord<'_>, n: u64) {
    let whole = &rest[..us(n)];
    // The record alone parses the same, and one byte less is a truncation.
    let mut one = SubRecords::new(whole, id);
    assert_eq!(one.next(), Some(Ok((0, *rec))));
    assert_eq!(one.next(), None);
    if let Some(short) = whole.get(..whole.len() - 1).filter(|s| !s.is_empty()) {
        match SubRecords::new(short, id).next() {
            Some(Err(e)) => assert!(
                matches!(e.kind, ErrorKind::UnexpectedEof { .. }),
                "short record: {e}"
            ),
            other => panic!("a record cut by one byte parsed: {other:?}"),
        }
    }
    check_len_protocol(rest, id, Some(n));
    check_object_header(rest, id, rec, n);
    if let SubRecord::ClassDump(cd) = rec {
        check_class_dump(cd);
    }
}

/// `sub_record_len` on the whole rest, and the "ask again with more bytes" protocol from a
/// one-byte prefix up.
fn check_len_protocol(rest: &[u8], id: IdSize, want: Option<u64>) {
    let avail = u(rest.len());
    match (sub_record_len(rest, id), want) {
        (Ok(SubRecordLen::Known(n)), Some(w)) => assert_eq!(n, w),
        (other, Some(w)) => panic!("sub_record_len {other:?}, parser consumed {w}"),
        (Ok(SubRecordLen::Known(n) | SubRecordLen::NeedBytes(n)), None) => {
            assert!(
                n > avail,
                "sub_record_len says {n} of {avail} bytes, parser failed"
            );
        }
        (Err(_), None) => {}
    }
    let mut k = rest.len().min(1);
    for _ in 0..64 {
        match sub_record_len(&rest[..k], id) {
            Ok(SubRecordLen::Known(n)) => {
                match want {
                    Some(w) => assert_eq!(n, w, "prefix of {k}"),
                    None => assert!(n > avail),
                }
                return;
            }
            Ok(SubRecordLen::NeedBytes(m)) => {
                assert!(m > u(k), "NeedBytes({m}) after {k} bytes");
                if let Some(w) = want {
                    assert!(m <= w, "NeedBytes({m}) beyond the record's {w} bytes");
                }
                if m > avail {
                    assert!(
                        want.is_none(),
                        "needs {m} of a {avail}-byte complete record"
                    );
                    return;
                }
                // Grow at least geometrically, so that a long class dump takes few rounds.
                k = us(m).max((2 * k).min(rest.len()));
            }
            Err(e) => {
                assert!(want.is_none(), "prefix of {k} of a valid record: {e}");
                return;
            }
        }
    }
    panic!("sub_record_len made no progress in 64 rounds");
}

fn check_object_header(rest: &[u8], id: IdSize, rec: &SubRecord<'_>, n: u64) {
    let h = parse_object_header(rest, id).expect("object header of a valid record");
    let Some(h) = h else {
        assert!(
            !matches!(
                rec,
                SubRecord::Instance(_) | SubRecord::ObjectArray(_) | SubRecord::PrimitiveArray(_)
            ),
            "no object header for {rec:?}"
        );
        return;
    };
    assert_eq!(h.total_len(), n);
    assert_eq!(h.header_len + h.payload_len, n);
    match (rec, h.kind) {
        (
            SubRecord::Instance(i),
            ObjectHeaderKind::Instance {
                class_id,
                field_bytes_len,
            },
        ) => {
            assert_eq!(
                (h.object_id, h.stack_trace_serial),
                (i.object_id, i.stack_trace_serial)
            );
            assert_eq!(class_id, i.class_id);
            assert_eq!(u64::from(field_bytes_len), u(i.field_bytes.len()));
        }
        (
            SubRecord::ObjectArray(a),
            ObjectHeaderKind::ObjectArray {
                array_class_id,
                length,
            },
        ) => {
            assert_eq!(
                (h.object_id, h.stack_trace_serial),
                (a.array_id, a.stack_trace_serial)
            );
            assert_eq!(array_class_id, a.array_class_id);
            assert_eq!(u64::from(length), a.elements.len_u64());
        }
        (
            SubRecord::PrimitiveArray(p),
            ObjectHeaderKind::PrimitiveArray {
                element_type,
                length,
            },
        ) => {
            assert_eq!(
                (h.object_id, h.stack_trace_serial),
                (p.array_id, p.stack_trace_serial)
            );
            assert_eq!((element_type, length), (p.element_type, p.length));
            assert_eq!(
                u(p.data.len()),
                u64::from(length) * u64::from(element_type.size(id))
            );
        }
        (r, k) => panic!("object header {k:?} for {r:?}"),
    }
    // The header alone is enough, and one byte less is not.
    let head = &rest[..us(h.header_len)];
    assert_eq!(parse_object_header(head, id), Ok(Some(h)));
    match parse_object_header(&head[..head.len() - 1], id) {
        Err(e) => assert!(matches!(e.kind, ErrorKind::UnexpectedEof { .. }), "{e}"),
        Ok(x) => panic!("object header from a short prefix: {x:?}"),
    }
}

fn check_class_dump(cd: &ClassDump<'_>) {
    assert_eq!(
        cd.constant_pool().count(),
        usize::from(cd.constant_pool_count())
    );
    assert_eq!(
        cd.static_fields().count(),
        usize::from(cd.static_field_count())
    );
    assert_eq!(
        cd.instance_fields().count(),
        usize::from(cd.instance_field_count())
    );
    let refs = cd
        .instance_fields()
        .filter(|f| f.ty == BasicType::Object)
        .count();
    assert_eq!(usize::from(cd.reference_field_count()), refs);
    for s in cd.static_fields() {
        let _ = s.value.basic_type();
    }
}

// ---------------------------------------------------------------------------------------------
// Target 3: the windowed walker (through pass 1) against the parser.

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

/// What pass 1 must find, computed with the plain parser.
#[derive(Debug, Default)]
struct Reference {
    counts: SubRecordCounts,
    classes: Vec<ClassDumpRecord>,
    roots: Vec<RawRoot>,
    addresses: Vec<u64>,
    instance_classes: Vec<u64>,
    array_classes: Vec<u64>,
    /// Longest sub-record other than an instance or array (those are streamed).
    longest_small: u64,
}

fn reference(data: &[u8], s: &Scan) -> Option<Reference> {
    let id = s.header.id_size;
    let mut r = Reference::default();
    let mut seen_inst = HashSet::new();
    for seg in &s.segments {
        let body = &data[us(seg.body_offset)..us(seg.body_offset + seg.body_len)];
        let mut it = SubRecords::new(body, id);
        loop {
            let at = it.offset();
            let Some(item) = it.next() else { break };
            let (_, rec) = item.ok()?;
            let len = it.offset() - at;
            let c = &mut r.counts;
            match rec {
                SubRecord::GcRoot(g) => {
                    c.sub_records += 1;
                    c.gc_roots[g.kind.index()] += 1;
                    r.roots.push(RawRoot {
                        kind: g.kind,
                        object_id: g.object_id,
                        thread_serial: g.thread_serial,
                        frame: g.frame,
                    });
                    r.longest_small = r.longest_small.max(len);
                }
                SubRecord::ClassDump(cd) => {
                    c.sub_records += 1;
                    c.class_dumps += 1;
                    r.classes.push(ClassDumpRecord {
                        class_id: cd.class_id,
                        super_class_id: cd.super_class_id,
                        class_loader_id: cd.class_loader_id,
                        signers_id: cd.signers_id,
                        protection_domain_id: cd.protection_domain_id,
                        instance_size: cd.instance_size,
                        fields: cd.instance_fields().collect(),
                        statics: cd
                            .static_fields()
                            .map(|f| StaticValue {
                                name_id: f.name_id,
                                ty: f.value.basic_type(),
                                value: static_bits(f.value),
                            })
                            .collect(),
                    });
                    r.longest_small = r.longest_small.max(len);
                }
                SubRecord::Instance(i) => {
                    c.sub_records += 1;
                    c.instances += 1;
                    c.instance_field_bytes += u(i.field_bytes.len());
                    r.addresses.push(i.object_id);
                    if seen_inst.insert(i.class_id) {
                        r.instance_classes.push(i.class_id);
                    }
                }
                SubRecord::ObjectArray(a) => {
                    c.sub_records += 1;
                    c.object_arrays += 1;
                    c.object_array_elements += a.elements.len_u64();
                    r.addresses.push(a.array_id);
                    if !r.array_classes.contains(&a.array_class_id) {
                        r.array_classes.push(a.array_class_id);
                    }
                }
                SubRecord::PrimitiveArray(p) => {
                    c.sub_records += 1;
                    c.primitive_arrays += 1;
                    c.primitive_array_elements[p.element_type.index()] += u64::from(p.length);
                    r.addresses.push(p.array_id);
                }
                SubRecord::PrimitiveArrayNoData {
                    array_id,
                    element_type,
                    length,
                    ..
                } => {
                    c.sub_records += 1;
                    c.primitive_arrays += 1;
                    c.primitive_array_elements[element_type.index()] += u64::from(length);
                    r.addresses.push(array_id);
                    r.longest_small = r.longest_small.max(len);
                }
                SubRecord::HeapDumpInfo { .. } => r.longest_small = r.longest_small.max(len),
            }
        }
    }
    Some(r)
}

/// Pass 1 at several window sizes and unit cuts agrees with the parser, reading through the
/// window (positional reads) and from the slice.
pub fn walker(data: &[u8]) {
    let src = MemorySource::new(data.to_vec());
    let read = PositionalOnly(&src);
    let sources: [(&dyn DumpSource, &str); 2] = [(&read, "positional"), (&src, "slice")];
    let Ok(s) = scan(&src) else { return };
    let id = s.header.id_size;
    let want = reference(data, &s);
    let configs: [(u64, u64, u64, u64); 4] = [
        (
            DEFAULT_WINDOW,
            DEFAULT_SPLIT_ABOVE,
            DEFAULT_UNIT_TARGET,
            DEFAULT_FINE_UNIT,
        ),
        (MIN_WINDOW, 64, 100, 50),
        (1000, 300, 1, 1),
        (4096, u64::MAX, 1, 700),
    ];
    let mut first_layout = None;
    let mut over_cap = None;
    for ((window, split_above, unit_target, fine_unit), (from, how)) in configs
        .into_iter()
        .flat_map(|c| sources.map(|s| (c, s)))
    {
        let units = plan_units(
            from,
            id,
            &s.segments,
            &UnitOptions {
                window,
                split_above,
                unit_target,
            },
        );
        let got = units.and_then(|units| {
            pass1(
                from,
                id,
                units,
                &Pass1Options {
                    threads: 1,
                    window,
                    fine_unit,
                },
            )
        });
        let Some(r) = &want else {
            assert!(
                got.is_err(),
                "pass 1 accepted a body the parser rejects ({how}, window {window})"
            );
            continue;
        };
        let mut sorted = r.addresses.clone();
        sorted.sort_unstable();
        let distinct = {
            let mut d = sorted.clone();
            d.dedup();
            d.len()
        };
        let p = match got {
            Ok(p) => p,
            Err(IndexError::SubRecordTooLarge { .. })
                if how == "positional" && r.longest_small > window =>
            {
                continue;
            }
            Err(IndexError::DuplicateAddresses { .. }) if distinct < sorted.len() => continue,
            // Refused for its size: every configuration must agree.
            Err(IndexError::AddressIndexTooLarge { .. }) => {
                assert_ne!(over_cap.replace(true), Some(false), "cap ({how}, window {window})");
                continue;
            }
            Err(e) => panic!("pass 1 failed on a valid body ({how}, window {window}): {e}"),
        };
        assert_ne!(over_cap.replace(false), Some(true), "cap ({how}, window {window})");
        assert_eq!(distinct, sorted.len(), "duplicate addresses accepted");
        assert_eq!(p.counts, r.counts, "counts ({how}, window {window})");
        assert_eq!(p.class_dumps, r.classes, "class dumps ({how}, window {window})");
        assert_eq!(p.roots, r.roots, "roots ({how}, window {window})");
        assert_eq!(p.bitmap.iter().collect::<Vec<_>>(), sorted, "addresses");
        assert_eq!(p.instance_classes, r.instance_classes);
        assert_eq!(p.array_classes, r.array_classes);
        assert_eq!(p.units.len(), p.unit_objects.len());
        assert_eq!(
            p.unit_objects.iter().map(|&n| u64::from(n)).sum::<u64>(),
            p.counts.non_class_objects()
        );
        // The units tile the non-empty segment bodies.
        let mut want_units = Vec::new();
        for (i, seg) in s.segments.iter().enumerate() {
            if seg.body_len > 0 {
                want_units.push((i, seg.body_offset, seg.body_offset + seg.body_len));
            }
        }
        let mut merged: Vec<(usize, u64, u64)> = Vec::new();
        for unit in &p.units {
            assert!(unit.start < unit.end, "empty unit {unit:?}");
            match merged.last_mut() {
                Some(m) if m.0 == unit.segment && m.2 == unit.start => m.2 = unit.end,
                _ => merged.push((unit.segment, unit.start, unit.end)),
            }
        }
        assert_eq!(merged, want_units, "units ({how}, window {window})");
        match &first_layout {
            None => first_layout = Some(p.layout.clone()),
            Some(l) => assert_eq!(&p.layout, l, "layout differs ({how}, window {window})"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Target 4: scan and the front end.

fn small_front() -> FrontOptions {
    FrontOptions {
        threads: 1,
        window: MIN_WINDOW,
        split_above: 64,
        unit_target: 100,
        pending_limit: 0,
        fine_unit: 50,
    }
}

fn check_front(fe: &FrontEnd) {
    let g = &fe.graph;
    let n = fe.index.len();
    assert_eq!(g.node_count(), u64::from(n));
    assert_eq!(g.shallow().len(), g.degree().len());
    assert_eq!(
        g.degree().iter().map(|&d| u64::from(d)).sum::<u64>(),
        g.edge_count()
    );
    assert!(g.targets().iter().all(|&t| t < n), "edge to a missing node");
    let classes = fe.index.class_count();
    assert_eq!(usize::try_from(classes).ok(), Some(fe.classes.len()));
    let mut at = 0usize;
    for (id, &d) in (0u32..).zip(g.degree()) {
        assert!(d >= 1, "object {id} has no class edge");
        assert!(
            g.targets()[at] < classes,
            "first edge of {id} is not a class"
        );
        at += d as usize;
    }
    assert_eq!(g.degree().last(), Some(&1), "system class loader");
    for id in classes..fe.index.system_loader() {
        let a = fe.index.address(id).expect("address of an object");
        assert_eq!(fe.index.raw_id(a), Some(id), "address {a:#x} of {id}");
    }
    for r in &fe.roots.entries {
        assert!(r.object < n);
    }
    for t in &fe.roots.thread_locals {
        assert!(t.thread < n && t.object < n);
    }
    assert_eq!(g.histogram.total_instances(), u64::from(n));
    assert_eq!(fe.units.len(), fe.unit_objects.len());
}

fn same_graph(a: &FrontEnd, b: &FrontEnd) {
    assert_eq!(a.graph.degree(), b.graph.degree());
    assert_eq!(a.graph.targets(), b.graph.targets());
    assert_eq!(a.graph.shallow(), b.graph.shallow());
    assert_eq!(a.graph.shallow_overflow, b.graph.shallow_overflow);
    assert_eq!(a.graph.checkpoints(), b.graph.checkpoints());
    assert_eq!(a.counts, b.counts);
    assert_eq!(a.layout, b.layout);
    assert_eq!(a.roots.entries, b.roots.entries);
}

/// `scan` and `build_raw_graph` on arbitrary bytes: from the slice, and through positional
/// reads at the default and the smallest window.
pub fn front(data: &[u8]) {
    let src = MemorySource::new(data.to_vec());
    let Ok(s) = scan(&src) else { return };
    let read = PositionalOnly(&src);
    let default = FrontOptions {
        threads: 1,
        ..FrontOptions::default()
    };
    let sliced = build_raw_graph(&src, &s, &default);
    let big = build_raw_graph(&read, &s, &default);
    match (&sliced, &big) {
        (Ok(a), Ok(b)) => {
            same_graph(a, b);
            assert_eq!(a.units, b.units, "units differ between slice and positional reads");
        }
        (Err(_), Err(_)) | (Ok(_), Err(IndexError::SubRecordTooLarge { .. })) => {}
        (Ok(_), Err(e)) => panic!("only positional reads failed: {e}"),
        (Err(e), Ok(_)) => panic!("only the slice failed: {e}"),
    }
    let small = build_raw_graph(&read, &s, &small_front());
    match (big, small) {
        (Ok(a), Ok(b)) => {
            check_front(&a);
            check_front(&b);
            same_graph(&a, &b);
        }
        (Ok(a), Err(IndexError::SubRecordTooLarge { .. })) => check_front(&a),
        (Ok(_), Err(e)) => panic!("only the small window failed: {e}"),
        (Err(e), Ok(_)) => panic!("only the default window failed: {e}"),
        (Err(_), Err(_)) => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Target 5: the whole pipeline.

/// Largest graph checked against the naive dominator definition (quadratic).
const NAIVE_LIMIT: u32 = 200;

/// `build_index` on arbitrary bytes; small graphs are checked against naive dominators.
pub fn index(data: &[u8]) {
    let src = MemorySource::new(data.to_vec());
    let Ok(s) = scan(&src) else { return };
    let front = FrontOptions {
        threads: 1,
        ..FrontOptions::default()
    };
    let opts = IndexOptions {
        front,
        backing: Backing::Heap,
        ..IndexOptions::default()
    };
    let mut stages = Vec::new();
    let Ok(hi) = build_index(&src, &s, &opts, &mut |st| stages.push(st)) else {
        return;
    };
    assert_eq!(stages.first(), Some(&"front"));
    assert_eq!(stages.last(), Some(&"done"));
    check_index_basic(&hi);
    check_locate(&src, &s, &hi);
    if hi.objects <= NAIVE_LIMIT {
        let fe = build_raw_graph(&src, &s, &front).expect("front end ran once already");
        check_index_naive(&fe, &hi);
    }
    report(&src, &s, &hi);
}

/// Every object is found through its checkpoint where the walk of its unit finds it, from the
/// slice and through positional reads.
fn check_locate(src: &MemorySource, s: &Scan, hi: &HeapIndex) {
    let view = hi.view(&s.strings).expect("view of a built index");
    let read = PositionalOnly(src);
    let mut locator = verne_index::ObjectLocator::new();
    for raw in 0..=hi.objects {
        let want = view
            .locate_object_by_unit(src, raw)
            .expect("walk of the unit of an indexed object");
        let got = view.locate_object(src, raw).expect("checkpoint of an object");
        assert_eq!(got, want, "object {raw}");
        let got = locator
            .locate(&view, &read, raw)
            .expect("checkpoint of an object, positional");
        assert_eq!(got, want, "object {raw}, positional");
    }
}

/// The leak report over the index, as `verne report` computes it (thread names read back
/// from the dump, stack traces from the scan), at the default and a low threshold, formatted as
/// text and JSON.
fn report(src: &MemorySource, s: &Scan, hi: &HeapIndex) {
    use verne_engine::{
        HeapView, Options, Stacks, TextReport, ThreadNames, analyze, thread_objects,
    };

    let view = HeapView::from_index(hi)
        .and_then(HeapView::checked)
        .expect("the view of a freshly built index is consistent");
    let threads = thread_objects(&view);
    let mut buf = Vec::new();
    // Reading a name back may fail on a broken dump; the report then goes without names.
    let names = ThreadNames::resolve(&threads, |id| match hi.address_of(id) {
        Some(a) => hi.thread_name(src, s, a, &mut buf),
        None => Ok(None),
    })
    .unwrap_or_else(|_| ThreadNames::none());
    for opts in [
        Options::default(),
        Options {
            threshold_percent: 0.5,
            thread_details: 100,
            min_run: 2,
            ..Options::default()
        },
    ] {
        for stacks in [Some(Stacks::from_scan(s)), None] {
            let r = analyze(&view, stacks, &names, &opts);
            let text = TextReport::new(&r).to_string();
            assert!(!text.is_empty());
            serde_json::to_string(&r).expect("report serializes");
        }
    }
}

fn check_index_basic(hi: &HeapIndex) {
    let n = hi.objects as usize;
    assert!(hi.reachable <= hi.objects);
    assert_eq!(hi.idom.len(), n);
    assert_eq!(hi.dom_order.len(), hi.reachable as usize);
    let mut seen = vec![false; n];
    for &v in hi.dom_order.iter() {
        assert!(
            !std::mem::replace(&mut seen[v as usize], true),
            "{v} twice in dom order"
        );
    }
    assert_eq!(
        hi.unreachable_objects + u64::from(hi.reachable),
        u64::from(hi.objects)
    );
}

/// The naive check from `verne-index`'s own tests (`check_index`).
#[allow(clippy::many_single_char_names)]
fn check_index_naive(fe: &FrontEnd, hi: &HeapIndex) {
    use verne_graph::reference::idom_naive;
    use verne_graph::{Csr, NONE, Offsets, VIRTUAL_ROOT};

    let g = &fe.graph;
    let offsets = Offsets::<Vec<u32>, Vec<u64>>::from_degrees(g.degree()).expect("offsets");
    let csr = Csr::new(offsets.view(), g.targets()).expect("csr");
    let roots: Vec<u32> = fe.roots.entries.iter().map(|r| r.object).collect();
    let idom = idom_naive(csr, &roots);
    let n = idom.len();
    let nodes = u32::try_from(n).expect("nodes");
    let reached: Vec<u32> = (0..nodes).filter(|&i| idom[i as usize].is_some()).collect();
    assert_eq!(hi.objects, nodes);
    assert_eq!(hi.reachable as usize, reached.len());
    assert_eq!(hi.outbound.edge_count(), g.edge_count());
    assert_eq!(&*hi.shallow, g.shallow());

    let mut ret = vec![0u64; n];
    let mut cnt = vec![0u32; n];
    for &w in &reached {
        let size = g.shallow_of(w).expect("shallow");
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
        assert_eq!(hi.shallow_of(id), g.shallow_of(id));
        let Some(dom) = idom[i] else {
            assert_eq!(hi.idom[i], NONE, "{id} is unreachable");
            assert_eq!(hi.dom_pos[i], NONE);
            assert!(hi.retained_set(id).is_empty());
            continue;
        };
        let want = if dom == NONE { VIRTUAL_ROOT } else { dom };
        assert_eq!(hi.idom[i], want, "idom of {id}");
        assert_eq!(hi.retained[i], ret[i], "retained of {id}");
        assert_eq!(hi.subtree[i], cnt[i], "subtree of {id}");
        assert_eq!(hi.dom_order[hi.dom_pos[i] as usize], id);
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
    let reachable: u64 = reached.iter().map(|&i| g.shallow_of(i).unwrap_or(0)).sum();
    assert_eq!(hi.reachable_bytes, reachable);
    let top: u64 = (0..nodes)
        .filter(|&v| hi.idom[v as usize] == VIRTUAL_ROOT)
        .map(|v| hi.retained[v as usize])
        .sum();
    assert_eq!(top, reachable);
}

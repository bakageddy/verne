//! The engine's view of an opened on-disk index equals its view of the in-memory index, and
//! the leak report over both is the same.

#![cfg(not(target_family = "wasm"))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::Path;
use std::time::UNIX_EPOCH;

use verne_engine::{HeapView, Options, ThreadNames, analyze, thread_objects};
use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRoot, GcRootKind, IdSize, LoadClass, Value};
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_index::{IndexOptions, build_index, scan};
use verne_store::index::Stage;
use verne_store::{Fingerprint, MemorySource};

const C_OBJECT: u64 = 0x1000;
const C_CLASS: u64 = 0x1100;
const C_LOADER: u64 = 0x1200;
const C_NODE: u64 = 0x1300;
const C_THREAD: u64 = 0x1400;
const C_ARR: u64 = 0x1500;
const S_NEXT: u64 = 0x50;

/// A thread holding a chain of nodes by a frame root, a global holding an array of three more
/// chains, and an unreachable pair of nodes.
fn dump() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    for (serial, (c, n)) in (1u32..).zip([
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_NODE, "com/example/Node"),
        (C_THREAD, "java/lang/Thread"),
        (C_ARR, "[Lcom/example/Node;"),
    ]) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    b.utf8(S_NEXT, "next");
    b.begin_segment();
    for (c, sup) in [
        (C_OBJECT, 0),
        (C_CLASS, C_OBJECT),
        (C_LOADER, C_OBJECT),
        (C_THREAD, C_OBJECT),
        (C_ARR, C_OBJECT),
    ] {
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            ..ClassDumpSpec::default()
        });
    }
    b.class_dump(&ClassDumpSpec {
        class_id: C_NODE,
        super_class_id: C_OBJECT,
        instance_size: 8,
        instance_fields: &[(S_NEXT, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    let node = |i: u64| 0x2_0000 + i * 0x20;
    for i in 0..40 {
        let next = if i % 10 == 9 { 0 } else { node(i + 1) };
        b.instance(node(i), 0, C_NODE, &[Value::Object(next)]);
    }
    let elems: Vec<u64> = (10..40).step_by(10).map(node).collect();
    b.object_array(0x3_0000, 0, C_ARR, &elems);
    b.instance(0x2_1000, 0, C_NODE, &[Value::Object(0x2_1020)]);
    b.instance(0x2_1020, 0, C_NODE, &[Value::Object(0x2_1000)]);
    b.instance(0x4_0000, 0, C_THREAD, &[]);
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: 0x4_0000,
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(0),
    });
    b.root(&GcRoot {
        kind: GcRootKind::JavaFrame,
        object_id: node(0),
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(0),
    });
    b.simple_root(GcRootKind::JniGlobal, 0x3_0000);
    b.simple_root(GcRootKind::StickyClass, C_NODE);
    b.end_segment().heap_dump_end();
    b.finish()
}

fn same(a: &HeapView<'_>, b: &HeapView<'_>) {
    assert_eq!(a.outbound.offsets.low(), b.outbound.offsets.low());
    assert_eq!(a.outbound.offsets.base(), b.outbound.offsets.base());
    assert_eq!(a.outbound.targets, b.outbound.targets);
    assert_eq!(a.inbound.offsets.low(), b.inbound.offsets.low());
    assert_eq!(a.inbound.offsets.base(), b.inbound.offsets.base());
    assert_eq!(a.inbound.targets, b.inbound.targets);
    assert_eq!(a.shallow, b.shallow);
    assert_eq!(a.shallow_overflow, b.shallow_overflow);
    assert_eq!(a.idom, b.idom);
    assert_eq!(a.retained, b.retained);
    assert_eq!(a.subtree, b.subtree);
    assert_eq!(a.dom_pos, b.dom_pos);
    assert_eq!(a.dom_order, b.dom_order);
    assert_eq!(a.classes.count(), b.classes.count());
    for c in 0..a.classes.count() {
        assert_eq!(a.classes.name(c), b.classes.name(c));
    }
    assert_eq!(a.roots, b.roots);
    assert_eq!(a.thread_locals, b.thread_locals);
    assert_eq!(a.reachable_bytes, b.reachable_bytes);
    assert_eq!(a.unreachable_objects, b.unreachable_objects);
    assert_eq!(a.unreachable_bytes, b.unreachable_bytes);
}

fn report(view: &HeapView<'_>, index: &verne_index::HeapView<'_>, src: &MemorySource) -> String {
    let threads = thread_objects(view);
    let mut buf = Vec::new();
    let names = ThreadNames::resolve(&threads, |id| match index.address_of(id) {
        Some(a) => index.thread_name(src, a, &mut buf),
        None => Ok(None),
    })
    .unwrap();
    let r = analyze(view, None, &names, &Options::default());
    serde_json::to_string(&r).unwrap()
}

#[test]
fn stored_index_gives_the_same_engine_view() {
    let src = MemorySource::new(dump());
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let mem_index = hi.view(&s.strings).unwrap();
    let mem = HeapView::from_view(&mem_index).unwrap();
    // The in-memory index's own constructor agrees with the one through its borrowed view.
    same(&HeapView::from_index(&hi).unwrap(), &mem);

    let tmp = tempfile::tempdir().unwrap();
    let fp = Fingerprint::compute(&src, UNIX_EPOCH).unwrap();
    let dir = tmp.path().join(fp.folder_name());
    let opts = BuildOptions::default();
    let build = |want| {
        ensure_index(
            &src,
            Path::new("/dumps/t.hprof"),
            &fp,
            &dir,
            want,
            false,
            &opts,
            &mut |_| {},
        )
        .unwrap()
    };
    build(Stage::Graph);
    {
        let idx = StoredIndex::open(&dir).unwrap();
        let v = idx.view().unwrap();
        assert_eq!(
            HeapView::from_view(&v).unwrap_err(),
            verne_engine::EngineError::NoFullStage
        );
    }
    build(Stage::Full);
    let idx = StoredIndex::open(&dir).unwrap();
    let disk_index = idx.view().unwrap();
    let disk = HeapView::from_view(&disk_index).unwrap();
    same(&mem, &disk);
    assert_eq!(disk.unreachable_objects, 2);
    assert_eq!(
        report(&mem, &mem_index, &src),
        report(&disk, &disk_index, &src)
    );
}

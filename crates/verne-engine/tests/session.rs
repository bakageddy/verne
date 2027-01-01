//! [`Session`] over both owners (an index folder and an in-memory index) gives the same answers,
//! and the paged queries a view pages through (references of a large array with nulls, distinct
//! referrers, dominator children, instance lists, array elements) agree with the whole lists.

#![cfg(not(target_family = "wasm"))]
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
)]

use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use verne_engine::{
    DomChildren, InstanceOrder, Query, RefCursor, Referrers, Session, Via, array_page,
    for_each_outgoing, instances_of, sort_instances, vias_to,
};
use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRootKind, IdSize, LoadClass, Value};
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_index::{IndexOptions, build_index, scan};
use verne_store::index::Stage;
use verne_store::{DumpSource, Fingerprint, MemorySource};

const C_OBJECT: u64 = 0x1000;
const C_CLASS: u64 = 0x1100;
const C_LOADER: u64 = 0x1200;
const C_NODE: u64 = 0x1300;
const C_ARR: u64 = 0x1500;
const C_LONGS: u64 = 0x1600;
const S_NEXT: u64 = 0x50;
/// Elements of the big array: every third is null, so references and indexes differ.
const ELEMENTS: u64 = 20_000;
const NODES: u64 = 3000;
const ARRAY: u64 = 0x80_0000;
const LONGS: u64 = 0x90_0000;

fn node(i: u64) -> u64 {
    0x10_0000 + i * 0x20
}

fn dump() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    for (serial, (c, n)) in (1u32..).zip([
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_NODE, "com/example/Node"),
        (C_ARR, "[Lcom/example/Node;"),
        (C_LONGS, "[J"),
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
    // Nodes point at the next one; node 0 is referred to by every one of them, and many times by
    // the array, so it has many referrers and references.
    for i in 0..NODES {
        let next = if i + 1 == NODES { node(0) } else { node(i + 1) };
        b.instance(node(i), 0, C_NODE, &[Value::Object(next)]);
    }
    let elems: Vec<u64> = (0..ELEMENTS)
        .map(|i| if i % 3 == 1 { 0 } else { node(i % NODES) })
        .collect();
    b.object_array(ARRAY, 0, C_ARR, &elems);
    let longs: Vec<Value> = (0..1000).map(Value::Long).collect();
    b.primitive_array(LONGS, 0, BasicType::Long, &longs);
    b.simple_root(GcRootKind::JniGlobal, ARRAY);
    b.simple_root(GcRootKind::JniGlobal, LONGS);
    b.end_segment().heap_dump_end();
    b.finish()
}

/// Every check, over one session.
fn check(session: &Session) {
    session
        .with(|q: &Query<'_, '_>| {
            let view = q.index;
            let objects = &q.objects;
            let array = objects.id_at(ARRAY).unwrap();
            // References of the array: pages through one cursor, in any order, equal the list.
            let mut all: Vec<(Via<'_>, u32)> = Vec::new();
            for_each_outgoing(objects, array, |v, t| {
                all.push((v, t));
                true
            })
            .unwrap();
            assert_eq!(all.len() as u64, view.outbound_of(array).len() as u64);
            let mut cursor = RefCursor::new(view, array);
            assert_eq!(cursor.total(), all.len() as u64);
            for &(from, n) in &[
                (0u64, 30u64),
                (9000, 40),
                (13_000, 64),
                (100, 10),
                (13_330, 5),
            ] {
                let mut got = Vec::new();
                cursor
                    .visit(objects, from, |k, v, t| {
                        got.push((k, v, t));
                        (got.len() as u64) < n
                    })
                    .unwrap();
                for (k, v, t) in got {
                    assert_eq!((v, t), all[k as usize], "reference {k}");
                }
            }
            // Referrers of node 0: distinct, ascending, each found by number.
            let n0 = objects.id_at(node(0)).unwrap();
            let sources = view.full.as_ref().unwrap().inbound_of(n0);
            let mut distinct = sources.to_vec();
            distinct.dedup();
            let r = Referrers::new(sources);
            assert_eq!(r.len(), distinct.len() as u64);
            for (i, &d) in distinct.iter().enumerate() {
                assert_eq!(r.get(sources, i as u64), Some(d));
            }
            let vias = vias_to(objects, array, n0).unwrap();
            let want = (0..ELEMENTS)
                .filter(|i| i % 3 != 1 && i % NODES == 0)
                .count();
            assert_eq!(vias.len(), want);
            // Dominator children by number equal the walk.
            let heap = q.heap().unwrap();
            for node in [None, Some(array)] {
                let walk: Vec<u32> = match node {
                    None => heap.top_level().collect(),
                    Some(n) => heap.children(n).collect(),
                };
                let c = DomChildren::new(heap, node);
                assert_eq!(c.len(), walk.len() as u64);
                for (i, &w) in walk.iter().enumerate() {
                    assert_eq!(c.get(heap, i as u64), Some(w));
                }
            }
            // Instances of the node class, sorted by retained size.
            let class = view.class_of(n0).unwrap();
            let mut ids = instances_of(view, class, true);
            assert_eq!(ids.len() as u64, NODES);
            sort_instances(view, &mut ids, InstanceOrder::Retained, true);
            let r = view.full.as_ref().unwrap().retained;
            assert!(ids.windows(2).all(|w| r[w[0] as usize] >= r[w[1] as usize]));
            // Array elements, a page from the middle.
            let longs = objects.id_at(LONGS).unwrap();
            let page = array_page(objects, longs, 500, 20, 0).unwrap().unwrap();
            assert_eq!(page.length, 1000);
            assert_eq!(page.elements.len(), 20);
            assert_eq!(page.elements[0].index, 500);
            let page = array_page(objects, array, ELEMENTS - 3, 20, 0)
                .unwrap()
                .unwrap();
            assert_eq!(page.elements.len(), 3);
            assert!(array_page(objects, n0, 0, 20, 0).unwrap().is_none());
        })
        .unwrap();
    assert!(session.thread_names().is_ok());
}

#[test]
fn stored_and_in_memory_sessions_answer_alike() {
    let bytes = dump();
    let src: Arc<dyn DumpSource> = Arc::new(MemorySource::new(bytes));
    let s = scan(&*src).unwrap();
    let hi = build_index(&*src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let mem = Session::in_memory(hi, s, src.clone()).unwrap();
    assert!(mem.has_full());
    check(&mem);

    let tmp = tempfile::tempdir().unwrap();
    let fp = Fingerprint::compute(&*src, UNIX_EPOCH).unwrap();
    let dir = tmp.path().join(fp.folder_name());
    let opts = BuildOptions::default();
    let build = |want| {
        ensure_index(
            &*src,
            Path::new("/dumps/s.hprof"),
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
    let graph = Session::stored(StoredIndex::open(&dir).unwrap(), src.clone()).unwrap();
    assert!(!graph.has_full());
    graph
        .with(|q| {
            assert!(q.heap.is_none());
            let array = q.objects.id_at(ARRAY).unwrap();
            assert_eq!(
                RefCursor::new(q.index, array).total(),
                q.index.outbound_of(array).len() as u64
            );
        })
        .unwrap();
    build(Stage::Full);
    let full = Session::stored(StoredIndex::open(&dir).unwrap(), src).unwrap();
    assert!(full.has_full());
    check(&full);
}

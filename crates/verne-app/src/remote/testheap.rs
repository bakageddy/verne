//! A tiny heap indexed in memory, for the protocol tests.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use verne_engine::Session;
use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRoot, GcRootKind, IdSize, LoadClass, Value};
use verne_index::{IndexOptions, build_index, scan};
use verne_store::MemorySource;

use super::proto::DumpRef;
use super::server::Opener;
use crate::adapter::{Heap, RunInfo};

/// Indexes `dump` in memory (both stages).
pub(crate) fn heap_of(dump: Vec<u8>) -> Arc<Heap> {
    let src = MemorySource::new(dump);
    let scan = scan(&src).unwrap();
    let index = build_index(&src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
    let session = Session::in_memory(index, scan, Arc::new(src)).unwrap();
    Arc::new(Heap::new(session, RunInfo::default()))
}

/// Opens `Path("tiny")` as [`tiny_dump`] and `Path("junk")` as bytes that are not a dump;
/// refuses anything else.
pub(crate) fn tiny_opener() -> Opener {
    Box::new(|source| match source {
        DumpRef::Path(p) if p == "tiny" => Ok(Arc::new(MemorySource::new(tiny_dump()))),
        DumpRef::Path(p) if p == "junk" => {
            Ok(Arc::new(MemorySource::new(b"not a heap dump".to_vec())))
        }
        other => Err(format!("no such dump: {other:?}")),
    })
}

/// A few classes in two packages, one with its own loader, a reference chain, an array,
/// a `byte[]` and an object no root reaches.
pub(crate) fn tiny_dump() -> Vec<u8> {
    const OBJECT: u64 = 0x100;
    const CLASS: u64 = 0x108;
    const LOADER: u64 = 0x110;
    const OBJECTS: u64 = 0x118;
    const ALPHA: u64 = 0x200;
    const BETA: u64 = 0x208;
    const MY_LOADER: u64 = 0x210;
    let classes: [(u64, &str, u64, bool); 7] = [
        (OBJECT, "java/lang/Object", 0, false),
        (CLASS, "java/lang/Class", OBJECT, false),
        (LOADER, "java/lang/ClassLoader", OBJECT, false),
        (OBJECTS, "[Ljava/lang/Object;", OBJECT, false),
        (ALPHA, "com/example/a/Alpha", OBJECT, true),
        (BETA, "com/example/b/Beta", OBJECT, true),
        (MY_LOADER, "com/example/Loader", LOADER, false),
    ];
    let mut b = HprofBuilder::new(IdSize::U8);
    let next_field = 1;
    b.utf8(next_field, "next");
    for (serial, &(id, name, _, _)) in (1u32..).zip(&classes) {
        let name_id = 0x1000 + u64::from(serial);
        b.utf8(name_id, name);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: id,
            stack_trace_serial: 0,
            name_id,
        });
    }
    let loader = 0x5000;
    b.begin_segment();
    for &(id, _, superclass, has_next) in &classes {
        let fields: &[(u64, BasicType)] = if has_next {
            &[(next_field, BasicType::Object)]
        } else {
            &[]
        };
        b.class_dump(&ClassDumpSpec {
            class_id: id,
            super_class_id: superclass,
            class_loader_id: if id == BETA { loader } else { 0 },
            instance_size: if has_next { 8 } else { 0 },
            instance_fields: fields,
            static_fields: &[],
            ..ClassDumpSpec::default()
        });
    }
    let (a1, a2, a3, b1, b2, arr, bytes) = (0x6000, 0x6010, 0x6020, 0x6030, 0x6040, 0x6050, 0x6060);
    b.instance(loader, 0, MY_LOADER, &[]);
    b.instance(a1, 0, ALPHA, &[Value::Object(a2)]);
    b.instance(a2, 0, ALPHA, &[Value::Object(a3)]);
    b.instance(a3, 0, ALPHA, &[Value::Object(0)]);
    b.instance(b1, 0, BETA, &[Value::Object(bytes)]);
    b.instance(b2, 0, BETA, &[Value::Object(a1)]);
    b.object_array(arr, 0, OBJECTS, &[a1, b1]);
    b.primitive_array_raw(bytes, 0, BasicType::Byte, 100, &[0u8; 100]);
    for object in [arr, loader] {
        b.root(&GcRoot {
            kind: GcRootKind::JniGlobal,
            object_id: object,
            thread_serial: None,
            frame: None,
            jni_global_ref_id: None,
            stack_trace_serial: None,
        });
    }
    b.end_segment().heap_dump_end();
    b.finish()
}

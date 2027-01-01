//! A synthetic dump with known structure, indexed at both stages, and helpers to query it.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::missing_panics_doc
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{
    BasicType, GcRoot, GcRootKind, IdSize, LoadClass, StackFrame, StartThread, Value,
};
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_sql::arrow::array::{Array, RecordBatch};
use verne_sql::arrow::util::display::{ArrayFormatter, FormatOptions};
use verne_sql::{Options, Sql};
use verne_store::index::Stage;
use verne_store::{Fingerprint, MemorySource};

pub const C_OBJECT: u64 = 0x1000;
pub const C_CLASS: u64 = 0x1100;
pub const C_LOADER: u64 = 0x1200;
pub const C_NODE: u64 = 0x1300;
pub const C_THREAD: u64 = 0x1400;
pub const C_ARR: u64 = 0x1500;
pub const C_LEAF: u64 = 0x1600;
const S_NEXT: u64 = 0x50;
const S_COUNT: u64 = 0x51;
const S_HEAD: u64 = 0x52;
const S_RUN: u64 = 0x53;
const S_MAIN: u64 = 0x54;
const S_SIG: u64 = 0x55;
const S_FILE: u64 = 0x56;
const S_THREAD_NAME: u64 = 0x57;
const S_INNER: u64 = 0x58;

pub fn node(i: u64) -> u64 {
    0x10_0000 + i * 0x20
}

pub const THREAD: u64 = 0x4_0000;
pub const ARRAY: u64 = 0x3_0000;

/// `nodes` nodes in chains of ten; an array (a JNI global) holds the heads of all chains but
/// the first; a thread holds the first chain and a leaf through frame roots; two leaves
/// refer to each other and are unreachable; `Node` has statics `COUNT = 42` and `HEAD`.
#[allow(clippy::too_many_lines)] // one record after another
pub fn dump(nodes: u64) -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    for (serial, (c, n)) in (1u32..).zip([
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_NODE, "com/example/Node"),
        (C_THREAD, "java/lang/Thread"),
        (C_ARR, "[Lcom/example/Node;"),
        (C_LEAF, "com/example/Leaf"),
    ]) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    for (id, s) in [
        (S_NEXT, "next"),
        (S_COUNT, "COUNT"),
        (S_HEAD, "HEAD"),
        (S_RUN, "run"),
        (S_MAIN, "work"),
        (S_SIG, "()V"),
        (S_FILE, "Node.java"),
        (S_THREAD_NAME, "worker-1"),
        (S_INNER, "inner"),
    ] {
        b.utf8(id, s);
    }
    b.stack_frame(&StackFrame {
        frame_id: 0x900,
        method_name_id: S_INNER,
        method_signature_id: S_SIG,
        source_file_id: S_FILE,
        class_serial: 4,
        line: 12,
    });
    b.stack_frame(&StackFrame {
        frame_id: 0x901,
        method_name_id: S_RUN,
        method_signature_id: S_SIG,
        source_file_id: 0,
        class_serial: 5,
        line: -1,
    });
    b.stack_trace(7, 1, &[0x900, 0x901]);
    b.start_thread(&StartThread {
        thread_serial: 1,
        thread_id: THREAD,
        stack_trace_serial: 7,
        name_id: S_THREAD_NAME,
        group_name_id: 0,
        parent_group_name_id: 0,
    });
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
        static_fields: &[(S_COUNT, Value::Int(42)), (S_HEAD, Value::Object(node(0)))],
        ..ClassDumpSpec::default()
    });
    b.class_dump(&ClassDumpSpec {
        class_id: C_LEAF,
        super_class_id: C_NODE,
        instance_size: 8,
        ..ClassDumpSpec::default()
    });
    for i in 0..nodes {
        let next = if i % 10 == 9 || i + 1 == nodes {
            0
        } else {
            node(i + 1)
        };
        b.instance(node(i), 0, C_NODE, &[Value::Object(next)]);
    }
    let elems: Vec<u64> = (10..nodes).step_by(10).map(node).collect();
    b.object_array(ARRAY, 0, C_ARR, &elems);
    // Leaves: one held by the thread's second frame, two unreachable ones in a cycle.
    let leaf = |i: u64| 0x8_0000 + i * 0x20;
    b.instance(leaf(0), 0, C_LEAF, &[Value::Object(0)]);
    b.instance(leaf(1), 0, C_LEAF, &[Value::Object(leaf(2))]);
    b.instance(leaf(2), 0, C_LEAF, &[Value::Object(leaf(1))]);
    b.instance(THREAD, 0, C_THREAD, &[]);
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: THREAD,
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: Some(0),
        stack_trace_serial: Some(7),
    });
    for (obj, frame) in [(node(0), 0), (leaf(0), 1)] {
        b.root(&GcRoot {
            kind: GcRootKind::JavaFrame,
            object_id: obj,
            thread_serial: Some(1),
            frame: Some(frame),
            jni_global_ref_id: Some(0),
            stack_trace_serial: Some(0),
        });
    }
    b.simple_root(GcRootKind::JniGlobal, ARRAY);
    b.simple_root(GcRootKind::StickyClass, C_NODE);
    b.end_segment().heap_dump_end();
    b.finish()
}

/// The dump indexed twice: once at the graph stage only, once at the full stage.
pub struct Indexed {
    pub tmp: tempfile::TempDir,
    pub src: Arc<MemorySource>,
    pub graph: PathBuf,
    pub full: PathBuf,
}

pub fn indexed(nodes: u64) -> Indexed {
    let src = Arc::new(MemorySource::new(dump(nodes)));
    let tmp = tempfile::tempdir().unwrap();
    let fp = Fingerprint::compute(&*src, UNIX_EPOCH).unwrap();
    let build = |dir: &Path, want| {
        ensure_index(
            &*src,
            Path::new("/dumps/t.hprof"),
            &fp,
            dir,
            want,
            false,
            &BuildOptions::default(),
            &mut |_| {},
        )
        .unwrap();
    };
    let graph = tmp.path().join("graph").join(fp.folder_name());
    let full = tmp.path().join("full").join(fp.folder_name());
    build(&graph, Stage::Graph);
    build(&full, Stage::Full);
    Indexed {
        tmp,
        src,
        graph,
        full,
    }
}

impl Indexed {
    pub fn sql(&self, full: bool) -> Sql {
        self.sql_with(full, |_| {})
    }

    pub fn sql_with(&self, full: bool, f: impl FnOnce(&mut Options)) -> Sql {
        let dir = if full { &self.full } else { &self.graph };
        let idx = Arc::new(StoredIndex::open(dir).unwrap());
        let mut o = Options::new(self.tmp.path().join("scratch"));
        o.dump = Some(Arc::clone(&self.src) as Arc<dyn verne_store::DumpSource>);
        f(&mut o);
        Sql::open(idx, &o).unwrap()
    }

    pub fn stored(&self, full: bool) -> StoredIndex {
        StoredIndex::open(if full { &self.full } else { &self.graph }).unwrap()
    }
}

/// Every row of a result as text cells (NULL as "NULL").
pub fn rows(batches: &[RecordBatch]) -> Vec<Vec<String>> {
    let opts = FormatOptions::default().with_null("NULL");
    let mut out = Vec::new();
    for b in batches {
        let f: Vec<ArrayFormatter<'_>> = b
            .columns()
            .iter()
            .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts).unwrap())
            .collect();
        for i in 0..b.num_rows() {
            out.push(f.iter().map(|x| x.value(i).to_string()).collect());
        }
    }
    out
}

/// Runs `q` and returns its rows as text.
pub fn query(sql: &Sql, q: &str) -> Vec<Vec<String>> {
    rows(&sql.collect(q).unwrap_or_else(|e| panic!("{q}: {e}")))
}

/// A one-column result as `u64`s.
pub fn numbers(sql: &Sql, q: &str) -> Vec<u64> {
    query(sql, q)
        .into_iter()
        .map(|r| r[0].parse().unwrap_or_else(|_| panic!("{q}: {r:?}")))
        .collect()
}

/// The text of `EXPLAIN q` (physical plan).
pub fn explain(sql: &Sql, q: &str) -> String {
    let b = sql.collect(&format!("EXPLAIN {q}")).unwrap();
    rows(&b)
        .into_iter()
        .map(|r| r.join(" | "))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn len(b: &[RecordBatch]) -> usize {
    b.iter().map(RecordBatch::num_rows).sum()
}

pub fn _unused(a: &dyn Array) -> usize {
    a.len()
}

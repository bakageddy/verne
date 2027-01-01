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
    dump_with(nodes, false)
}

/// [`dump`], and with `rich` what objects hold: strings (JDK 9+ layout, three of them
/// "alpha"), a `HashMap` of two entries, an `ArrayList` of two, `java.lang.System.props`
/// (a `Properties` over a `Hashtable`), an `Integer`, a `Holder` with primitive and reference
/// fields, and a thread whose name is only in its `name` field; and, unreachable, `nodes`
/// more strings `s0`, `s1`, ... each in an `Object[1]`.
#[allow(clippy::too_many_lines)] // one record after another
pub fn dump_with(nodes: u64, rich: bool) -> Vec<u8> {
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
    if rich {
        for (serial, (c, n)) in (100u32..).zip(RICH_CLASSES) {
            b.utf8(u64::from(serial) + 0x1000, n);
            b.load_class(&LoadClass {
                class_serial: serial,
                class_id: c,
                stack_trace_serial: 0,
                name_id: u64::from(serial) + 0x1000,
            });
        }
        for (id, s) in RICH_NAMES {
            b.utf8(id, s);
        }
    }
    b.begin_segment();
    if rich {
        rich_objects(&mut b);
        // Unreachable: `nodes` strings "s<i>", each in an Object[1] of its own.
        for i in 0..nodes {
            let t = format!("s{i}");
            let (a, st, arr) = (
                0x100_0000 + i * 0x40,
                0x100_0010 + i * 0x40,
                0x100_0020 + i * 0x40,
            );
            b.primitive_array_raw(
                a,
                0,
                BasicType::Byte,
                u32::try_from(t.len()).unwrap(),
                t.as_bytes(),
            );
            b.instance(st, 0, C_STRING, &[Value::Object(a), Value::Byte(0)]);
            b.object_array(arr, 0, C_OBJARR, &[st]);
        }
    }
    for (c, sup) in [
        (C_OBJECT, 0),
        (C_CLASS, C_OBJECT),
        (C_LOADER, C_OBJECT),
        (C_THREAD, C_OBJECT),
        (C_ARR, C_OBJECT),
    ] {
        if rich && c == C_THREAD {
            // java.lang.Thread declares its name.
            b.class_dump(&ClassDumpSpec {
                class_id: c,
                super_class_id: sup,
                instance_size: 8,
                instance_fields: &[(F_NAME, BasicType::Object)],
                ..ClassDumpSpec::default()
            });
            continue;
        }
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
    let no_name: &[Value] = if rich { &[Value::Object(0)] } else { &[] };
    b.instance(THREAD, 0, C_THREAD, no_name);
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

pub const C_STRING: u64 = 0x2000;
pub const C_HASHMAP: u64 = 0x2100;
pub const C_NODE_HM: u64 = 0x2200;
pub const C_ARRAYLIST: u64 = 0x2300;
pub const C_OBJARR: u64 = 0x2400;
pub const C_INTEGER: u64 = 0x2500;
pub const C_SYSTEM: u64 = 0x2600;
pub const C_HASHTABLE: u64 = 0x2700;
pub const C_PROPERTIES: u64 = 0x2800;
pub const C_HT_ENTRY: u64 = 0x2900;
pub const C_HOLDER: u64 = 0x2a00;
pub const C_NAMED_THREAD: u64 = 0x2b00;
pub const HOLDER: u64 = 0x9_0000;
pub const MAP: u64 = 0x9_0100;
pub const LIST: u64 = 0x9_0200;
pub const NAMED_THREAD: u64 = 0x9_0300;
pub const EMPTY_LIST: u64 = 0x9_0400;

const RICH_CLASSES: [(u64, &str); 12] = [
    (C_STRING, "java/lang/String"),
    (C_HASHMAP, "java/util/HashMap"),
    (C_NODE_HM, "java/util/HashMap$Node"),
    (C_ARRAYLIST, "java/util/ArrayList"),
    (C_OBJARR, "[Ljava/lang/Object;"),
    (C_INTEGER, "java/lang/Integer"),
    (C_SYSTEM, "java/lang/System"),
    (C_HASHTABLE, "java/util/Hashtable"),
    (C_PROPERTIES, "java/util/Properties"),
    (C_HT_ENTRY, "java/util/Hashtable$Entry"),
    (C_HOLDER, "com/example/Holder"),
    (C_NAMED_THREAD, "com/example/NamedThread"),
];

const F_VALUE: u64 = 0x60;
const F_CODER: u64 = 0x61;
const F_TABLE: u64 = 0x62;
const F_SIZE: u64 = 0x63;
const F_HASH: u64 = 0x64;
const F_KEY: u64 = 0x65;
const F_NEXT: u64 = 0x66;
const F_ELEMENTS: u64 = 0x67;
const F_PROPS: u64 = 0x68;
const F_COUNT: u64 = 0x69;
const F_FLAG: u64 = 0x6a;
const F_NAME: u64 = 0x6b;
const F_MAP: u64 = 0x6c;
const F_LIST: u64 = 0x6d;
const F_RATIO: u64 = 0x6e;
const F_LETTER: u64 = 0x6f;

const RICH_NAMES: [(u64, &str); 16] = [
    (F_VALUE, "value"),
    (F_CODER, "coder"),
    (F_TABLE, "table"),
    (F_SIZE, "size"),
    (F_HASH, "hash"),
    (F_KEY, "key"),
    (F_NEXT, "next"),
    (F_ELEMENTS, "elementData"),
    (F_PROPS, "props"),
    (F_COUNT, "count"),
    (F_FLAG, "flag"),
    (F_NAME, "name"),
    (F_MAP, "map"),
    (F_LIST, "list"),
    (F_RATIO, "ratio"),
    (F_LETTER, "letter"),
];

/// The texts of the rich dump's strings, by address.
pub const TEXTS: [(u64, &str); 8] = [
    (0xA_0000, "alpha"),
    (0xA_0100, "alpha"),
    (0xA_0200, "alpha"),
    (0xA_0300, "beta"),
    (0xA_0400, "gr\u{fc}n \u{1F600}"),
    (0xA_0500, "java.version"),
    (0xA_0600, "21"),
    (0xA_0700, "worker-name"),
];

#[allow(clippy::too_many_lines)] // one record after another
fn rich_objects(b: &mut HprofBuilder) {
    use BasicType::{Boolean, Byte, Char, Double, Int, Object};
    let class =
        |b: &mut HprofBuilder, c, sup, fields: &[(u64, BasicType)], statics: &[(u64, Value)]| {
            let size = fields.iter().map(|f| u32::from(f.1.size(IdSize::U8))).sum();
            b.class_dump(&ClassDumpSpec {
                class_id: c,
                super_class_id: sup,
                instance_size: size,
                instance_fields: fields,
                static_fields: statics,
                ..ClassDumpSpec::default()
            });
        };
    class(
        b,
        C_STRING,
        C_OBJECT,
        &[(F_VALUE, Object), (F_CODER, Byte)],
        &[],
    );
    class(
        b,
        C_HASHMAP,
        C_OBJECT,
        &[(F_TABLE, Object), (F_SIZE, Int)],
        &[],
    );
    let node = [
        (F_HASH, Int),
        (F_KEY, Object),
        (F_VALUE, Object),
        (F_NEXT, Object),
    ];
    class(b, C_NODE_HM, C_OBJECT, &node, &[]);
    class(b, C_HT_ENTRY, C_OBJECT, &node, &[]);
    class(
        b,
        C_ARRAYLIST,
        C_OBJECT,
        &[(F_SIZE, Int), (F_ELEMENTS, Object)],
        &[],
    );
    class(b, C_OBJARR, C_OBJECT, &[], &[]);
    class(b, C_INTEGER, C_OBJECT, &[(F_VALUE, Int)], &[]);
    class(
        b,
        C_HASHTABLE,
        C_OBJECT,
        &[(F_TABLE, Object), (F_COUNT, Int)],
        &[],
    );
    class(b, C_PROPERTIES, C_HASHTABLE, &[], &[]);
    class(
        b,
        C_SYSTEM,
        C_OBJECT,
        &[],
        &[(F_PROPS, Value::Object(0xB_0000))],
    );
    class(
        b,
        C_HOLDER,
        C_OBJECT,
        &[
            (F_COUNT, Int),
            (F_FLAG, Boolean),
            (F_RATIO, Double),
            (F_LETTER, Char),
            (F_NAME, Object),
            (F_MAP, Object),
            (F_LIST, Object),
        ],
        &[],
    );
    class(b, C_NAMED_THREAD, C_THREAD, &[], &[]);
    for (i, (s, t)) in TEXTS.iter().enumerate() {
        let a = 0xC_0000 + i as u64 * 0x100;
        let latin1 = t.chars().all(|c| u32::from(c) < 256);
        let data: Vec<u8> = if latin1 {
            t.chars()
                .map(|c| u8::try_from(u32::from(c)).unwrap())
                .collect()
        } else {
            t.encode_utf16().flat_map(u16::to_le_bytes).collect()
        };
        b.primitive_array_raw(a, 0, Byte, u32::try_from(data.len()).unwrap(), &data);
        let coder = i8::from(!latin1);
        b.instance(*s, 0, C_STRING, &[Value::Object(a), Value::Byte(coder)]);
    }
    let seven = 0xB_0100;
    b.instance(seven, 0, C_INTEGER, &[Value::Int(7)]);
    // HashMap {alpha: 7, beta: null} in a table of 4, both in one bucket.
    let n1 = 0xB_0200;
    let n2 = 0xB_0300;
    let hm_node = |key: u64, value: u64, next: u64| {
        [
            Value::Int(0),
            Value::Object(key),
            Value::Object(value),
            Value::Object(next),
        ]
    };
    b.instance(n1, 0, C_NODE_HM, &hm_node(0xA_0000, seven, n2));
    b.instance(n2, 0, C_NODE_HM, &hm_node(0xA_0300, 0, 0));
    b.object_array(0xB_0400, 0, C_OBJARR, &[0, n1, 0, 0]);
    b.instance(MAP, 0, C_HASHMAP, &[Value::Object(0xB_0400), Value::Int(2)]);
    // ArrayList [alpha, gruen] in an array of 4.
    b.object_array(0xB_0500, 0, C_OBJARR, &[0xA_0100, 0xA_0400, 0, 0]);
    b.instance(
        LIST,
        0,
        C_ARRAYLIST,
        &[Value::Int(2), Value::Object(0xB_0500)],
    );
    // System.props: {java.version: 21}.
    let e = 0xB_0600;
    b.instance(e, 0, C_HT_ENTRY, &hm_node(0xA_0500, 0xA_0600, 0));
    // An empty ArrayList.
    b.object_array(0xB_0900, 0, C_OBJARR, &[]);
    b.instance(
        EMPTY_LIST,
        0,
        C_ARRAYLIST,
        &[Value::Int(0), Value::Object(0xB_0900)],
    );
    b.object_array(0xB_0700, 0, C_OBJARR, &[e, 0]);
    b.instance(
        0xB_0000,
        0,
        C_PROPERTIES,
        &[Value::Object(0xB_0700), Value::Int(1)],
    );
    b.instance(
        HOLDER,
        0,
        C_HOLDER,
        &[
            Value::Int(-3),
            Value::Boolean(true),
            Value::Double(1.5),
            Value::Char(u16::from(b'x')),
            Value::Object(0xA_0200),
            Value::Object(MAP),
            Value::Object(LIST),
        ],
    );
    b.instance(NAMED_THREAD, 0, C_NAMED_THREAD, &[Value::Object(0xA_0700)]);
    b.root(&GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: NAMED_THREAD,
        thread_serial: Some(2),
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: Some(0),
    });
    for r in [HOLDER, C_SYSTEM, 0xA_0300, EMPTY_LIST] {
        b.simple_root(GcRootKind::JniGlobal, r);
    }
}

/// The dump indexed twice: once at the graph stage only, once at the full stage.
pub struct Indexed {
    pub tmp: tempfile::TempDir,
    pub src: Arc<MemorySource>,
    pub graph: PathBuf,
    pub full: PathBuf,
}

pub fn indexed(nodes: u64) -> Indexed {
    indexed_bytes(dump(nodes))
}

/// [`dump_with`] `(nodes, true)`, indexed.
pub fn indexed_rich(nodes: u64) -> Indexed {
    indexed_bytes(dump_with(nodes, true))
}

pub fn indexed_bytes(bytes: Vec<u8>) -> Indexed {
    let src = Arc::new(MemorySource::new(bytes));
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

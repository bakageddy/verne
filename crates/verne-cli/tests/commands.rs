//! The stable commands, run as a user would: outputs, exit codes, and a second run that does
//! no work. Over a small dump made with the testkit builder.

#![allow(
    clippy::too_many_lines,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::many_single_char_names
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value as Json;
use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRootKind, IdSize, LoadClass, Value};

const C_OBJECT: u64 = 0x1000;
const C_CLASS: u64 = 0x1100;
const C_LOADER: u64 = 0x1200;
const C_NODE: u64 = 0x1300;
const C_BYTES: u64 = 0x1400;
const S_FIELD: u64 = 0x50;

/// Roots -> a -> b -> bytes; c -> d unreachable.
fn small_dump() -> Vec<u8> {
    small_dump_with(0)
}

/// [`small_dump`] with `extra` more `Node`s, each a GC root.
fn small_dump_with(extra: u64) -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    for (serial, (c, n)) in (1u32..).zip([
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_NODE, "com/example/Node"),
        (C_BYTES, "[B"),
    ]) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    b.utf8(S_FIELD, "next");
    b.begin_segment();
    for (c, sup) in [
        (C_OBJECT, 0),
        (C_CLASS, C_OBJECT),
        (C_LOADER, C_OBJECT),
        (C_BYTES, C_OBJECT),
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
        instance_fields: &[(S_FIELD, BasicType::Object)],
        ..ClassDumpSpec::default()
    });
    let bytes: Vec<Value> = (0..100).map(Value::Byte).collect();
    b.instance(0x2_0000, 0, C_NODE, &[Value::Object(0x2_0100)]);
    b.instance(0x2_0100, 0, C_NODE, &[Value::Object(0x2_0200)]);
    b.primitive_array(0x2_0200, 0, BasicType::Byte, &bytes);
    b.instance(0x2_0300, 0, C_NODE, &[Value::Object(0x2_0400)]);
    b.instance(0x2_0400, 0, C_NODE, &[Value::Object(0)]);
    b.simple_root(GcRootKind::JniGlobal, 0x2_0000);
    b.simple_root(GcRootKind::StickyClass, C_NODE);
    for i in 0..extra {
        let a = 0x3_0000 + 0x100 * i;
        b.instance(a, 0, C_NODE, &[Value::Object(0)]);
        b.simple_root(GcRootKind::JniGlobal, a);
    }
    b.end_segment().heap_dump_end();
    b.finish()
}

struct Env {
    tmp: tempfile::TempDir,
    dump: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dump = tmp.path().join("test.hprof");
        std::fs::write(&dump, small_dump()).unwrap();
        Self { tmp, dump }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("indexes")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_verne"))
            .args(args)
            .env("VERNE_INDEX_DIR", self.root())
            // No user config file.
            .env("VERNE_CONFIG", self.tmp.path().join("none.toml"))
            .output()
            .unwrap()
    }

    fn dump_arg(&self) -> &str {
        self.dump.to_str().unwrap()
    }

    /// Runs a command with `--format json`, expecting success, and parses stdout.
    fn json(&self, args: &[&str]) -> Json {
        let mut a = args.to_vec();
        a.extend(["--format", "json"]);
        let out = self.run(&a);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn index_folders(root: &Path) -> usize {
    std::fs::read_dir(root).map_or(0, |d| {
        d.filter(|e| e.as_ref().unwrap().path().is_dir()).count()
    })
}

#[test]
fn index_builds_once_and_reuses() {
    let e = Env::new();
    let d = e.dump_arg();
    let info = e.json(&["info", d]);
    assert_eq!(info["index"]["state"], "none");
    assert_eq!(info["header"]["id_size"], 8);
    assert_eq!(index_folders(&e.root()), 0, "info builds nothing");

    let r = e.json(&["index", d]);
    assert_eq!(r["stage"], "graph");
    assert_eq!(r["built"], serde_json::json!(["graph"]));
    // Five heap objects, their classes' objects, and the synthetic system class loader.
    let objects = r["counts"]["objects"].as_u64().unwrap();
    assert!(objects >= 10, "{objects}");
    let dir = PathBuf::from(r["index_dir"].as_str().unwrap());
    assert!(dir.starts_with(e.root()));

    let r = e.json(&["index", d]);
    assert_eq!(r["built"], serde_json::json!([]), "second run does no work");

    let r = e.json(&["index", d, "--full"]);
    assert_eq!(r["stage"], "full");
    assert_eq!(r["built"], serde_json::json!(["full"]));
    assert_eq!(r["counts"]["unreachable_objects"], 2);
    let r = e.json(&["index", d, "--full"]);
    assert_eq!(r["built"], serde_json::json!([]));
    let r = e.json(&["index", d, "--force"]);
    assert_eq!(r["stage"], "graph");
    assert_eq!(r["built"], serde_json::json!(["graph"]));

    let info = e.json(&["info", d]);
    assert_eq!(info["index"]["state"], "graph");
    assert_eq!(info["counts"]["objects"], objects);
    assert_eq!(index_folders(&e.root()), 1);
}

fn class<'a>(h: &'a Json, name: &str) -> &'a Json {
    h["classes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["class"] == name)
        .unwrap_or_else(|| panic!("no {name} in {h}"))
}

#[test]
fn histogram_counts_all_objects_then_reachable_ones() {
    let e = Env::new();
    let d = e.dump_arg();
    // Builds the graph stage itself.
    let h = e.json(&["histogram", d]);
    assert_eq!(h["stage"], "graph");
    assert_eq!(h["objects_counted"], "all");
    let node = class(&h, "com.example.Node");
    assert_eq!(node["objects"], 4);
    assert!(node["retained_bytes"].is_null());
    let sorted = e.json(&["histogram", d, "--sort", "count"]);
    let counts: Vec<u64> = sorted["classes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["objects"].as_u64().unwrap())
        .collect();
    assert!(counts.is_sorted_by(|a, b| a >= b), "{counts:?}");
    let limited = e.json(&["histogram", d, "--sort", "count", "--limit", "1"]);
    assert_eq!(limited["classes"].as_array().unwrap().len(), 1);
    assert_eq!(limited["classes"][0], sorted["classes"][0]);

    let out = e.run(&["histogram", d, "--sort", "retained", "--format", "json"]);
    assert_eq!(out.status.code(), Some(5), "retained needs the full stage");
    assert!(String::from_utf8_lossy(&out.stderr).contains("verne index --full"));

    e.json(&["index", d, "--full"]);
    let h = e.json(&["histogram", d, "--sort", "retained"]);
    assert_eq!(h["objects_counted"], "reachable");
    let node = class(&h, "com.example.Node");
    assert_eq!(node["objects"], 2);
    let bytes = class(&h, "byte[]");
    let bytes_shallow = bytes["shallow_bytes"].as_u64().unwrap();
    assert_eq!(
        node["retained_bytes"].as_u64().unwrap(),
        node["shallow_bytes"].as_u64().unwrap() + bytes_shallow
    );
    assert_eq!(h["totals"]["unreachable_objects"], 2);

    // The table form labels what is counted.
    let out = e.run(&["histogram", d, "--format", "table"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("com.example.Node"));
    assert!(text.contains("reachable objects only"));
}

#[test]
fn cache_and_config_commands() {
    let e = Env::new();
    let d = e.dump_arg();
    let c = e.json(&["config", "show"]);
    assert_eq!(c["index_dir"], e.root().display().to_string());
    assert_eq!(c["index_dir_from"], "VERNE_INDEX_DIR");
    let p = e.json(&["config", "path"]);
    assert_eq!(p["exists"], false);

    let ls = e.json(&["cache", "ls"]);
    assert_eq!(ls["indexes"], serde_json::json!([]));
    e.json(&["index", d]);
    let ls = e.json(&["cache", "ls"]);
    let list = ls["indexes"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["stage"], "graph");
    let name = list[0]["name"].as_str().unwrap().to_owned();

    let gc = e.json(&["cache", "gc", "--max-size", "1GiB"]);
    assert_eq!(gc["removed"], serde_json::json!([]));
    let gc = e.json(&["cache", "gc", "--max-size", "0"]);
    assert_eq!(gc["removed"].as_array().unwrap().len(), 1);
    e.json(&["index", d]);
    let rm = e.json(&["cache", "rm", &name]);
    assert_eq!(rm["removed"], serde_json::json!([name]));
    assert_eq!(index_folders(&e.root()), 0);

    // --index-dir wins over the environment.
    let other = e.tmp.path().join("other");
    let r = e.json(&["index", d, "--index-dir", other.to_str().unwrap()]);
    assert!(PathBuf::from(r["index_dir"].as_str().unwrap()).starts_with(&other));
}

/// Every file of an index folder but `meta.json` (timings) and `lock` (the writer's process),
/// by name.
fn index_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n != "meta.json" && n != "lock")
        })
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect();
    v.sort();
    v
}

#[test]
fn no_mmap_and_the_config_setting_read_positionally_with_the_same_result() {
    let e = Env::new();
    let d = e.dump_arg();
    let mapped = e.json(&["index", d, "--full"]);
    let a = index_files(Path::new(mapped["index_dir"].as_str().unwrap()));
    let read = e.json(&["index", d, "--full", "--force", "--no-mmap"]);
    assert_eq!(read["built"], serde_json::json!(["graph", "full"]));
    let b = index_files(Path::new(read["index_dir"].as_str().unwrap()));
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|f| f.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b));
    for ((name, x), (_, y)) in a.iter().zip(&b) {
        assert!(
            x == y,
            "{name} differs between a mapped and a positional build"
        );
    }
    for args in [
        &["info", d, "--no-mmap"][..],
        &["histogram", d, "--no-mmap", "--limit", "2"],
        &["report", d, "--no-mmap"],
        &["instances", d, "java.lang.Object", "--no-mmap"],
        &["threads", d, "--no-mmap"],
    ] {
        e.json(args);
    }
    let c = e.json(&["config", "show"]);
    assert_eq!(c["mmap"], true);
    assert_eq!(c["mmap_from"], "default");
    assert_eq!(c["theme"], "system");
    assert_eq!(c["storage"], "auto");
    assert_eq!(c["storage_from"], "default");
    let cfg = e.tmp.path().join("positional.toml");
    // The app's theme key, even one the app does not know, does not stop the CLI.
    std::fs::write(
        &cfg,
        "mmap = false\ntheme = \"no-such-theme\"\nstorage = \"file\"\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_verne"))
        .args(["config", "show", "--format", "json"])
        .env("VERNE_INDEX_DIR", e.root())
        .env("VERNE_CONFIG", &cfg)
        .output()
        .unwrap();
    let c: Json = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(c["mmap"], false);
    assert_eq!(c["mmap_from"], "config file");
    assert_eq!(c["theme"], "no-such-theme");
    assert_eq!(c["theme_from"], "config file");
    assert_eq!(c["storage"], "file");
    assert_eq!(c["storage_from"], "config file");
    let g: Json = serde_json::from_slice(
        &Command::new(env!("CARGO_BIN_EXE_verne"))
            .args(["debug", "graph", d, "--no-mmap"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(g["dump"]["mapped"], false);
}

/// The scratch files left in an index folder.
fn scratch_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "scratch"))
        .collect()
}

#[test]
fn storage_file_builds_the_same_index_and_leaves_no_scratch_file() {
    let e = Env::new();
    let d = e.dump_arg();
    // A small dump is built in memory unless told otherwise.
    let r = e.json(&["index", d]);
    assert_eq!(r["storage"], "memory");
    let memory = e.json(&["index", d, "--full", "--storage", "memory"]);
    assert_eq!(memory["storage"], "memory");
    let other = e.tmp.path().join("other");
    let file = e.json(&[
        "index",
        d,
        "--full",
        "--storage",
        "file",
        "--index-dir",
        other.to_str().unwrap(),
    ]);
    assert_eq!(file["storage"], "file");
    assert_eq!(file["built"], serde_json::json!(["graph", "full"]));
    assert_eq!(file["counts"], memory["counts"]);
    let dir = PathBuf::from(file["index_dir"].as_str().unwrap());
    assert!(dir.starts_with(&other));
    assert_eq!(scratch_files(&dir), [] as [PathBuf; 0]);

    let out = e.run(&["index", d, "--storage", "ram"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn storage_in_the_config_file_is_used_and_the_flag_overrides_it() {
    let e = Env::new();
    let d = e.dump_arg();
    let cfg = e.tmp.path().join("file.toml");
    std::fs::write(&cfg, "storage = \"file\"\n").unwrap();
    let index = |extra: &[&str]| -> Json {
        let out = Command::new(env!("CARGO_BIN_EXE_verne"))
            .args(["index", d, "--format", "json"])
            .args(extra)
            .env("VERNE_INDEX_DIR", e.root())
            .env("VERNE_CONFIG", &cfg)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(index(&[])["storage"], "file");
    assert_eq!(index(&["--storage", "memory"])["storage"], "memory");
}

#[test]
fn failures_have_their_exit_codes() {
    let e = Env::new();
    let missing = e.tmp.path().join("missing.hprof");
    let out = e.run(&["info", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "errors go to stderr");
    assert_ne!(out.stderr, [] as [u8; 0]);

    let not_a_dump = e.tmp.path().join("junk.hprof");
    std::fs::write(&not_a_dump, b"not a heap dump at all, really not").unwrap();
    let out = e.run(&["index", not_a_dump.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(index_folders(&e.root()), 0, "a failed build leaves nothing");

    let out = e.run(&["index"]);
    assert_eq!(out.status.code(), Some(2));
    let out = e.run(&["histogram", e.dump_arg(), "--sort", "nope"]);
    assert_eq!(out.status.code(), Some(2));

    let help = e.run(&["--help"]);
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("Exit codes:"));
    assert!(text.contains("3  the dump changed"));
}

#[test]
fn table_is_the_default_only_on_a_terminal() {
    let e = Env::new();
    // stdout is a pipe here: JSON.
    let out = e.run(&["info", e.dump_arg()]);
    assert!(out.status.success());
    serde_json::from_slice::<Json>(&out.stdout).unwrap();
    let out = e.run(&["info", e.dump_arg(), "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("index"));
    assert!(serde_json::from_str::<Json>(&text).is_err());
}

mod cli_schema;

const C_STRING: u64 = 0x1500;
const C_THREAD: u64 = 0x1600;
const C_WEAK: u64 = 0x1700;
const C_HOLDER: u64 = 0x1800;
const HOLDER: u64 = 0x3_0000;
const NAME: u64 = 0x3_0100;
const NAME_BYTES: u64 = 0x3_0200;
const THREAD: u64 = 0x3_0300;
const WEAK: u64 = 0x3_0400;
const WEAK_ONLY: u64 = 0x3_0500;
const LOCAL: u64 = 0x3_0600;

/// A holder with a string, a thread holding a local in a frame, and a weak reference whose
/// referent nothing else holds.
fn query_dump() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    let names = [
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_LOADER, "java/lang/ClassLoader"),
        (C_BYTES, "[B"),
        (C_STRING, "java/lang/String"),
        (C_THREAD, "java/lang/Thread"),
        (C_WEAK, "java/lang/ref/WeakReference"),
        (C_HOLDER, "com/example/Holder"),
    ];
    for (serial, (c, n)) in (1u32..).zip(names) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    for (id, s) in [
        (0x60, "value"),
        (0x61, "coder"),
        (0x62, "name"),
        (0x63, "referent"),
        (0x64, "label"),
        (0x65, "weak"),
        (0x66, "count"),
        (0x67, "run"),
        (0x68, "Worker.java"),
        (0x69, "INSTANCE"),
    ] {
        b.utf8(id, s);
    }
    b.stack_frame(&verne_hprof::StackFrame {
        frame_id: 0x70,
        method_name_id: 0x67,
        method_signature_id: 0,
        source_file_id: 0x68,
        class_serial: 8,
        line: 42,
    });
    b.stack_trace(1, 1, &[0x70]);
    b.begin_segment();
    for (c, sup) in [
        (C_OBJECT, 0),
        (C_CLASS, C_OBJECT),
        (C_LOADER, C_OBJECT),
        (C_BYTES, C_OBJECT),
    ] {
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            ..ClassDumpSpec::default()
        });
    }
    for (c, fields) in [
        (
            C_STRING,
            &[(0x60, BasicType::Object), (0x61, BasicType::Byte)][..],
        ),
        (C_THREAD, &[(0x62, BasicType::Object)][..]),
        (C_WEAK, &[(0x63, BasicType::Object)][..]),
        (
            C_HOLDER,
            &[
                (0x64, BasicType::Object),
                (0x65, BasicType::Object),
                (0x66, BasicType::Int),
            ][..],
        ),
    ] {
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: C_OBJECT,
            instance_fields: fields,
            static_fields: if c == C_HOLDER {
                &[(0x69, Value::Object(HOLDER))]
            } else {
                &[]
            },
            ..ClassDumpSpec::default()
        });
    }
    b.instance(
        HOLDER,
        0,
        C_HOLDER,
        &[Value::Object(NAME), Value::Object(WEAK), Value::Int(7)],
    );
    b.instance(
        NAME,
        0,
        C_STRING,
        &[Value::Object(NAME_BYTES), Value::Byte(0)],
    );
    b.primitive_array_raw(NAME_BYTES, 0, BasicType::Byte, 6, b"worker");
    b.instance(THREAD, 0, C_THREAD, &[Value::Object(NAME)]);
    b.instance(WEAK, 0, C_WEAK, &[Value::Object(WEAK_ONLY)]);
    b.instance(WEAK_ONLY, 0, C_OBJECT, &[]);
    b.instance(LOCAL, 0, C_OBJECT, &[]);
    b.root(&verne_hprof::GcRoot {
        kind: GcRootKind::ThreadObject,
        object_id: THREAD,
        thread_serial: Some(1),
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: Some(1),
    });
    b.root(&verne_hprof::GcRoot {
        kind: GcRootKind::JavaFrame,
        object_id: LOCAL,
        thread_serial: Some(1),
        frame: Some(0),
        jni_global_ref_id: None,
        stack_trace_serial: None,
    });
    b.simple_root(GcRootKind::StickyClass, C_HOLDER);
    b.end_segment().heap_dump_end();
    b.finish()
}

impl Env {
    fn with(dump: &[u8]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.hprof");
        std::fs::write(&path, dump).unwrap();
        Self { tmp, dump: path }
    }

    /// Runs a command with `--format json`, expecting success; checks its output against the
    /// documents and parses it.
    fn checked(&self, args: &[&str]) -> Json {
        let j = self.json(args);
        cli_schema::validate(&j);
        j
    }

    /// Runs a command with `--format table`, expecting success.
    fn table(&self, args: &[&str]) -> String {
        let mut a = args.to_vec();
        a.extend(["--format", "table"]);
        let out = self.run(&a);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn code(&self, args: &[&str]) -> Option<i32> {
        let mut a = args.to_vec();
        a.extend(["--format", "json"]);
        self.run(&a).status.code()
    }
}

/// The id of the object at `address`, through `inspect`.
fn id_of(e: &Env, address: u64) -> u64 {
    let j = e.json(&["inspect", e.dump_arg(), &format!("0x{address:x}")]);
    j["object"]["id"].as_u64().unwrap()
}

#[test]
fn json_matches_cli_json_md() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    let holder = format!("0x{HOLDER:x}");
    // Graph stage: what works without dominators.
    let mut formats = std::collections::BTreeSet::new();
    for args in [
        &["info", d][..],
        &["index", d],
        &["histogram", d],
        &["inspect", d, &holder],
        &["refs", d, &holder],
        &["instances", d, "com.example.Holder"],
        &["cache", "ls"],
        &["config", "show"],
        &["config", "path"],
    ] {
        formats.insert(cli_schema::validate(&e.json(args)));
    }
    let thread = format!("0x{THREAD:x}");
    let holder_class = format!("0x{C_HOLDER:x}");
    let bytes = format!("0x{NAME_BYTES:x}");
    for args in [
        &["index", d, "--full"][..],
        &["info", d],
        &["histogram", d, "--sort", "retained"],
        &["histogram", d, "--group-by", "superclass"],
        &[
            "histogram",
            d,
            "--group-by",
            "loader",
            "--class",
            "java.lang.Object",
            "--subclasses",
        ],
        &["histogram", d, "--unreachable"],
        &["retained", d, "--class", "com.example.Holder"],
        &["immediate-dominators", d, "--class", "java.lang.String"],
        &["roots", d],
        &["roots", d, "--kind", "java_frame"],
        &["loaders", d],
        &["duplicate-classes", d],
        &["big-drops", d],
        &["top", d, "--threshold", "0"],
        &["inspect", d, &holder],
        &["inspect", d, &holder_class],
        &["inspect", d, &thread],
        &["inspect", d, &bytes],
        &["refs", d, &holder],
        &["refs", d, &holder, "--in"],
        &["path", d, &holder],
        &["path", d, &format!("0x{LOCAL:x}")],
        &["path", d, &format!("0x{NAME:x}"), "--all"],
        &[
            "path",
            d,
            "--class",
            "java.lang.Object",
            "--subclasses",
            "--all",
        ],
        &["dominators", d],
        &["dominators", d, "--group-by", "package", "--depth", "2"],
        &["dominators", d, "--group-by", "loader"],
        &["instances", d, "java.lang.Object", "--subclasses"],
        &["threads", d],
        &["threads", d, "worker"],
        &["report", d],
        &["report", d, "--baseline", d],
        &["diff", d, d, "--all"],
        &["diff", d, d, "--dominators", "--depth", "2"],
        &["diff", d, d, "--threads"],
        &["cache", "gc", "--max-size", "1GiB"],
    ] {
        formats.insert(cli_schema::validate(&e.json(args)));
    }
    let rm = e.json(&["cache", "rm", "00000000000000000000000000000000"]);
    formats.insert(cli_schema::validate(&rm));
    let c = Env::with(&collections_dump());
    let d = c.dump_arg();
    let list = format!("0x{LIST:x}");
    for args in [
        &["collection", d, &list][..],
        &["duplicate-strings", d],
        &["find-strings", d, "i"],
        &["char-array-waste", d],
        &["system-properties", d],
        &["collections-by-size", d],
        &["collection-fill", d],
        &["map-collisions", d],
        &["arrays-by-size", d],
        &["array-fill", d],
        &["constant-arrays", d],
    ] {
        formats.insert(cli_schema::validate(&c.json(args)));
    }
    // Every format of docs/cli-json.md and the report.
    assert_eq!(formats.len(), 40, "{formats:?}");
}

#[test]
fn queries_answer_about_objects() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    let holder = format!("0x{HOLDER:x}");
    let i = e.checked(&["inspect", d, &holder]);
    assert_eq!(i["stage"], "graph");
    assert_eq!(i["object"]["class"], "com.example.Holder");
    assert!(i["object"]["retained_bytes"].is_null());
    let fields = i["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0]["name"], "label");
    assert_eq!(fields[0]["ref"]["string"]["text"], "worker");
    assert_eq!(fields[2]["value"], 7);
    // By id, the same object.
    let id = id_of(&e, HOLDER);
    let by_id = e.json(&["inspect", d, &id.to_string()]);
    assert_eq!(by_id["object"], i["object"]);

    // Outgoing references are named; incoming needs the full stage.
    let r = e.checked(&["refs", d, &holder]);
    let vias: Vec<&str> = r["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            x["via"]["name"]
                .as_str()
                .unwrap_or(x["via"]["kind"].as_str().unwrap())
        })
        .collect();
    assert_eq!(vias, ["class", "label", "weak"]);
    for args in [
        &["refs", d, &holder, "--in"][..],
        &["path", d, &holder],
        &["dominators", d],
        &["threads", d],
    ] {
        assert_eq!(e.code(args), Some(5), "{args:?}");
    }
    let out = e.run(&["path", d, &holder, "--format", "json"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("--full"));
    // --full builds it.
    let p = e.checked(&["path", d, &holder, "--full"]);
    assert_eq!(p["status"], "found");
    assert_eq!(p["root_kinds"][0], "sticky_class");
    assert_eq!(p["steps"][0]["via"]["name"], "INSTANCE");
    let inc = e.checked(&["refs", d, &holder, "--in"]);
    assert_eq!(inc["total"], 1);
    assert_eq!(inc["references"][0]["via"]["kind"], "static");

    // The weak referent has no path unless weak references are followed.
    let weak_only = format!("0x{WEAK_ONLY:x}");
    let p = e.checked(&["path", d, &weak_only]);
    assert_eq!(p["status"], "not_found");
    let p = e.checked(&["path", d, &weak_only, "--include-weak"]);
    assert_eq!(p["status"], "found");
    assert_eq!(p["excludes_weak_references"], false);
    // More excludes: the holder's references, then everything of its class.
    let name = format!("0x{WEAK:x}");
    assert_eq!(e.checked(&["path", d, &name])["status"], "found");
    let p = e.checked(&[
        "path",
        d,
        &name,
        "--exclude",
        "com.example.Holder:label,weak",
    ]);
    assert_eq!(p["status"], "not_found");
    let p = e.checked(&["path", d, &name, "--exclude", r"com\.example\.Holder"]);
    assert_eq!(p["status"], "not_found");
    let p = e.checked(&["path", d, &name, "--exclude", "com.example.Holder:count"]);
    assert_eq!(p["status"], "found");
    assert_eq!(e.code(&["path", d, &name, "--exclude", "(:x"]), Some(2));

    // A frame's local: the thread, its name and frame.
    let p = e.checked(&["path", d, &format!("0x{LOCAL:x}")]);
    let t = &p["thread"];
    assert_eq!(t["name"], "worker");
    assert_eq!(t["root_kind"], "java_frame");
    assert_eq!(t["frame"]["method"], "run");
    assert_eq!(t["frame"]["line"], 42);
    // Paths to a set: the holder (under its class) and the local (under the thread, with the
    // frame), each as long as its own path.
    let local = format!("0x{LOCAL:x}");
    let one = |o: &str| {
        e.checked(&["path", d, o])["steps"]
            .as_array()
            .unwrap()
            .len() as u64
    };
    let s = e.checked(&["path", d, "--object", &holder, "--object", &local, "--all"]);
    assert_eq!(s["format"], "verne-set-paths/1");
    assert_eq!(
        (s["members"].as_u64(), s["reached"].as_u64()),
        (Some(2), Some(2))
    );
    let nodes = s["nodes"].as_array().unwrap();
    let tops: u64 = nodes
        .iter()
        .filter(|n| n["parent"].is_null())
        .map(|n| n["members"].as_u64().unwrap())
        .sum();
    assert_eq!(tops, 2);
    for (o, addr) in [(&holder, HOLDER), (&local, LOCAL)] {
        let n = nodes
            .iter()
            .find(|n| n["object"]["address"] == addr)
            .unwrap();
        assert_eq!(n["member"], true);
        assert_eq!(n["depth"].as_u64().unwrap() + 1, one(o), "{o}");
    }
    let n = nodes
        .iter()
        .find(|n| n["object"]["address"] == LOCAL)
        .unwrap();
    assert_eq!(n["frame"]["method"], "run");
    let top = &nodes[usize::try_from(n["parent"].as_u64().unwrap()).unwrap()];
    assert_eq!(top["thread"]["name"], "worker");
    // A set needs --all and no object argument.
    assert_eq!(e.code(&["path", d, "--object", &holder]), Some(2));
    assert_eq!(
        e.code(&["path", d, &holder, "--object", &local, "--all"]),
        Some(2)
    );
    let th = e.checked(&["threads", d, "worker"]);
    // This thread class declares no fields: the attributes are there, null.
    for f in ["tid", "daemon", "priority", "state", "context_class_loader"] {
        assert!(th["thread"].get(f).is_some_and(Json::is_null), "{f}");
    }
    assert_eq!(
        th["thread"]["frames"][0]["objects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Instances: counts as the histogram.
    let h = e.json(&["histogram", d]);
    let ins = e.checked(&["instances", d, "java.lang.Object"]);
    let objects = class(&h, "java.lang.Object")["objects"].as_u64().unwrap();
    assert_eq!(ins["total"].as_u64().unwrap(), objects);
    assert_eq!(ins["order"], "retained");
    let out = e.run(&["instances", d, "no.such.Class", "--format", "json"]);
    assert_eq!(out.status.code(), Some(1));

    // --filter and --min-retained, as the histogram's: counts are of the rows kept.
    let holders = class(&h, "com.example.Holder")["objects"].as_u64().unwrap();
    let f = e.checked(&[
        "instances",
        d,
        "java.lang.Object",
        "--subclasses",
        "--filter",
        "Holder$",
    ]);
    assert_eq!(f["total"].as_u64().unwrap(), holders);
    assert_eq!(f["filter"], "Holder$");
    for c in f["classes"].as_array().unwrap() {
        assert!(c["class"].as_str().unwrap().ends_with("Holder"));
    }
    let all = e.checked(&[
        "instances",
        d,
        "java.lang.Object",
        "--subclasses",
        "--limit",
        "0",
    ]);
    let min = all["instances"][0]["retained_bytes"].as_u64().unwrap();
    let big = e.checked(&[
        "instances",
        d,
        "java.lang.Object",
        "--subclasses",
        "--min-retained",
        &min.to_string(),
    ]);
    let want = all["instances"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["retained_bytes"].as_u64().unwrap() >= min)
        .count() as u64;
    assert_eq!(big["total"].as_u64().unwrap(), want);
    let top = e.checked(&["dominators", d, "--limit", "0"]);
    let rows = top["rows"].as_array().unwrap();
    let cut = rows[rows.len() / 2]["object"]["retained_bytes"]
        .as_u64()
        .unwrap();
    let kept = e.checked(&[
        "dominators",
        d,
        "--limit",
        "0",
        "--min-retained",
        &cut.to_string(),
    ]);
    let want: Vec<&Json> = rows
        .iter()
        .filter(|r| r["object"]["retained_bytes"].as_u64().unwrap() >= cut)
        .collect();
    assert_eq!(
        kept["rows"].as_array().unwrap().iter().collect::<Vec<_>>(),
        want
    );
    assert_eq!(kept["children"].as_u64().unwrap(), want.len() as u64);
    let by_name = e.checked(&["dominators", d, "--limit", "0", "--filter", "String"]);
    let n = by_name["rows"].as_array().unwrap();
    assert_ne!(n.len(), 0);
    assert!(
        n.iter()
            .all(|r| r["object"]["class"].as_str().unwrap().contains("String"))
    );
    assert_eq!(by_name["children"].as_u64().unwrap(), n.len() as u64);
    let g = e.checked(&["dominators", d, "--group-by", "class", "--filter", "String"]);
    for x in g["groups"].as_array().unwrap() {
        assert!(x["label"].as_str().unwrap().contains("String"));
    }
    assert_eq!(e.code(&["dominators", d, "--filter", "("]), Some(2));

    // Bad objects.
    assert_eq!(e.code(&["inspect", d, "0x1"]), Some(1));
    assert_eq!(e.code(&["inspect", d, "12345678"]), Some(1));
    assert_eq!(e.code(&["inspect", d, "nope"]), Some(1));

    // Tables.
    for args in [
        &["inspect", d, &holder][..],
        &["refs", d, &holder, "--in"],
        &["path", d, &format!("0x{LOCAL:x}"), "--all"],
        &[
            "path",
            d,
            "--class",
            "java.lang.Object",
            "--subclasses",
            "--all",
        ],
        &["dominators", d, "--group-by", "class"],
        &["instances", d, "com.example.Holder"],
        &["threads", d, "worker"],
        &["report", d],
    ] {
        let mut a = args.to_vec();
        a.extend(["--format", "table"]);
        let out = e.run(&a);
        assert!(out.status.success(), "{args:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(serde_json::from_str::<Json>(&text).is_err(), "{args:?}");
        assert!(text.lines().count() > 1, "{args:?}");
    }
}

#[test]
fn report_builds_the_full_stage() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    let r = e.checked(&["report", d, "--detailed-threads", "0"]);
    assert_eq!(r["format"], "verne-report/1");
    let info = e.json(&["info", d]);
    assert_eq!(info["index"]["state"], "full");
    assert_eq!(info["header"]["written"], "1970-01-01T00:00:00.000Z");
}

#[test]
fn histogram_of_sets_groupings_and_filters() {
    let e = Env::new();
    let d = e.dump_arg();
    e.json(&["index", d, "--full"]);
    let a = format!("0x{:x}", 0x2_0000);
    let c = format!("0x{:x}", 0x2_0300);
    // Graph-stage objects counted by set: an unreachable member counts too.
    let h = e.checked(&["histogram", d, "--object", &a, "--object", &c]);
    assert_eq!(h["objects_counted"], "set");
    assert_eq!(h["set"]["objects"], 2);
    assert_eq!(h["set"]["reachable_objects"], 1);
    let node = class(&h, "com.example.Node");
    assert_eq!(node["objects"], 2);
    // Only the reachable member retains: itself, b and the bytes.
    let whole = e.json(&["histogram", d]);
    assert_eq!(
        node["retained_bytes"],
        class(&whole, "com.example.Node")["retained_bytes"]
    );

    // The same set from a file and from stdin.
    let ids = e.tmp.path().join("ids.txt");
    std::fs::write(&ids, format!("# two objects\n{a}\n\n{c}\n")).unwrap();
    let f = e.json(&["histogram", d, "--ids-from", ids.to_str().unwrap()]);
    assert_eq!(f["classes"], h["classes"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_verne"))
        .args(["histogram", d, "--ids-from", "-", "--format", "json"])
        .env("VERNE_INDEX_DIR", e.root())
        .env("VERNE_CONFIG", e.tmp.path().join("none.toml"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{a}\n{c}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let piped: Json = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(piped["classes"], h["classes"]);

    // Groupings add up to the whole.
    let total = whole["totals"]["objects"].as_u64().unwrap();
    for g in ["class", "loader", "package"] {
        let h = e.checked(&["histogram", d, "--group-by", g]);
        let sum: u64 = h["classes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["objects"].as_u64().unwrap())
            .sum();
        assert_eq!(sum, total, "{g}");
    }
    let sup = e.checked(&["histogram", d, "--group-by", "superclass"]);
    assert_eq!(
        class(&sup, "java.lang.Object")["objects"].as_u64(),
        Some(total)
    );
    assert!(class(&sup, "java.lang.Object")["retained_bytes"].is_null());

    // Filters.
    let f = e.checked(&["histogram", d, "--filter", "^com\\.", "--min-objects", "2"]);
    assert_eq!(f["matching_groups"], 1);
    assert_eq!(f["classes"][0]["class"], "com.example.Node");
    let un = e.checked(&["histogram", d, "--unreachable"]);
    assert_eq!(un["totals"]["objects"], 2);

    // Usage errors, unknown classes and objects.
    assert_eq!(e.code(&["histogram", d, "--filter", "("]), Some(2));
    assert_eq!(
        e.code(&[
            "histogram",
            d,
            "--group-by",
            "superclass",
            "--sort",
            "retained"
        ]),
        Some(2)
    );
    assert_eq!(
        e.code(&["histogram", d, "--class", "no.such.Class"]),
        Some(1)
    );
    assert_eq!(e.code(&["histogram", d, "--object", "0x1"]), Some(1));
    assert_eq!(
        e.code(&["histogram", d, "--ids-from", "/no/such/file"]),
        Some(1)
    );

    // Tables.
    let out = e.run(&[
        "histogram",
        d,
        "--class",
        "com.example.Node",
        "--format",
        "table",
    ]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("set: 2 objects"), "{text}");
    assert!(text.contains("lower bound"), "{text}");
}

#[test]
fn histogram_needs_the_full_stage_for_unreachable_objects() {
    let e = Env::new();
    let d = e.dump_arg();
    assert_eq!(e.code(&["histogram", d, "--unreachable"]), Some(5));
    let h = e.checked(&["histogram", d, "--unreachable", "--full"]);
    assert_eq!(h["stage"], "full");
}

#[test]
fn retained_sets_of_sets() {
    let e = Env::new();
    let d = e.dump_arg();
    let a = format!("0x{:x}", 0x2_0000);
    assert_eq!(e.code(&["retained", d, "--object", &a]), Some(5));
    let r = e.checked(&["retained", d, "--object", &a, "--full"]);
    let one = e.json(&["inspect", d, &a]);
    assert_eq!(r["retained_bytes"], one["object"]["retained_bytes"]);
    assert_eq!(r["lower_bound_bytes"], r["retained_bytes"]);
    let all = e.checked(&["retained", d, "--class", "com.example.Node"]);
    assert!(all["retained_bytes"].as_u64() >= all["lower_bound_bytes"].as_u64());
    assert_eq!(e.code(&["retained", d]), Some(2));
    assert_eq!(e.code(&["retained", d, "--class", "no.Such"]), Some(1));
    let out = e.run(&["retained", d, "--object", &a, "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("retains: "), "{text}");
}

#[test]
fn immediate_dominators_of_sets() {
    let e = Env::new();
    let d = e.dump_arg();
    e.json(&["index", d, "--full"]);
    let r = e.checked(&["immediate-dominators", d, "--class", "com.example.Node"]);
    let dominated: u64 = r["classes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["dominated"].as_u64().unwrap())
        .sum();
    let reachable = r["set"]["reachable_objects"].as_u64().unwrap();
    assert_eq!(dominated, reachable);
    assert_eq!(
        r["unreachable_members"].as_u64().unwrap() + reachable,
        r["set"]["objects"].as_u64().unwrap()
    );
    let n = e.checked(&[
        "immediate-dominators",
        d,
        "--class",
        "com.example.Node",
        "--no-skip",
    ]);
    assert!(n["skip"].is_null());
    assert_eq!(
        e.code(&["immediate-dominators", d, "--class", "x", "--skip", "("]),
        Some(2)
    );
    assert_eq!(e.code(&["immediate-dominators", d]), Some(2));
    let out = e.run(&[
        "immediate-dominators",
        d,
        "--class",
        "com.example.Node",
        "--format",
        "table",
    ]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("dominator class"), "{text}");
}

#[test]
fn roots_by_kind_and_of_one_kind() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    let r = e.checked(&["roots", d]);
    assert_eq!(r["stage"], "graph");
    let kinds = r["kinds"].as_array().unwrap();
    let records: u64 = kinds.iter().map(|k| k["records"].as_u64().unwrap()).sum();
    assert_eq!(records, r["records"].as_u64().unwrap());
    let frame = kinds.iter().find(|k| k["kind"] == "java_frame").unwrap();
    let objs = e.checked(&["roots", d, "--kind", "java_frame"]);
    assert_eq!(objs["total"], frame["objects"]);
    assert_eq!(objs["objects"][0]["address"], LOCAL);
    // The local's thread and frame.
    assert_eq!(frame["thread_scoped"], true);
    assert_eq!(objs["thread_scoped"], true);
    let held = &objs["thread_roots"][0];
    assert_eq!(held["object"], objs["objects"][0]["id"]);
    assert_eq!(held["thread_name"], "worker");
    assert_eq!(held["frame_depth"], 0);
    assert_eq!(held["frame"]["method"], "run");
    let threads = e.checked(&["roots", d, "--kind", "thread_object"]);
    assert_eq!(
        threads["thread_roots"][0]["thread"],
        threads["objects"][0]["id"]
    );
    let sticky = e.checked(&["roots", d, "--kind", "sticky_class"]);
    assert_eq!(sticky["thread_scoped"], false);
    assert_eq!(sticky["thread_roots"], serde_json::json!([]));
    assert!(
        kinds
            .iter()
            .any(|k| k["kind"] == "sticky_class" && k["thread_scoped"] == false)
    );
    assert_eq!(e.code(&["roots", d, "--kind", "nope"]), Some(2));
    for cmd in ["roots", "loaders", "duplicate-classes"] {
        assert_eq!(e.code(&[cmd, d, "--no-mmap"]), Some(0), "{cmd}");
    }
    let out = e.run(&["roots", d, "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("java_frame"), "{text}");
}

#[test]
fn loaders_list_what_they_defined() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    let l = e.checked(&["loaders", d]);
    let loaders = l["loaders"].as_array().unwrap();
    assert_eq!(l["total"].as_u64(), Some(loaders.len() as u64));
    let classes: u64 = loaders.iter().map(|x| x["classes"].as_u64().unwrap()).sum();
    let info = e.json(&["info", d]);
    assert_eq!(Some(classes), info["counts"]["classes"].as_u64());
    let out = e.run(&["loaders", d, "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("class loaders shown"), "{text}");
    let dup = e.checked(&["duplicate-classes", d]);
    assert_eq!(dup["total"], 0);
    let out = e.run(&["duplicate-classes", d, "--format", "table"]);
    assert!(out.status.success());
}

#[test]
fn big_drops_need_the_full_stage() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    assert_eq!(e.code(&["big-drops", d]), Some(5));
    let b = e.checked(&["big-drops", d, "--full", "--threshold", "5"]);
    assert_eq!(b["threshold_percent"], 5);
    for x in b["drops"].as_array().unwrap() {
        assert!(x["object"]["retained_bytes"].as_u64() > b["threshold_bytes"].as_u64());
    }
    assert_eq!(e.code(&["big-drops", d, "--threshold", "101"]), Some(2));
    let out = e.run(&["big-drops", d, "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("accumulation points"), "{text}");
}

#[test]
fn top_consumers_of_the_heap_and_a_set() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    assert_eq!(e.code(&["top", d]), Some(5));
    let t = e.checked(&["top", d, "--full", "--threshold", "0"]);
    let total = t["total_retained_bytes"].as_u64().unwrap();
    let classes: u64 = t["classes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["retained_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(classes, total);
    let holder = format!("0x{HOLDER:x}");
    let s = e.checked(&["top", d, "--object", &holder, "--threshold", "0"]);
    assert_eq!(s["objects"], 1);
    assert_eq!(s["biggest_objects"][0]["address"], HOLDER);
    let out = e.run(&["top", d, "--format", "table"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("biggest objects"), "{text}");
}

fn row<'a>(j: &'a Json, key: &str, label: &str) -> &'a Json {
    j[key]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["label"] == label)
        .unwrap_or_else(|| panic!("no {label} in {j}"))
}

#[test]
fn diff_compares_two_dumps() {
    let e = Env::new();
    let base = e.dump_arg();
    let newer = e.tmp.path().join("newer.hprof");
    std::fs::write(&newer, small_dump_with(3)).unwrap();
    let cur = newer.to_str().unwrap();

    // Graph stage: every object, no retained sizes; builds both indexes.
    let j = e.checked(&["diff", base, cur]);
    assert_eq!(
        (j["baseline_stage"].as_str(), j["stage"].as_str()),
        (Some("graph"), Some("graph"))
    );
    assert_eq!(j["objects_counted"], "all");
    assert_eq!(j["retained"], false);
    let node = row(&j, "rows", "com.example.Node");
    assert_eq!(node["objects_delta"], 3);
    assert_eq!(node["baseline"]["objects"], 4);
    assert!(node["retained_delta"].is_null());
    assert_eq!(index_folders(&e.root()), 2);
    // Unchanged classes are left out unless --all.
    assert!(
        j["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["objects_delta"] != 0 || r["shallow_delta"] != 0)
    );
    let all = e.checked(&["diff", base, cur, "--all"]);
    assert!(all["matching_groups"].as_u64() > j["matching_groups"].as_u64());
    let lim = e.checked(&["diff", base, cur, "--all", "--limit", "1"]);
    assert_eq!(lim["rows"].as_array().unwrap().len(), 1);
    let f = e.checked(&["diff", base, cur, "--all", "--filter", "^byte"]);
    assert!(
        f["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["label"].as_str().unwrap().starts_with("byte"))
    );
    let m = e.checked(&["diff", base, cur, "--min-objects", "1", "--sort", "objects"]);
    assert_eq!(m["rows"].as_array().unwrap().len(), 1);
    let neg = e.checked(&[
        "diff",
        cur,
        base,
        "--min-objects",
        "-10",
        "--min-shallow",
        "-1000",
    ]);
    assert_eq!(row(&neg, "rows", "com.example.Node")["objects_delta"], -3);
    for g in ["package", "loader", "superclass"] {
        let x = e.checked(&[
            "diff",
            base,
            cur,
            "--group-by",
            g,
            "--all",
            "--sort",
            "percent",
        ]);
        assert_eq!(
            x["grouping"],
            if g == "loader" { "class_loader" } else { g }
        );
    }

    // Retained sizes, the dominator tree and threads need the full stage of both.
    for args in [
        &["diff", base, cur, "--sort", "retained"][..],
        &["diff", base, cur, "--min-retained", "1"],
        &["diff", base, cur, "--dominators"],
        &["diff", base, cur, "--threads"],
    ] {
        assert_eq!(e.code(args), Some(5), "{args:?}");
    }
    let r = e.checked(&["diff", base, cur, "--full", "--sort", "retained"]);
    assert_eq!(
        (r["baseline_stage"].as_str(), r["stage"].as_str()),
        (Some("full"), Some("full"))
    );
    assert_eq!(r["objects_counted"], "reachable");
    let node = row(&r, "rows", "com.example.Node");
    assert_eq!(node["objects_delta"], 3);
    assert!(node["retained_delta"].as_i64().unwrap() > 0);
    let t = e.checked(&["diff", base, cur, "--dominators", "--depth", "2"]);
    let top = row(&t, "nodes", "com.example.Node");
    assert_eq!(top["objects_delta"], 3);
    e.checked(&["diff", base, cur, "--threads"]);
    let rep = e.checked(&["report", cur, "--baseline", base, "--threshold", "1"]);
    assert_eq!(rep["format"], "verne-report/1");
    assert_eq!(rep["comparison"]["baseline"], base);
    assert_ne!(rep["comparison"]["dominators"].as_array().unwrap().len(), 0);
    let plain = e.checked(&["report", cur]);
    assert!(
        plain.get("comparison").is_none(),
        "no baseline, no comparison"
    );

    // Tables.
    let out = e.run(&["diff", base, cur, "--format", "table"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("com.example.Node") && text.contains("+3"),
        "{text}"
    );
    let table = |args: &[&str]| {
        let out = e.run(args);
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        table(&["diff", base, cur, "--dominators", "--format", "table"])
            .contains("com.example.Node")
    );
    assert!(table(&["diff", base, cur, "--threads", "--format", "table"]).contains("threads"));
    assert!(
        table(&["report", cur, "--baseline", base, "--format", "table"])
            .contains("GROWTH SINCE THE BASELINE")
    );
    // Failures.
    let missing = e.tmp.path().join("missing.hprof");
    let missing = missing.to_str().unwrap();
    assert_eq!(e.code(&["diff", missing, cur]), Some(1));
    assert_eq!(e.code(&["diff", base, missing]), Some(1));
    assert_eq!(e.code(&["report", cur, "--baseline", missing]), Some(1));
    assert_eq!(e.code(&["diff", base]), Some(2));
    assert_eq!(
        e.code(&["diff", base, cur, "--no-retained", "--sort", "retained"]),
        Some(2)
    );
    assert_eq!(
        e.code(&[
            "diff",
            base,
            cur,
            "--group-by",
            "superclass",
            "--min-retained",
            "0"
        ]),
        Some(2)
    );
    assert_eq!(
        e.code(&["diff", base, cur, "--dominators", "--threads"]),
        Some(2)
    );
}

const C_OBJECTS: u64 = 0x1900;
const C_ABSTRACT_LIST: u64 = 0x1a00;
const C_ARRAY_LIST: u64 = 0x1b00;
const C_HASH_MAP: u64 = 0x1c00;
const C_NODE_HM: u64 = 0x1d00;
const C_NODES: u64 = 0x1e00;
const C_MY_LIST: u64 = 0x1f00;
const LIST: u64 = 0x4_0000;
const EMPTY_LIST: u64 = 0x4_0100;
const MAP: u64 = 0x4_0200;
const MY_LIST: u64 = 0x4_0300;
const ELEMENTS: u64 = 0x4_1000;
const NO_ELEMENTS: u64 = 0x4_1100;
const TABLE: u64 = 0x4_1200;
const NODE_1: u64 = 0x4_2000;
const NODE_2: u64 = 0x4_2100;
const ITEM_A: u64 = 0x4_3000;
const ITEM_B: u64 = 0x4_3100;
const C_STR: u64 = 0x2000;
const C_SYSTEM: u64 = 0x2100;
const STR_1: u64 = 0x4_5000;
const STR_2: u64 = 0x4_5100;
const STR_3: u64 = 0x4_5200;
const SEVENS: u64 = 0x4_4000;
const MIXED: u64 = 0x4_4100;

/// JDK collections: an `ArrayList` of 2 in 5 slots, an empty one, a `HashMap` of 2 entries
/// chained in one slot of 4, and a list subclass MAT has no layout for; an `int[3]` of 7s and
/// an `int[2]` of two values.
fn collections_dump() -> Vec<u8> {
    let mut b = HprofBuilder::new(IdSize::U8);
    let names = [
        (C_OBJECT, "java/lang/Object"),
        (C_CLASS, "java/lang/Class"),
        (C_OBJECTS, "[Ljava/lang/Object;"),
        (C_ABSTRACT_LIST, "java/util/AbstractList"),
        (C_ARRAY_LIST, "java/util/ArrayList"),
        (C_HASH_MAP, "java/util/HashMap"),
        (C_NODE_HM, "java/util/HashMap$Node"),
        (C_NODES, "[Ljava/util/HashMap$Node;"),
        (C_MY_LIST, "com/example/MyList"),
        (C_STR, "java/lang/String"),
        (C_SYSTEM, "java/lang/System"),
    ];
    for (serial, (c, n)) in (1u32..).zip(names) {
        b.utf8(u64::from(serial), n);
        b.load_class(&LoadClass {
            class_serial: serial,
            class_id: c,
            stack_trace_serial: 0,
            name_id: u64::from(serial),
        });
    }
    for (id, s) in [
        (0x60, "size"),
        (0x61, "elementData"),
        (0x62, "table"),
        (0x63, "hash"),
        (0x64, "key"),
        (0x65, "value"),
        (0x66, "next"),
        (0x67, "value"),
        (0x68, "coder"),
        (0x69, "props"),
    ] {
        b.utf8(id, s);
    }
    b.begin_segment();
    // System.props: the map below (its keys are no strings).
    b.class_dump(&ClassDumpSpec {
        class_id: C_SYSTEM,
        super_class_id: C_OBJECT,
        static_fields: &[(0x69, Value::Object(MAP))],
        ..ClassDumpSpec::default()
    });
    for (c, sup, fields) in [
        (
            C_STR,
            C_OBJECT,
            &[(0x67, BasicType::Object), (0x68, BasicType::Byte)][..],
        ),
        (C_OBJECT, 0, &[][..]),
        (C_CLASS, C_OBJECT, &[][..]),
        (C_OBJECTS, C_OBJECT, &[][..]),
        (C_NODES, C_OBJECT, &[][..]),
        (C_ABSTRACT_LIST, C_OBJECT, &[][..]),
        (
            C_ARRAY_LIST,
            C_ABSTRACT_LIST,
            &[(0x60, BasicType::Int), (0x61, BasicType::Object)][..],
        ),
        (
            C_HASH_MAP,
            C_OBJECT,
            &[(0x62, BasicType::Object), (0x60, BasicType::Int)][..],
        ),
        (
            C_NODE_HM,
            C_OBJECT,
            &[
                (0x63, BasicType::Int),
                (0x64, BasicType::Object),
                (0x65, BasicType::Object),
                (0x66, BasicType::Object),
            ][..],
        ),
        (C_MY_LIST, C_ABSTRACT_LIST, &[][..]),
    ] {
        b.class_dump(&ClassDumpSpec {
            class_id: c,
            super_class_id: sup,
            instance_fields: fields,
            ..ClassDumpSpec::default()
        });
    }
    b.instance(
        LIST,
        0,
        C_ARRAY_LIST,
        &[Value::Int(2), Value::Object(ELEMENTS)],
    );
    b.object_array(ELEMENTS, 0, C_OBJECTS, &[ITEM_A, ITEM_B, 0, 0, 0]);
    b.instance(
        EMPTY_LIST,
        0,
        C_ARRAY_LIST,
        &[Value::Int(0), Value::Object(NO_ELEMENTS)],
    );
    b.object_array(NO_ELEMENTS, 0, C_OBJECTS, &[]);
    b.instance(MAP, 0, C_HASH_MAP, &[Value::Object(TABLE), Value::Int(2)]);
    b.object_array(TABLE, 0, C_NODES, &[NODE_1, 0, 0, 0]);
    for (node, key, value, next) in [
        (NODE_1, ITEM_A, ITEM_B, NODE_2),
        (NODE_2, ITEM_B, ITEM_A, 0),
    ] {
        b.instance(
            node,
            0,
            C_NODE_HM,
            &[
                Value::Int(0),
                Value::Object(key),
                Value::Object(value),
                Value::Object(next),
            ],
        );
    }
    b.instance(MY_LIST, 0, C_MY_LIST, &[]);
    b.primitive_array(SEVENS, 0, BasicType::Int, &[Value::Int(7); 3]);
    // Two strings "twice" with their own arrays, one "once".
    for (i, (s, text)) in (0u32..).zip([(STR_1, "twice"), (STR_2, "twice"), (STR_3, "once")]) {
        let array = 0x4_6000 + 0x100 * u64::from(i);
        let len = u32::try_from(text.len()).unwrap();
        b.primitive_array_raw(array, 0, BasicType::Byte, len, text.as_bytes());
        b.instance(s, 0, C_STR, &[Value::Object(array), Value::Byte(0)]);
    }
    b.primitive_array(MIXED, 0, BasicType::Int, &[Value::Int(1), Value::Int(2)]);
    b.instance(ITEM_A, 0, C_OBJECT, &[]);
    b.instance(ITEM_B, 0, C_OBJECT, &[]);
    for r in [LIST, EMPTY_LIST, MAP, MY_LIST] {
        b.simple_root(GcRootKind::Unknown, r);
    }
    b.end_segment().heap_dump_end();
    b.finish()
}

/// `(bucket or size, objects)` of a collection command's rows.
fn rows(j: &Json, key: &str) -> Vec<(f64, u64)> {
    j["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r[key].as_f64().unwrap(), r["objects"].as_u64().unwrap()))
        .collect()
}

#[test]
fn collection_commands_read_the_jdk_layouts() {
    let e = Env::with(&collections_dump());
    let d = e.dump_arg();
    // Two lists, a map, and the three object arrays; the list subclass has nothing to read.
    let s = e.checked(&["collections-by-size", d]);
    assert_eq!(s["stage"], "graph");
    assert_eq!(s["reachable_only"], false);
    assert_eq!(s["collections"], 6);
    assert_eq!(s["skipped"], 1);
    assert_eq!(s["unknown_layout"], 0);
    assert_eq!(s["empty_objects"], 2);
    let mut sizes = rows(&s, "size");
    sizes.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(sizes, [(0.0, 2), (1.0, 1), (2.0, 3)]);

    // 2 of 5 and 2 of 4 land in MAT's bucket below 0.6, 1 of 4 below 0.4, the empty ones
    // count as full.
    let f = e.checked(&["collection-fill", d]);
    assert_eq!(f["bucketed"], 6);
    assert_eq!(
        rows(&f, "upper"),
        [
            (0.399_999_999_999_999_47, 1),
            (0.599_999_999_999_999_6, 3),
            (1.0, 2)
        ]
    );
    let wasted: Vec<u64> = f["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["wasted_bytes"].as_u64().unwrap())
        .collect();
    // 3 of 4 slots of the table, 3 + 2 + 3 of the others, 8-byte references.
    assert_eq!(wasted, [24, 64, 0]);

    // One map, its 2 entries in one slot.
    let c = e.checked(&["map-collisions", d]);
    assert_eq!(c["bucketed"], 1);
    assert_eq!(rows(&c, "upper"), [(0.6, 1)]);
    assert!(c["rows"][0]["wasted_bytes"].is_null());

    // Over a set: the map alone; with the full stage, only what is reachable.
    let m = e.checked(&["map-collisions", d, "--class", "java.util.HashMap"]);
    assert_eq!(m["collections"], 1);
    assert_eq!(m["set"]["objects"], 1);
    // Arrays: three object arrays (lengths 5, 0 and 4), two int arrays, the strings' three
    // byte arrays (two of length 5). Addresses 0x100 apart make every object 256 bytes, so
    // arrays group by length alone here.
    let a = e.checked(&["arrays-by-size", d]);
    assert_eq!(a["arrays"], 8);
    assert_eq!(a["rows"].as_array().unwrap().len(), 5, "{a}");
    assert_eq!(a["rows"][0]["length"], 5);
    assert_eq!(a["rows"][0]["objects"], 3);
    let f = e.checked(&["array-fill", d]);
    assert_eq!(f["collections"], 3);
    assert_eq!(
        rows(&f, "upper"),
        [(0.399_999_999_999_999_9, 1), (0.6, 1), (1.0, 1)]
    );
    let k = e.checked(&["constant-arrays", d]);
    assert_eq!(k["candidates"], 5);
    assert_eq!(k["rows"].as_array().unwrap().len(), 1);
    assert_eq!(k["rows"][0]["element"], "int");
    assert_eq!(k["rows"][0]["value"], 7);
    assert_eq!(k["rows"][0]["length"], 3);
    let t = e.table(&["constant-arrays", d]);
    assert!(t.contains("int"), "{t}");

    // Strings: one text twice.
    let dup = e.checked(&["duplicate-strings", d]);
    assert_eq!(
        (dup["strings"].as_u64(), dup["groups"].as_u64()),
        (Some(3), Some(1))
    );
    assert_eq!(dup["rows"][0]["text"], "twice");
    assert_eq!(dup["rows"][0]["strings"], 2);
    assert_eq!(dup["rows"][0]["value_arrays"], 2);
    assert_eq!(dup["min_count"], 2);
    let t = e.table(&["duplicate-strings", d]);
    assert!(t.contains("\"twice\""), "{t}");
    let f = e.checked(&["find-strings", d, "ic"]);
    assert_eq!(f["matches"], 2);
    assert_eq!(f["page"][0]["string"]["text"], "twice");
    let f = e.checked(&["find-strings", d, "o.c", "--whole"]);
    assert_eq!(f["matches"], 0);
    let f = e.checked(&["find-strings", d, "o.ce", "--whole", "--limit", "1"]);
    assert_eq!(f["matches"], 1);
    assert_eq!(e.code(&["find-strings", d, "("]), Some(2));
    let t = e.table(&["find-strings", d, "e"]);
    assert!(t.contains("3 of 3 strings match"), "{t}");

    // The test dump's strings are compact: no char[] waste.
    let w = e.checked(&["char-array-waste", d]);
    assert_eq!(
        (w["applies"].as_bool(), w["arrays"].as_u64()),
        (Some(false), Some(0))
    );
    assert_eq!(w["layout"], "compact");
    let t = e.table(&["char-array-waste", d]);
    assert!(t.contains("none can be partly unused"), "{t}");

    // System properties: the map's two entries.
    let p = e.checked(&["system-properties", d]);
    assert_eq!(
        (p["field"].as_str(), p["size"].as_i64()),
        (Some("props"), Some(2))
    );
    assert_eq!(p["entries"].as_array().unwrap().len(), 2);
    assert_eq!(p["entries"][0]["key"], Json::Null);
    let t = e.table(&["system-properties", d]);
    assert!(t.contains("2 properties in java.util.HashMap"), "{t}");
    let info = e.checked(&["info", d]);
    assert_eq!(info["jvm"]["java_version"], Json::Null);
    assert_eq!(info["jvm"]["arguments"], Json::Null);

    // One collection, a page at a time.
    let list = format!("0x{LIST:x}");
    let p = e.checked(&["collection", d, &list, "--limit", "1"]);
    assert_eq!(p["layout"], "java.util.ArrayList");
    assert_eq!(p["kind"], "list");
    assert_eq!(
        (p["size"].as_u64(), p["capacity"].as_u64()),
        (Some(2), Some(5))
    );
    assert_eq!(p["members"][0]["value"]["address"], ITEM_A);
    assert!(p["members"][0]["value"]["label"].is_null());
    assert!(p["members"][0]["key"].is_null());
    assert_eq!(p["more"], true);
    let p = e.checked(&["collection", d, &list, "--offset", "1"]);
    assert_eq!(p["members"][0]["value"]["object"]["address"], ITEM_B);
    assert_eq!(p["more"], false);
    let m = e.checked(&["collection", d, &format!("0x{MAP:x}")]);
    assert_eq!(m["kind"], "map");
    assert_eq!(m["collision_ratio"], 0.5);
    let keys: Vec<u64> = m["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["key"]["address"].as_u64().unwrap())
        .collect();
    assert_eq!(keys, [ITEM_A, ITEM_B]);
    let t = e.table(&["collection", d, &format!("0x{MAP:x}")]);
    assert!(
        t.contains("Key") && t.contains("collision ratio 0.500"),
        "{t}"
    );
    assert_eq!(
        e.code(&["collection", d, &format!("0x{ITEM_A:x}")]),
        Some(1)
    );
    assert_eq!(
        e.code(&["collection", d, &format!("0x{MY_LIST:x}")]),
        Some(1)
    );

    let t = e.table(&["collection-fill", d]);
    assert!(t.contains("Fill ratio"), "{t}");
    assert!(t.contains("0.6"), "{t}");
    assert!(t.contains("unreachable ones included"), "{t}");
    let t = e.table(&["collections-by-size", d, "--limit", "1"]);
    assert!(t.contains("2 empty collections"), "{t}");
    assert!(t.contains("(2 more sizes)"), "{t}");
    let full = e.checked(&["collections-by-size", d, "--full"]);
    assert_eq!(full["reachable_only"], true);
    assert_eq!(full["collections"], 6);

    assert_eq!(e.code(&["map-collisions", d, "--segments", "0"]), Some(2));
}

impl Env {
    /// Runs a command with `--format <format>`, expecting success; stdout.
    fn out(&self, args: &[&str], format: &str) -> String {
        let mut a = args.to_vec();
        a.extend(["--format", format]);
        let out = self.run(&a);
        assert!(
            out.status.success(),
            "{args:?} {format}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

/// The array at `path` in `j`.
fn at<'a>(j: &'a Json, path: &[&str]) -> &'a Vec<Json> {
    path.iter()
        .fold(j, |v, k| &v[*k])
        .as_array()
        .unwrap_or_else(|| panic!("no rows at {path:?} in {j}"))
}

/// One list command: its arguments (with `--limit` if it takes one), where its rows are, and
/// the field counting all of them (if it has one).
struct ListCase<'a> {
    args: Vec<&'a str>,
    rows: &'a [&'a str],
    total: Option<&'a str>,
    limit: bool,
}

/// The rule of `docs/cli-json.md` ("Rows, limits and formats"), for every command that lists
/// rows: `--limit 0` shows them all, `ndjson` prints the JSON's rows one per line, `csv` a
/// header and a line per row; a cut list says there are more. Commands that print one
/// document reject `ndjson` and `csv`.
#[test]
fn every_list_follows_the_rule_for_rows_limits_and_formats() {
    let e = Env::with(&query_dump());
    let d = e.dump_arg();
    e.json(&["index", d, "--full"]);
    let holder = format!("0x{HOLDER:x}");
    let c = Env::with(&collections_dump());
    let cd = c.dump_arg();
    c.json(&["index", cd, "--full"]);
    let list = format!("0x{LIST:x}");
    let case = |args: &[&'static str], rows, total, limit| ListCase {
        args: args.to_vec(),
        rows,
        total,
        limit,
    };
    let mut cases: Vec<(&Env, ListCase<'_>)> = vec![
        (
            &e,
            case(&["histogram"], &["classes"], Some("matching_groups"), true),
        ),
        (
            &e,
            case(
                &["histogram", "--group-by", "package"],
                &["classes"],
                Some("matching_groups"),
                true,
            ),
        ),
        (
            &e,
            case(
                &["retained", "--class", "java.lang.Object", "--subclasses"],
                &["classes"],
                Some("matching_groups"),
                true,
            ),
        ),
        (&e, case(&["dominators"], &["rows"], Some("children"), true)),
        (
            &e,
            case(
                &["dominators", "--group-by", "class"],
                &["groups"],
                None,
                true,
            ),
        ),
        (
            &e,
            case(
                &["instances", "java.lang.Object", "--subclasses"],
                &["instances"],
                Some("total"),
                true,
            ),
        ),
        (&e, case(&["threads"], &["threads"], None, false)),
        (
            &e,
            case(&["threads", "worker"], &["thread", "frames"], None, false),
        ),
        (
            &e,
            case(
                &[
                    "immediate-dominators",
                    "--class",
                    "java.lang.Object",
                    "--subclasses",
                    "--no-skip",
                ],
                &["classes"],
                Some("matching_classes"),
                true,
            ),
        ),
        (&e, case(&["roots"], &["kinds"], None, true)),
        (
            &e,
            case(
                &["roots", "--kind", "sticky_class"],
                &["objects"],
                Some("total"),
                true,
            ),
        ),
        (&e, case(&["loaders"], &["loaders"], Some("total"), true)),
        (
            &e,
            case(&["duplicate-classes"], &["classes"], Some("total"), true),
        ),
        (
            &e,
            case(&["big-drops", "--threshold", "0"], &["drops"], None, false),
        ),
        (&e, case(&["cache", "ls"], &["indexes"], None, false)),
        (
            &c,
            case(&["duplicate-strings"], &["rows"], Some("groups"), true),
        ),
        (
            &c,
            case(&["find-strings", "."], &["page"], Some("matches"), true),
        ),
        (
            &c,
            case(&["char-array-waste"], &["rows"], Some("arrays"), true),
        ),
        (&c, case(&["system-properties"], &["entries"], None, false)),
        (
            &c,
            case(&["collections-by-size"], &["rows"], Some("total"), true),
        ),
        (&c, case(&["collection-fill"], &["rows"], None, false)),
        (&c, case(&["map-collisions"], &["rows"], None, false)),
        (
            &c,
            case(&["arrays-by-size"], &["rows"], Some("total"), true),
        ),
        (&c, case(&["array-fill"], &["rows"], None, false)),
        (
            &c,
            case(&["constant-arrays"], &["rows"], Some("total"), true),
        ),
    ];
    // The commands that take an object or two dumps.
    let refs = vec!["refs", d, holder.as_str()];
    let path = vec!["path", d, holder.as_str()];
    let paths = vec!["path", d, holder.as_str(), "--all"];
    let diff = vec!["diff", d, d, "--all"];
    let diff_dom = vec!["diff", d, d, "--dominators", "--depth", "2"];
    let diff_threads = vec!["diff", d, d, "--threads"];
    let coll = vec!["collection", cd, list.as_str()];
    for (env, args, rows, total, limit) in [
        (&e, refs, &["references"][..], Some("total"), true),
        (&e, path, &["steps"], None, false),
        (&e, paths, &["nodes"], None, true),
        (&e, diff, &["rows"], Some("matching_groups"), true),
        (&e, diff_dom, &["nodes"], None, true),
        (&e, diff_threads, &["rows"], Some("total"), true),
        (&c, coll, &["members"], None, true),
    ] {
        cases.push((
            env,
            ListCase {
                args,
                rows,
                total,
                limit,
            },
        ));
    }
    let mut checked = std::collections::BTreeSet::new();
    for (env, case) in &cases {
        // The dump after the command's name, unless the case names it (path, diff, refs).
        let mut args = case.args.clone();
        let dump = env.dump_arg();
        if !args.contains(&dump) && args[0] != "cache" {
            args.insert(1, dump);
        }
        if case.limit {
            args.extend(["--limit", "0"]);
        }
        let j = env.json(&args);
        let rows = at(&j, case.rows);
        if let Some(t) = case.total {
            assert_eq!(rows.len() as u64, j[t].as_u64().unwrap(), "{args:?}: {t}");
        }
        if j.get("more").is_some() {
            assert_eq!(j["more"], false, "{args:?}: all rows shown");
        }
        let nd = env.out(&args, "ndjson");
        let lines: Vec<Json> = nd
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(&lines, rows, "{args:?}: ndjson is the rows");
        let csv = env.out(&args, "csv");
        assert_eq!(csv.lines().count(), rows.len() + 1, "{args:?}: csv");
        // One row fewer than all of them: the list says more follow (not for limits per
        // parent in a tree, nor on the paths of `path --all`).
        let per_parent =
            args[0] == "dominators" || args[0] == "path" || args.contains(&"--dominators");
        if case.limit && !per_parent && rows.len() > 1 && j.get("more").is_some() {
            let mut cut = args.clone();
            let n = (rows.len() - 1).to_string();
            *cut.last_mut().unwrap() = &n;
            let j = env.json(&cut);
            assert_eq!(at(&j, case.rows).len(), rows.len() - 1, "{cut:?}");
            assert_eq!(j["more"], true, "{cut:?}");
        }
        checked.insert(args[0]);
    }
    assert_eq!(checked.len(), 25, "{checked:?}");
    // Documents reject the rows alone.
    for args in [
        &["inspect", d, &holder][..],
        &["info", d],
        &["index", d],
        &["report", d],
        &["top", d],
        &["config", "show"],
    ] {
        for f in ["ndjson", "csv"] {
            let mut a = args.to_vec();
            a.extend(["--format", f]);
            let out = e.run(&a);
            assert_eq!(out.status.code(), Some(2), "{a:?}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("table or json"), "{a:?}: {err}");
        }
    }
}

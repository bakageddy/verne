//! The stable commands, run as a user would: outputs, exit codes, and a second run that does
//! no work. Over a small dump made with the testkit builder.

#![allow(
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

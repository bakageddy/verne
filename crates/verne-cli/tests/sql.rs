//! `verne sql` and `verne schema` as an agent runs them: results in every format, the row
//! limit, the stages and their exit codes, errors as JSON, and the schema document.

#![cfg(feature = "sql")]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod cli_schema;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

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

/// The small dump with `extra` more rooted nodes.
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
        let id = 0x3_0000 + 0x100 * i;
        b.instance(id, 0, C_NODE, &[Value::Object(0)]);
        b.simple_root(GcRootKind::JniGlobal, id);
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

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_verne"));
        c.args(args)
            .env("VERNE_INDEX_DIR", self.tmp.path().join("indexes"))
            .env("VERNE_CONFIG", self.tmp.path().join("none.toml"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn sql(&self, extra: &[&str], query: &str) -> Output {
        let mut a = vec!["sql", self.dump.to_str().unwrap(), query];
        a.extend(extra);
        self.run(&a)
    }

    /// A query that must succeed, as the JSON document.
    fn json(&self, extra: &[&str], query: &str) -> Json {
        let mut a = vec!["--format", "json"];
        a.extend(extra);
        let out = self.sql(&a, query);
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn stderr_json(out: &Output) -> Json {
    serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn queries_build_the_graph_stage_and_answer_in_json() {
    let env = Env::new();
    let j = env.json(
        &[],
        "SELECT class_name(class_id) AS class, count(*) AS n FROM objects \
                           GROUP BY 1 ORDER BY 1",
    );
    assert_eq!(
        j["columns"][1],
        serde_json::json!({"name": "n", "type": "BIGINT"})
    );
    let rows = j["rows"].as_array().unwrap();
    let node = rows
        .iter()
        .find(|r| r["class"] == "com.example.Node")
        .unwrap();
    // The graph stage counts every object, reachable or not.
    assert_eq!(node["n"], 4);
    // Keys in column order.
    let text = String::from_utf8(
        env.sql(&["--format", "json"], "SELECT 1 AS b, 2 AS a")
            .stdout,
    )
    .unwrap();
    assert!(text.contains(r#"{"b":1,"a":2}"#), "{text}");
    assert_eq!(
        (j["truncated"].as_bool(), j["limit"].as_u64()),
        (Some(false), Some(1000))
    );
}

#[test]
fn the_histogram_in_sql_is_verne_histogram() {
    let env = Env::new();
    let d = env.dump.to_str().unwrap();
    for full in [false, true] {
        if full {
            let out = env.run(&["index", "--full", d]);
            assert!(out.status.success());
        }
        let args = [
            "histogram",
            d,
            "--format",
            "json",
            "--sort",
            "count",
            "--limit",
            "100",
        ];
        let h: Json = serde_json::from_slice(&env.run(&args).stdout).unwrap();
        let want: Vec<(String, u64, u64)> = h["classes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["class"].as_str().unwrap().to_owned(),
                    c["objects"].as_u64().unwrap(),
                    c["shallow_bytes"].as_u64().unwrap(),
                )
            })
            .collect();
        let j = env.json(
            &[],
            "SELECT class_name(class_id) AS class, count(*) AS n, sum(shallow_size) AS bytes \
             FROM objects GROUP BY class_id ORDER BY n DESC, class, class_id",
        );
        let got: Vec<(String, u64, u64)> = j["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["class"].as_str().unwrap().to_owned(),
                    r["n"].as_u64().unwrap(),
                    r["bytes"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(got, want, "full = {full}");
    }
}

#[test]
fn full_stage_queries_exit_5_until_built() {
    let env = Env::new();
    let q = "SELECT id, retained_size FROM objects ORDER BY retained_size DESC LIMIT 1";
    let out = env.sql(&["--format", "json"], q);
    assert_eq!(out.status.code(), Some(5));
    let e = stderr_json(&out);
    assert_eq!(e["error"]["kind"], "needs_full");
    assert_eq!(e["error"]["exit_code"], 5);
    assert!(
        e["error"]["message"].as_str().unwrap().contains("--full"),
        "{e}"
    );
    assert_eq!(out.stdout, b"");
    // Text errors for people.
    let out = env.sql(&["--format", "table"], q);
    assert_eq!(out.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&out.stderr).contains("verne sql --full"));
    // --full builds it; then the plain command works too.
    let j = env.json(&["--full"], q);
    assert_eq!(j["rows"].as_array().unwrap().len(), 1);
    let j = env.json(&[], "SELECT count(*) AS n FROM objects");
    // 6 classes (the synthetic system class loader's included), 5 objects, 2 unreachable.
    assert_eq!(
        j["rows"][0]["n"], 9,
        "reachable objects only with the full stage"
    );
    let j = env.json(&[], "SELECT count(*) AS n FROM all_objects");
    assert_eq!(j["rows"][0]["n"], 11);
}

#[test]
fn wrong_queries_exit_2_with_the_valid_names() {
    let env = Env::new();
    let out = env.sql(&["--format", "json"], "SELECT shallow FROM objects");
    assert_eq!(out.status.code(), Some(2));
    let e = stderr_json(&out);
    assert_eq!(e["error"]["kind"], "sql");
    let m = e["error"]["message"].as_str().unwrap();
    assert!(m.contains("shallow_size") && m.contains("class_id"), "{m}");
    let out = env.sql(&["--format", "ndjson"], "SELECT * FROM objcts");
    let m = stderr_json(&out)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(m.contains("Tables:") && m.contains("gc_roots"), "{m}");
    let out = env.sql(&["--format", "json"], "DROP TABLE objects");
    assert_eq!(out.status.code(), Some(2));
    // A missing dump is not a query error.
    let out = env.run(&[
        "sql",
        "/nonexistent/x.hprof",
        "SELECT 1",
        "--format",
        "json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr_json(&out)["error"]["kind"], "failure");
}

#[test]
fn limits_cut_results_and_say_so() {
    let env = Env::new();
    let out = env.sql(
        &["--format", "json", "--limit", "3"],
        "SELECT id FROM objects",
    );
    let j: Json = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["rows"].as_array().unwrap().len(), 3);
    assert_eq!(
        (j["row_count"].as_u64(), j["truncated"].as_bool()),
        (Some(3), Some(true))
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("--limit"));
    let j = env.json(&["--limit", "0"], "SELECT id FROM objects");
    assert_eq!(j["rows"].as_array().unwrap().len(), 11);
    assert_eq!(
        (j["truncated"].as_bool(), j["limit"].as_u64()),
        (Some(false), None)
    );
    let j = env.json(&["--limit", "11"], "SELECT id FROM objects");
    assert_eq!(j["truncated"], false, "exactly the limit is not truncated");
}

#[test]
fn every_format_and_every_way_to_pass_a_query() {
    let env = Env::new();
    let q = "SELECT id, hex_address(address) AS addr FROM objects WHERE id IN (5, 6) ORDER BY id";
    let out = env.sql(&["--format", "csv"], q);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id,addr\n5,0x20000\n6,0x20100\n"
    );
    let out = env.sql(&["--format", "ndjson"], q);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "{\"id\":5,\"addr\":\"0x20000\"}\n{\"id\":6,\"addr\":\"0x20100\"}\n"
    );
    let out = env.sql(&["--format", "table"], q);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id  addr\n 5  0x20000\n 6  0x20100\n"
    );
    // Not a terminal: JSON.
    let out = env.sql(&[], q);
    let _: Json = serde_json::from_slice(&out.stdout).unwrap();
    // From a file, with a trailing semicolon.
    let f = env.tmp.path().join("q.sql");
    std::fs::write(&f, format!("{q};\n")).unwrap();
    let d = env.dump.to_str().unwrap();
    let out = env.run(&["sql", d, "--file", f.to_str().unwrap(), "--format", "csv"]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id,addr\n5,0x20000\n6,0x20100\n"
    );
    // From stdin.
    let mut child = env
        .command(&["sql", d, "-", "--format", "csv"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(q.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id,addr\n5,0x20000\n6,0x20100\n"
    );
}

#[test]
fn timeouts_fail_with_a_timeout_error() {
    let env = Env::new();
    let out = env.sql(
        &["--format", "json", "--timeout", "0.001"],
        "SELECT count(*) FROM generate_series(1, 1000000000)",
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr_json(&out)["error"]["kind"], "timeout");
}

#[test]
fn the_schema_command_prints_the_schema_document() {
    let env = Env::new();
    let out = env.run(&["schema", "--format", "table"]);
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/sql-schema.md"
    ))
    .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.trim_end(), doc.trim_end());
    let j: Json = serde_json::from_slice(&env.run(&["schema"]).stdout).unwrap();
    let tables: Vec<&str> = j["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        tables.contains(&"objects") && tables.contains(&"refs"),
        "{tables:?}"
    );
    assert_ne!(j["functions"].as_array().unwrap().len(), 0);
    assert_ne!(j["examples"].as_array().unwrap().len(), 0);
}

#[test]
fn json_matches_cli_json_md() {
    let env = Env::new();
    let d = env.dump.to_str().unwrap();
    let j = env.json(
        &[],
        "SELECT id, class_name(class_id) AS class, NULL AS nothing FROM objects",
    );
    assert_eq!(cli_schema::validate(&j), "verne-sql/1");
    assert_eq!(j["stage"], "graph");
    let j: Json = serde_json::from_slice(&env.run(&["schema", "--format", "json"]).stdout).unwrap();
    assert_eq!(cli_schema::validate(&j), "verne-schema/1");
    assert!(env.run(&["index", "--full", d]).status.success());
    let j = env.json(&[], "SELECT * FROM objects LIMIT 2");
    assert_eq!(cli_schema::validate(&j), "verne-sql/1");
    assert_eq!(j["stage"], "full");
}

#[test]
fn path_to_root_is_verne_path() {
    let env = Env::new();
    let d = env.dump.to_str().unwrap();
    assert!(env.run(&["index", "--full", d]).status.success());
    for id in 0..11u32 {
        let out = env.run(&["path", d, &id.to_string(), "--format", "json"]);
        let sql = env.json(
            &[],
            &format!("SELECT id FROM path_to_root({id}) ORDER BY ord"),
        );
        let got: Vec<u64> = sql["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        if !out.status.success() {
            continue;
        }
        let p: Json = serde_json::from_slice(&out.stdout).unwrap();
        let want: Vec<u64> = p["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["object"]["id"].as_u64().unwrap())
            .collect();
        assert_eq!(got, want, "object {id}");
    }
}

#[test]
fn attached_dumps_are_a_schema_of_their_own() {
    let env = Env::new();
    let older = env.tmp.path().join("older.hprof");
    std::fs::write(&older, small_dump_with(0)).unwrap();
    // The main dump: two more nodes.
    std::fs::write(&env.dump, small_dump_with(2)).unwrap();
    let attach = format!("base={}", older.display());
    let q = "SELECT (SELECT count(*) FROM objects) AS now, \
             (SELECT count(*) FROM base.objects) AS before, \
             (SELECT count(*) FROM base.objects WHERE base_class_name(class_id) = \
             'com.example.Node') AS nodes";
    let j = env.json(&["--attach", &attach], q);
    assert_eq!(cli_schema::validate(&j), "verne-sql/1");
    let r = &j["rows"][0];
    assert_eq!(
        r["now"].as_u64().unwrap(),
        r["before"].as_u64().unwrap() + 2
    );
    assert_eq!(r["nodes"], 4);
    assert_eq!(j["attached"][0]["name"], "base");
    assert_eq!(j["attached"][0]["stage"], "graph");
    // Without --attach the key is absent.
    assert!(env.json(&[], "SELECT 1 AS x").get("attached").is_none());
    // The attached dump follows the main dump's stage, both ways.
    let j = env.json(
        &["--attach", &attach, "--full"],
        "SELECT count(*) AS n FROM base_dominated(0)",
    );
    assert_eq!(
        (j["stage"].as_str(), j["attached"][0]["stage"].as_str()),
        (Some("full"), Some("full"))
    );
    let fresh = env.tmp.path().join("fresh.hprof");
    std::fs::write(&fresh, small_dump_with(1)).unwrap();
    let out = env.run(&[
        "sql",
        fresh.to_str().unwrap(),
        "--format",
        "json",
        "--attach",
        &attach,
        "SELECT count(*) AS n FROM objects",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: Json = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (j["stage"].as_str(), j["attached"][0]["stage"].as_str()),
        (Some("full"), Some("full"))
    );
    // Two attachments; a wrong name, a name used twice, a missing dump, no `=`.
    let two = format!("other={}", older.display());
    let j = env.json(
        &["--attach", &attach, "--attach", &two],
        "SELECT count(*) AS n FROM other.classes",
    );
    assert_eq!(j["attached"].as_array().unwrap().len(), 2);
    let code = |a: &[&str]| env.sql(a, "SELECT 1").status.code();
    let bad = format!("Base={}", older.display());
    assert_eq!(code(&["--attach", &bad]), Some(2));
    assert_eq!(code(&["--attach", &attach, "--attach", &attach]), Some(2));
    assert_eq!(code(&["--attach", "base=/nonexistent/x.hprof"]), Some(1));
    assert_eq!(code(&["--attach", "base"]), Some(2));
}

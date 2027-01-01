//! Questions asked through SQL on the fixture dumps (`target/fixtures/graph-*.hprof`, from
//! `just fixtures`), checked against their `*.expected.json`: class counts, what each
//! `fixture.Roots` static keeps alive, what the worker threads' frames hold, static values
//! and the garbage.
//!
//! The dumps are generated, not checked in, so the test is ignored by default:
//! `just sql-fixtures` (or `cargo test -p verne-sql --release --test fixtures -- --ignored`).
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::print_stdout,
    clippy::too_many_lines
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value as Json;
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_sql::arrow::util::display::{ArrayFormatter, FormatOptions};
use verne_sql::{Options, Sql};
use verne_store::index::Stage;
use verne_store::{FileSource, Fingerprint};

const VARIANTS: [&str; 9] = [
    "g1",
    "serial",
    "parallel",
    "nocoops",
    "align16",
    "zgc",
    "zgc-gen",
    "shenandoah",
    "epsilon",
];

fn fixture_dir() -> PathBuf {
    std::env::var_os("VERNE_FIXTURES").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures"),
        PathBuf::from,
    )
}

fn rows(sql: &Sql, q: &str) -> Vec<Vec<String>> {
    let b = sql.collect(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    let opts = FormatOptions::default().with_null("NULL");
    let mut out = Vec::new();
    for b in &b {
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

fn one(sql: &Sql, q: &str) -> String {
    let r = rows(sql, q);
    assert_eq!(r.len(), 1, "{q}: {r:?}");
    r[0][0].clone()
}

fn num(sql: &Sql, q: &str) -> u64 {
    one(sql, q).parse().unwrap_or_else(|_| panic!("{q}"))
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The object a static field refers to: `pkg.Class.FIELD`.
fn static_target(sql: &Sql, path: &str) -> Option<u64> {
    let (class, field) = path.rsplit_once('.').unwrap();
    let v = one(
        sql,
        &format!(
            "SELECT s.object_id FROM static_fields s JOIN classes c ON c.id = s.class_id \
             WHERE c.name = {} AND s.name = {}",
            quote(class),
            quote(field)
        ),
    );
    v.parse().ok()
}

fn class_ids(sql: &Sql, name: &str) -> Vec<String> {
    rows(
        sql,
        &format!(
            "SELECT id FROM classes WHERE name = {} ORDER BY id",
            quote(name)
        ),
    )
    .into_iter()
    .map(|r| r[0].clone())
    .collect()
}

fn check(variant: &str, dump: &Path, expected: &Json, tmp: &Path) {
    let src = FileSource::open(dump).unwrap();
    let fp = Fingerprint::of_file(&src).unwrap();
    let dir = tmp.join(fp.folder_name());
    ensure_index(
        &src,
        dump,
        &fp,
        &dir,
        Stage::Full,
        false,
        &BuildOptions::default(),
        &mut |_| {},
    )
    .unwrap();
    let sql = Sql::open(
        Arc::new(StoredIndex::open(&dir).unwrap()),
        &Options::new(tmp.join("scratch")),
    )
    .unwrap();
    let mut checks = 0u64;

    // Classes: how many of each name, instances in the dump, reachable instances, the same
    // count through instances_of and through a scan of objects.
    for (name, c) in expected["classes"].as_object().unwrap() {
        let q = quote(name);
        let got = rows(
            &sql,
            &format!(
                "SELECT count(*), coalesce(sum(instances), 0), coalesce(sum(reachable_instances), 0) \
                 FROM classes WHERE name = {q}"
            ),
        );
        let want = [
            &c["classes"],
            &c["instances_in_dump"],
            &c["reachable_instances"],
        ]
        .map(|v| v.as_u64().unwrap().to_string());
        assert_eq!(got[0], want, "{variant}: class {name}");
        if c["classes"].as_u64() == Some(1) {
            let by_fn = num(&sql, &format!("SELECT count(*) FROM instances_of({q})"));
            let by_scan = num(
                &sql,
                &format!(
                    "SELECT count(*) FROM all_objects WHERE class_id = {}",
                    class_ids(&sql, name)[0]
                ),
            );
            assert_eq!(
                by_fn.to_string(),
                want[2],
                "{variant}: instances_of({name})"
            );
            assert_eq!(by_scan.to_string(), want[1], "{variant}: scan of {name}");
        }
        checks += 1;
    }

    // What each fixture.Roots static keeps alive.
    for (path, r) in expected["roots"].as_object().unwrap() {
        let Some(class) = r["class"].as_str() else {
            continue;
        };
        let Some(id) = static_target(&sql, path) else {
            panic!("{variant}: {path} is null");
        };
        assert_eq!(
            one(&sql, &format!("SELECT class_name(object_class({id}))")),
            class,
            "{variant}: {path}"
        );
        match r["idom"]["kind"].as_str() {
            Some("class") => {
                let c = r["idom"]["class"].as_str().unwrap();
                let got = one(
                    &sql,
                    &format!("SELECT dominator_id FROM objects WHERE id = {id}"),
                );
                assert!(
                    class_ids(&sql, c).contains(&got),
                    "{variant}: idom of {path}"
                );
            }
            Some("root") => {
                let got = one(
                    &sql,
                    &format!("SELECT dominator_id FROM objects WHERE id = {id}"),
                );
                assert_eq!(got, "NULL", "{variant}: idom of {path}");
            }
            _ => {}
        }
        if let Some(n) = r["retained_objects"].as_u64() {
            let got = num(
                &sql,
                &format!("SELECT retained_objects FROM objects WHERE id = {id}"),
            );
            assert_eq!(got, n, "{variant}: retained objects of {path}");
            let listed = num(&sql, &format!("SELECT count(*) FROM dominated({id})"));
            assert_eq!(listed, n, "{variant}: dominated({path})");
            // The shallow sizes of the retained set add up to the retained size.
            let (sum, retained) = (
                num(
                    &sql,
                    &format!("SELECT sum(shallow_size) FROM dominated({id})"),
                ),
                num(
                    &sql,
                    &format!("SELECT retained_size FROM objects WHERE id = {id}"),
                ),
            );
            assert_eq!(sum, retained, "{variant}: retained size of {path}");
        }
        if let Some(by_class) = r["retained_by_class"].as_object() {
            let got: BTreeMap<String, u64> = rows(
                &sql,
                &format!("SELECT class_name(class_id), count(*) FROM dominated({id}) GROUP BY 1"),
            )
            .into_iter()
            .map(|r| (r[0].clone(), r[1].parse().unwrap()))
            .collect();
            let want: BTreeMap<String, u64> = by_class
                .iter()
                .map(|(k, v)| (k.clone(), v.as_u64().unwrap()))
                .collect();
            assert_eq!(got, want, "{variant}: retained by class of {path}");
        }
        // A path from a GC root ends at the object.
        let path_ids = rows(
            &sql,
            &format!("SELECT id FROM path_to_root({id}) ORDER BY ord"),
        );
        assert_eq!(
            path_ids.last().map(|r| r[0].clone()),
            Some(id.to_string()),
            "{variant}: {path}"
        );
        checks += 1;
    }

    // The worker threads: their fixture.* frames, innermost first, and the classes of the
    // fixture.* objects each frame holds.
    let frames_of = |thread: &str| -> Vec<(String, Vec<String>)> {
        let frames = rows(
            &sql,
            &format!(
                "SELECT depth, class_name || '.' || method FROM stack_frames \
                 WHERE thread_id = {thread} AND class_name LIKE 'fixture.%' ORDER BY depth"
            ),
        );
        frames
            .into_iter()
            .map(|f| {
                let mut held: Vec<String> = rows(
                    &sql,
                    &format!(
                        "SELECT class_name(object_class(object_id)) AS c FROM frame_locals \
                         WHERE thread_id = {thread} AND depth = {} \
                         AND class_name(object_class(object_id)) LIKE 'fixture.%'",
                        f[0]
                    ),
                )
                .into_iter()
                .map(|r| r[0].clone())
                .collect();
                held.sort();
                (f[1].clone(), held)
            })
            .collect()
    };
    let workers: Vec<String> = rows(
        &sql,
        "SELECT t.thread_id FROM threads t JOIN objects o ON o.id = t.thread_id \
         WHERE class_name(o.class_id) = 'fixture.WorkerThread'",
    )
    .into_iter()
    .map(|r| r[0].clone())
    .collect();
    let mut want: Vec<Vec<(String, Vec<String>)>> = expected["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            t["fixture_frames_top_down"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    let mut held: Vec<String> = f["objects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|o| o["class"].as_str().unwrap().to_owned())
                        .collect();
                    held.sort();
                    (f["method"].as_str().unwrap().to_owned(), held)
                })
                .collect()
        })
        .collect();
    let mut got: Vec<Vec<(String, Vec<String>)>> = workers.iter().map(|t| frames_of(t)).collect();
    want.sort();
    got.sort();
    assert_eq!(got, want, "{variant}: worker threads");
    checks += 1;

    // Static values.
    for (class, fields) in expected["statics"].as_object().unwrap() {
        let Some(fields) = fields.as_object() else {
            continue;
        };
        for (field, v) in fields {
            let r = rows(
                &sql,
                &format!(
                    "SELECT s.type, s.value, class_name(object_class(s.object_id)) \
                     FROM static_fields s JOIN classes c ON c.id = s.class_id \
                     WHERE c.name = {} AND s.name = {}",
                    quote(class),
                    quote(field)
                ),
            );
            assert_eq!(r.len(), 1, "{variant}: {class}.{field}");
            let (ty, value, target) = (&r[0][0], &r[0][1], &r[0][2]);
            assert_eq!(
                ty,
                v["type"].as_str().unwrap(),
                "{variant}: {class}.{field}"
            );
            match (ty.as_str(), &v["value"]) {
                ("object", Json::Null) => assert_eq!(target, "NULL"),
                ("object", o) => assert_eq!(target, o["class"].as_str().unwrap()),
                ("char", Json::String(s)) => assert_eq!(value, s),
                (_, Json::Bool(b)) => assert_eq!(value, &b.to_string()),
                (_, Json::Number(n)) => {
                    let (a, b): (f64, f64) = (value.parse().unwrap(), n.as_f64().unwrap());
                    assert!(
                        a.total_cmp(&b).is_eq(),
                        "{variant}: {class}.{field} = {value}, expected {n}"
                    );
                }
                other => panic!("{variant}: {class}.{field}: {other:?}"),
            }
            checks += 1;
        }
    }

    // Garbage: in the dump or not, never reachable.
    let g = &expected["garbage"];
    let got = rows(
        &sql,
        &format!(
            "SELECT coalesce(sum(instances), 0), coalesce(sum(reachable_instances), 0) \
             FROM classes WHERE name = {}",
            quote(g["class"].as_str().unwrap())
        ),
    );
    assert_eq!(
        got[0],
        [
            g["in_dump"].as_u64().unwrap().to_string(),
            g["reachable"].as_u64().unwrap().to_string()
        ],
        "{variant}: garbage"
    );
    // Unreachable objects by class sum to the index's totals.
    let (u, total) = (
        num(
            &sql,
            "SELECT coalesce(sum(objects), 0) FROM unreachable_classes",
        ),
        num(&sql, "SELECT unreachable_objects FROM summary"),
    );
    assert_eq!(u, total, "{variant}: unreachable");
    println!("{variant}: {checks} checks passed");
}

#[test]
#[ignore = "needs the fixture dumps: just fixtures"]
fn sql_answers_match_the_fixture_expectations() {
    let dir = fixture_dir();
    let tmp = tempfile::tempdir().unwrap();
    for v in VARIANTS {
        let dump = dir.join(format!("graph-{v}.hprof"));
        let exp = dir.join(format!("graph-{v}.expected.json"));
        let expected: Json = serde_json::from_str(
            &std::fs::read_to_string(&exp).unwrap_or_else(|e| panic!("{}: {e}", exp.display())),
        )
        .unwrap();
        check(v, &dump, &expected, tmp.path());
    }
}

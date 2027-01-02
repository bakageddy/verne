//! SQL over a synthetic dump: the SQL answers equal the typed ones, filters reach the scans,
//! the stages behave, results and errors are what an agent needs, memory is accounted, and
//! queries stop when dropped.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::cast_possible_truncation
)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{explain, indexed, numbers, query, rows};
use verne_sql::arrow::array::{Array, AsArray, RecordBatch};
use verne_sql::arrow::datatypes::UInt64Type;
use verne_sql::format::{Format, Writer};
use verne_sql::{Error, Part, Query, Sink};

fn small() -> &'static common::Indexed {
    static S: std::sync::OnceLock<common::Indexed> = std::sync::OnceLock::new();
    S.get_or_init(|| indexed(40))
}

/// Enough objects for several partitions, spilling sorts and long queries.
fn big() -> &'static common::Indexed {
    static B: std::sync::OnceLock<common::Indexed> = std::sync::OnceLock::new();
    B.get_or_init(|| indexed(300_000))
}

fn err(sql: &verne_sql::Sql, q: &str) -> Error {
    match sql.collect(q) {
        Ok(_) => panic!("{q} succeeded"),
        Err(e) => e,
    }
}

#[test]
fn the_class_histogram_matches_the_stored_one() {
    for full in [false, true] {
        let ix = small();
        let sql = ix.sql(full);
        let stored = ix.stored(full);
        let all = stored.histogram().unwrap();
        let per_class: Vec<[u64; 2]> = match stored.class_summary().unwrap() {
            Some((reachable, _)) => reachable.to_vec(),
            None => all.as_slice().to_vec(),
        };
        let got: BTreeMap<u64, [u64; 2]> = query(
            &sql,
            "SELECT class_id, count(*), sum(shallow_size) FROM objects GROUP BY class_id",
        )
        .into_iter()
        .map(|r| {
            (
                r[0].parse().unwrap(),
                [r[1].parse().unwrap(), r[2].parse().unwrap()],
            )
        })
        .collect();
        let want: BTreeMap<u64, [u64; 2]> = (0u64..)
            .zip(&per_class)
            .filter(|(_, h)| h[0] > 0)
            .map(|(c, h)| (c, *h))
            .collect();
        assert_eq!(got, want, "full = {full}");
        // The stored totals in classes agree with both.
        let col = if full {
            "reachable_instances"
        } else {
            "instances"
        };
        let from_classes: BTreeMap<u64, u64> = query(
            &sql,
            &format!("SELECT id, {col} FROM classes WHERE {col} > 0"),
        )
        .into_iter()
        .map(|r| (r[0].parse().unwrap(), r[1].parse().unwrap()))
        .collect();
        assert_eq!(
            from_classes,
            want.iter()
                .map(|(c, h)| (*c, h[0]))
                .collect::<BTreeMap<_, _>>()
        );
    }
}

#[test]
fn retained_sets_sum_to_retained_sizes() {
    let sql = small().sql(true);
    let objects = query(
        &sql,
        "SELECT id, retained_size, retained_objects, dom_pos FROM objects ORDER BY id",
    );
    assert!(objects.len() > 40);
    for r in &objects {
        let got = query(
            &sql,
            &format!(
                "SELECT coalesce(sum(shallow_size), 0), count(*) FROM dominated({})",
                r[0]
            ),
        );
        assert_eq!(got[0], vec![r[1].clone(), r[2].clone()], "object {}", r[0]);
        // The dom_pos form of the same set.
        let by_pos = numbers(
            &sql,
            &format!(
                "SELECT count(*) FROM objects WHERE dom_pos >= {p} AND dom_pos < {p} + {n}",
                p = r[3],
                n = r[2]
            ),
        );
        assert_eq!(by_pos[0].to_string(), r[2]);
    }
    // Children partition the set minus the object itself.
    let kids = numbers(
        &sql,
        "SELECT coalesce(sum(retained_objects), 0) FROM dominator_children(47)",
    );
    let total = numbers(&sql, "SELECT retained_objects FROM objects WHERE id = 47");
    assert_eq!(kids[0] + 1, total[0]);
}

#[test]
fn referrers_and_referents_are_inverses() {
    for full in [false, true] {
        let sql = small().sql(full);
        let table = if full { "refs" } else { "all_refs" };
        let edges = query(&sql, &format!("SELECT src_id, dst_id FROM {table}"));
        let n = numbers(&sql, "SELECT count(*) FROM all_objects")[0];
        let mut from_fns = Vec::new();
        let mut into: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in 0..n {
            let kept = !full
                || numbers(
                    &sql,
                    &format!("SELECT count(*) FROM objects WHERE id = {id}"),
                )[0] == 1;
            if kept {
                for r in query(
                    &sql,
                    &format!("SELECT id FROM referents({id}) ORDER BY ord"),
                ) {
                    from_fns.push(vec![id.to_string(), r[0].clone()]);
                }
            }
            let mut who: Vec<String> = query(&sql, &format!("SELECT id FROM referrers({id})"))
                .into_iter()
                .map(|r| r[0].clone())
                .collect();
            who.sort();
            into.insert(id.to_string(), who);
        }
        assert_eq!(from_fns, edges, "full = {full}");
        let mut by_dst: BTreeMap<String, Vec<String>> =
            (0..n).map(|i| (i.to_string(), Vec::new())).collect();
        for e in &edges {
            by_dst.get_mut(&e[1]).unwrap().push(e[0].clone());
        }
        for v in by_dst.values_mut() {
            v.sort();
        }
        assert_eq!(into, by_dst, "full = {full}");
        // A dst_id filter (the inbound graph with the full stage) gives the same rows.
        let mut pinned = query(
            &sql,
            &format!("SELECT src_id FROM {table} WHERE dst_id = 12"),
        );
        pinned.sort();
        let want: Vec<Vec<String>> = by_dst["12"].iter().map(|s| vec![s.clone()]).collect();
        assert_eq!(pinned, want);
    }
}

#[test]
fn paths_to_roots_match_the_engine() {
    let ix = small();
    let sql = ix.sql(true);
    let stored = ix.stored(true);
    let view = stored.view().unwrap();
    let reader = verne_engine::DumpReader::new(&view, &*ix.src);
    let objects = verne_engine::Objects::new(&view, &reader);
    let mat = verne_engine::MatExcludes::new(objects);
    let opts = verne_engine::PathOptions::default();
    for id in numbers(&sql, "SELECT id FROM objects") {
        // What `verne path` prints.
        let p = verne_engine::path_to_root(&objects, &mat, true, &|_, _| None, id as u32, &opts)
            .unwrap();
        let path: Vec<u32> = p.steps.iter().map(|s| s.object.id).collect();
        let got: Vec<u32> = numbers(
            &sql,
            &format!("SELECT id FROM path_to_root({id}) ORDER BY ord"),
        )
        .into_iter()
        .map(|x| x as u32)
        .collect();
        assert_eq!(got, path, "object {id}");
        assert_ne!(got, [] as [u32; 0]);
    }
    // Unreachable: no path.
    assert_eq!(
        query(&sql, "SELECT * FROM path_to_root(49)"),
        [] as [std::vec::Vec<std::string::String>; 0]
    );
}

#[test]
fn filters_projections_and_limits_reach_the_scans() {
    let sql = small().sql(true);
    let p = explain(&sql, "SELECT * FROM objects WHERE id = 12");
    assert!(p.contains("id=[12, 13)"), "{p}");
    assert!(!p.contains("FilterExec"), "{p}");
    let p = explain(&sql, "SELECT id FROM objects WHERE id BETWEEN 10 AND 20");
    assert!(p.contains("id=[10, 21)") && p.contains("cols=[Id]"), "{p}");
    let p = explain(&sql, "SELECT id FROM objects WHERE id > 30 AND id <= 35");
    assert!(p.contains("id=[31, 36)"), "{p}");
    let p = explain(&sql, "SELECT id FROM objects WHERE id IN (3, 5, 7)");
    assert!(
        p.contains("ids=3 listed") && !p.contains("FilterExec"),
        "{p}"
    );
    let p = explain(
        &sql,
        "SELECT sum(shallow_size) FROM objects WHERE class_id = 5",
    );
    assert!(p.contains("class_id=5") && !p.contains("FilterExec"), "{p}");
    // Exact statistics answer a count without a scan.
    let p = explain(&sql, "SELECT count(*) FROM objects WHERE class_id = 5");
    assert!(p.contains("PlaceholderRowExec"), "{p}");
    let p = explain(&sql, "SELECT id, shallow_size FROM objects LIMIT 5");
    assert!(
        p.contains("cols=[Id, Shallow]") && p.contains("limit=Some(5)"),
        "{p}"
    );
    let p = explain(&sql, "SELECT * FROM refs WHERE src_id = 12");
    assert!(
        p.contains("src_id=[12, 13)") && !p.contains("FilterExec"),
        "{p}"
    );
    let p = explain(&sql, "SELECT * FROM refs WHERE dst_id = 12");
    assert!(
        p.contains("dst_ids=1 listed (inbound)") && !p.contains("FilterExec"),
        "{p}"
    );
    // all_refs has unreachable sources the inbound graph leaves out: it filters.
    let p = explain(&sql, "SELECT * FROM all_refs WHERE dst_id = 12");
    assert!(p.contains("FilterExec"), "{p}");
    // A filter the scan cannot apply stays above it.
    let p = explain(&sql, "SELECT id FROM objects WHERE shallow_size > 10");
    assert!(p.contains("FilterExec"), "{p}");
    // The numbers agree with the plans.
    assert_eq!(
        numbers(&sql, "SELECT id FROM objects WHERE id BETWEEN 10 AND 12"),
        [10, 11, 12]
    );
    assert_eq!(
        numbers(&sql, "SELECT id FROM objects WHERE id IN (49, 7, 3, 7)"),
        [3, 7]
    );
    assert_eq!(
        numbers(&sql, "SELECT id FROM all_objects WHERE id IN (49, 7)"),
        [7, 49]
    );
    assert_eq!(
        numbers(&sql, "SELECT count(*) FROM objects WHERE class_id = 5"),
        [40]
    );
    assert_eq!(
        query(
            &sql,
            "SELECT * FROM objects WHERE class_id = 5 AND class_id = 6"
        ),
        [] as [std::vec::Vec<std::string::String>; 0]
    );
    assert_eq!(
        query(&sql, "SELECT * FROM objects WHERE id < 0"),
        [] as [std::vec::Vec<std::string::String>; 0]
    );
}

#[test]
fn scans_are_partitioned_and_joins_filter_the_probe_side() {
    let ix = big();
    let sql = ix.sql_with(true, |o| o.threads = 4);
    let p = explain(&sql, "SELECT sum(shallow_size) FROM objects");
    assert!(p.contains("partitions=4"), "{p}");
    // The hash join's dynamic filter reaches the objects scan ...
    let q = "SELECT o.id, o.class_id FROM refs r JOIN objects o ON o.id = r.dst_id \
             WHERE r.src_id = 1000";
    let p = explain(&sql, q);
    assert!(p.contains("runtime_filters=1"), "{p}");
    // ... and narrows it to the build side's ids: a batch or two instead of the whole heap.
    let before = sql.scan_batches();
    let got = query(&sql, q);
    let batches = sql.scan_batches() - before;
    assert_eq!(got.len(), 2);
    assert!(batches < 10, "{batches} batches");
    // Statistics: a class filter estimates the class's instances, so the small side builds.
    let p = explain(
        &sql,
        "SELECT count(*) FROM objects a JOIN objects b ON a.id = b.id WHERE a.class_id = 6",
    );
    assert!(p.contains("HashJoinExec"), "{p}");
}

#[test]
fn the_graph_stage_answers_what_it_can_and_says_what_needs_the_full_stage() {
    let ix = small();
    let graph = ix.sql(false);
    // Every object, reachable or not, and the columns of the graph stage only.
    assert_eq!(numbers(&graph, "SELECT count(*) FROM objects"), [53]);
    assert_eq!(
        query(&graph, "SELECT * FROM objects WHERE id = 7")[0].len(),
        5
    );
    for (q, what) in [
        (
            "SELECT retained_size FROM objects",
            "column objects.retained_size",
        ),
        (
            "SELECT id FROM objects WHERE reachable",
            "column objects.reachable",
        ),
        ("SELECT * FROM dominated(7)", "dominated()"),
        ("SELECT * FROM path_to_root(7)", "path_to_root()"),
        (
            "SELECT * FROM unreachable_classes",
            "table unreachable_classes",
        ),
        (
            "SELECT retained_bytes FROM classes",
            "column classes.retained_bytes",
        ),
    ] {
        match err(&graph, q) {
            Error::NeedsFull { what: w } => assert_eq!(w, what, "{q}"),
            e => panic!("{q}: {e}"),
        }
    }
    let e = err(&graph, "SELECT retained_size FROM objects");
    assert!(e.to_string().contains("verne sql --full"), "{e}");
    // Referrers work without the inbound graph (by scanning every reference).
    assert_eq!(numbers(&graph, "SELECT id FROM referrers(12)"), [11]);
    // With the full stage: reachable objects only, unless all_objects.
    let full = ix.sql(true);
    assert_eq!(numbers(&full, "SELECT count(*) FROM objects"), [51]);
    assert_eq!(numbers(&full, "SELECT count(*) FROM all_objects"), [53]);
    assert_eq!(
        numbers(&full, "SELECT id FROM all_objects WHERE NOT reachable"),
        [49, 50]
    );
    assert_eq!(
        numbers(&full, "SELECT count(*) FROM all_refs")[0],
        // Each unreachable leaf: its class and the other leaf.
        numbers(&full, "SELECT count(*) FROM refs")[0] + 4
    );
}

struct Count(u64);

impl Sink for Count {
    fn schema(&mut self, _: &verne_sql::arrow::datatypes::SchemaRef) -> Result<(), Error> {
        Ok(())
    }
    fn batch(&mut self, b: &RecordBatch) -> Result<(), Error> {
        self.0 += b.num_rows() as u64;
        Ok(())
    }
}

#[test]
fn row_limits_cut_and_say_so() {
    let sql = big().sql(true);
    let run = |max| {
        let mut c = Count(0);
        let q = Query {
            max_rows: max,
            timeout: None,
        };
        let o = sql.run("SELECT id FROM objects", &q, &mut c).unwrap();
        assert_eq!(o.rows, c.0);
        o
    };
    let o = run(Some(5));
    assert_eq!((o.rows, o.truncated), (5, true));
    let o = run(Some(10_000));
    assert_eq!((o.rows, o.truncated), (10_000, true));
    let all = numbers(&sql, "SELECT count(*) FROM objects")[0];
    let o = run(Some(all));
    assert_eq!((o.rows, o.truncated), (all, false));
    let o = run(None);
    assert_eq!((o.rows, o.truncated), (all, false));
    // EXPLAIN ANALYZE stays the root of its plan under a row limit.
    let mut c = Count(0);
    let q = Query {
        max_rows: Some(5),
        timeout: None,
    };
    sql.run(
        "EXPLAIN ANALYZE SELECT count(*) FROM all_objects",
        &q,
        &mut c,
    )
    .unwrap();
    assert!(c.0 > 0);
}

fn written(sql: &verne_sql::Sql, q: &str, f: Format, max: Option<u64>) -> String {
    let mut w = Writer::new(f, Vec::new());
    let o = sql
        .run(
            q,
            &Query {
                max_rows: max,
                timeout: None,
            },
            &mut w,
        )
        .unwrap();
    String::from_utf8(w.finish(&o, max).unwrap()).unwrap()
}

#[test]
fn results_are_written_in_every_format() {
    let sql = small().sql(true);
    let q = "SELECT id, class_name(class_id) AS class, dominator_id FROM objects \
             WHERE id IN (5, 7, 8) ORDER BY id";
    let t = written(&sql, q, Format::Table, None);
    // Numbers right-aligned, text left-aligned, NULL shown.
    assert_eq!(
        t,
        "id  class             dominator_id\n \
          5  java.lang.Class           NULL\n \
          7  com.example.Node          NULL\n \
          8  com.example.Node             7\n",
        "{t}"
    );
    let j: serde_json::Value =
        serde_json::from_str(&written(&sql, q, Format::Json, Some(2))).unwrap();
    assert_eq!(
        j["columns"][0],
        serde_json::json!({"name": "id", "type": "INT UNSIGNED"})
    );
    assert_eq!(
        j["rows"][1],
        serde_json::json!({"id": 7, "class": "com.example.Node", "dominator_id": null})
    );
    assert_eq!(
        (j["row_count"].as_u64(), j["truncated"].as_bool()),
        (Some(2), Some(true))
    );
    assert_eq!(j["limit"], 2);
    let j: serde_json::Value = serde_json::from_str(&written(
        &sql,
        "SELECT id FROM objects WHERE id = 1000",
        Format::Json,
        None,
    ))
    .unwrap();
    assert_eq!(j["rows"], serde_json::json!([]));
    let nd = written(&sql, q, Format::Ndjson, None);
    let lines: Vec<serde_json::Value> = nd
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2]["dominator_id"], 7);
    let csv = written(
        &sql,
        "SELECT 'a,b' AS x, NULL AS y, 3 AS z",
        Format::Csv,
        None,
    );
    assert_eq!(csv, "x,y,z\n\"a,b\",,3\n");
}

#[test]
fn errors_name_what_exists() {
    let sql = small().sql(true);
    let e = err(&sql, "SELECT retained FROM objects");
    let m = e.to_string();
    assert_eq!(e.kind(), "sql");
    assert!(
        m.contains("retained") && m.contains("retained_size") && m.contains("shallow_size"),
        "{m}"
    );
    let m = err(&sql, "SELECT * FROM objekts").to_string();
    assert!(
        m.contains("objekts") && m.contains("Tables: objects, all_objects"),
        "{m}"
    );
    let m = err(&sql, "SELECT * FROM dominates(7)").to_string();
    assert!(m.contains("dominated(id)"), "{m}");
    let m = err(&sql, "SELECT klass_name(1)").to_string();
    assert!(m.contains("class_name(class_id)"), "{m}");
    let m = err(&sql, "SELECT * FROM dominated(99999999)").to_string();
    assert!(m.contains("no such object"), "{m}");
    let m = err(&sql, "SELECT * FROM instances_of('java.util.Nope')").to_string();
    assert!(m.contains("no class is named"), "{m}");
    let m = err(&sql, "CREATE TABLE t AS SELECT 1").to_string();
    assert_ne!(m, "");
    let m = err(&sql, "COPY (SELECT 1) TO '/tmp/x.csv'").to_string();
    assert_ne!(m, "");
}

#[test]
fn the_schema_document_is_the_implementation() {
    // docs/sql-schema.md is `verne schema`'s output.
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/sql-schema.md");
    let doc = std::fs::read_to_string(path).unwrap_or_default();
    if std::env::var_os("VERNE_BLESS").is_some() {
        std::fs::write(path, verne_sql::schema::markdown()).unwrap();
    } else {
        assert!(
            doc == verne_sql::schema::markdown(),
            "docs/sql-schema.md is out of date: run VERNE_BLESS=1 cargo test -p verne-sql --test sql"
        );
    }
    // Every documented table serves exactly its documented columns, in order, at the full
    // stage; every documented function exists.
    let sql = small().sql(true);
    for t in verne_sql::schema::TABLES {
        let got = query(
            &sql,
            &format!(
                "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
                 WHERE table_name = '{}' ORDER BY ordinal_position",
                t.name
            ),
        );
        let want: Vec<Vec<String>> = t
            .columns
            .iter()
            .map(|c| {
                vec![
                    c.name.to_owned(),
                    c.ty.to_string(),
                    if c.nullable { "YES" } else { "NO" }.to_owned(),
                ]
            })
            .collect();
        assert_eq!(got, want, "table {}", t.name);
    }
    let listed = query(&sql, "SHOW TABLES");
    let ours: Vec<&str> = listed
        .iter()
        .filter(|r| r[1] == "public")
        .map(|r| r[2].as_str())
        .collect();
    let documented: Vec<&str> = verne_sql::schema::TABLES.iter().map(|t| t.name).collect();
    let mut a = ours.clone();
    a.sort_unstable();
    let mut b = documented.clone();
    b.sort_unstable();
    assert_eq!(a, b);
    for f in verne_sql::schema::FUNCTIONS {
        let state = sql.context().state();
        let exists = if f.table {
            state.table_functions().contains_key(f.name)
        } else {
            state.scalar_functions().contains_key(f.name)
        };
        assert!(exists, "{}", f.name);
    }
}

/// The small dump with what objects hold (strings, collections, fields, properties).
fn rich() -> &'static common::Indexed {
    static R: std::sync::OnceLock<common::Indexed> = std::sync::OnceLock::new();
    R.get_or_init(|| common::indexed_rich(40))
}

#[test]
fn every_example_query_runs() {
    let sql = rich().sql(true);
    let graph = rich().sql(false);
    let thread = common::THREAD;
    let addr = format!("{thread:#x}");
    let id = |a: u64| numbers(&sql, &format!("SELECT address_to_id('{a:#x}')"))[0].to_string();
    let tid = id(thread);
    for e in verne_sql::schema::EXAMPLES {
        // The examples use id 1234 and an address; this dump has others.
        let q = e
            .sql
            .replace("thread_id = 1234", &format!("thread_id = {tid}"))
            .replace(
                "collection_entries(1234)",
                &format!("collection_entries({})", id(common::MAP)),
            )
            .replace("fields(1234)", &format!("fields({})", id(common::HOLDER)))
            .replace("1234", &id(common::node(2)))
            .replace("0x7ff0012a8", &addr);
        let b = sql.collect(&q).unwrap_or_else(|x| panic!("{q}: {x}"));
        assert!(common::len(&b) > 0 || q.contains("unreachable"), "{q}");
        match graph.collect(&q) {
            Ok(_) => assert!(!e.full, "{q} works on the graph stage: not (full)"),
            Err(Error::NeedsFull { .. }) => assert!(e.full, "{q}"),
            Err(x) => panic!("{q}: {x}"),
        }
    }
}

#[test]
fn zero_copy_batches_point_into_the_mapping_and_report_their_own_size() {
    let ix = big();
    let stored = Arc::new(ix.stored(true));
    let sql = verne_sql::Sql::open(
        Arc::clone(&stored),
        &verne_sql::Options::new(ix.tmp.path().join("scratch")),
    )
    .unwrap();
    // The session and this test share the index, so they share its mappings.
    let shared = stored.files().shared_array("retained").unwrap();
    let retained: &[u64] = shared.elements().unwrap();
    let mapped = shared.bytes().as_ptr_range();
    let batches = sql
        .collect("SELECT retained_size FROM all_objects")
        .unwrap();
    assert!(batches.len() > 10);
    let mut total = 0;
    for b in &batches {
        let a = b.column(0).as_primitive::<UInt64Type>();
        let values = a.values().inner();
        // A view of the mapping ...
        assert!(
            mapped.contains(&values.as_ptr()),
            "batch values are not in the mapping"
        );
        let at = (values.as_ptr() as usize - mapped.start as usize) / 8;
        assert_eq!(a.values().as_ref(), &retained[at..at + a.len()]);
        // ... that owns (and reports) only this batch's bytes, not the whole column's.
        assert_eq!(values.len(), a.len() * 8);
        assert_eq!(values.capacity(), a.len() * 8);
        let bytes = b.get_array_memory_size();
        assert!(
            bytes <= a.len() * 8 + 256,
            "{bytes} bytes for {} rows",
            a.len()
        );
        total += a.len();
    }
    assert_eq!(total, retained.len());
}

#[test]
fn sorts_larger_than_the_memory_pool_spill_and_finish() {
    let ix = big();
    // 8 MiB of pool for a sort of 300,000 rows of 37 bytes (11 MB, more in the sort's row
    // format), on 8 threads.
    let sql = ix.sql_with(true, |o| {
        o.threads = 8;
        o.memory_limit = Some(8 << 20);
    });
    assert_eq!(sql.partitions(), 1);
    let q = "SELECT id, address, class_id, shallow_size, retained_size, retained_objects \
             FROM all_objects ORDER BY retained_size DESC, id";
    let b = sql.collect(q).unwrap();
    let r = rows(&b);
    assert_eq!(r.len(), 300_000 + 13);
    let sizes: Vec<u64> = r.iter().map(|x| x[4].parse().unwrap()).collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]));
    let a = explain(&sql, &format!("ANALYZE {q}"));
    let spilled = a
        .split("spill_count=")
        .skip(1)
        .filter_map(|s| {
            s.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<u64>()
                .ok()
        })
        .sum::<u64>();
    assert!(spilled > 0, "{a}");
    let scratch = sql.scratch_dir().expect("spills").to_path_buf();
    assert!(scratch.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&scratch).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "scratch folder open to others");
    }
    drop(sql);
    assert!(!scratch.exists(), "scratch folder left behind");
    // A larger pool keeps more partitions (32 MiB each).
    let sql = ix.sql_with(true, |o| {
        o.threads = 8;
        o.memory_limit = Some(64 << 20);
    });
    assert_eq!(sql.partitions(), 2);
}

/// A query that runs for seconds, a small batch at a time: a regular expression over a long
/// string made of every object's id.
const SLOW: &str = "SELECT count(DISTINCT regexp_replace(repeat(CAST(id AS VARCHAR), 300), \
                    '1', '2', 'g')) FROM all_objects";

/// The batches scanned once the scans have stopped: the count after it stayed the same for
/// 300 ms. A cancelled query's tasks stop at their next batch, which a busy machine can delay,
/// so this waits for the quiet window instead of expecting it at a fixed moment.
fn settled(sql: &verne_sql::Sql) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = sql.scan_batches();
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let now = sql.scan_batches();
        if now == last {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "scans still run after 30 s ({last} then {now} batches)"
        );
        last = now;
    }
}

#[test]
fn dropped_and_timed_out_queries_stop() {
    let sql = big().sql_with(true, |o| o.batch_size = 64);
    let t0 = Instant::now();
    let e = sql
        .run(
            SLOW,
            &Query {
                max_rows: None,
                timeout: Some(Duration::from_millis(200)),
            },
            &mut Count(0),
        )
        .unwrap_err();
    assert!(matches!(e, Error::Timeout(_)), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
    // The aborted query's scans stop too, long before the table's last batch.
    let a = settled(&sql);
    assert!(
        a < 300_000 / 64,
        "{a} batches: the timed-out query scanned to the end"
    );
    // Dropping a stream stops its scans.
    let start = sql.scan_batches();
    let stream = sql.stream(SLOW);
    std::thread::sleep(Duration::from_millis(300));
    let running = sql.scan_batches();
    assert!(running > start, "the query did not start");
    drop(stream);
    let a = settled(&sql);
    // A query long enough for the above to mean something: it had not finished.
    assert!(
        a - start < 300_000 / 64,
        "{a} batches: the query finished before it was dropped"
    );
}

/// Every part of a started query, awaited on `futures`' executor (not Tokio's).
fn parts(rows: &mut verne_sql::Rows) -> (Option<String>, u64, Option<Error>) {
    futures::executor::block_on(async {
        let (mut first, mut n) = (None, 0);
        while let Some(p) = rows.next().await {
            match p {
                Ok(Part::Schema(s)) => {
                    assert_eq!(n, 0, "the schema comes first");
                    first = Some(s.field(0).name().clone());
                }
                Ok(Part::Batch(b)) => {
                    assert!(first.is_some(), "a batch before the schema");
                    assert!(b.num_rows() > 0, "an empty batch");
                    n += b.num_rows() as u64;
                }
                Err(e) => return (first, n, Some(e)),
            }
        }
        (first, n, None)
    })
}

#[test]
fn started_queries_hand_out_their_parts_and_stop_when_dropped() {
    let sql = big().sql_with(true, |o| o.batch_size = 64);
    // Cut at the limit, and said so.
    let mut rows = sql.start("SELECT id FROM objects", Some(1000));
    let (first, n, e) = parts(&mut rows);
    assert_eq!((first.as_deref(), n, e.is_none()), (Some("id"), 1000, true));
    assert_eq!((rows.rows(), rows.truncated()), (1000, true));
    // Whole under it.
    let mut rows = sql.start("SELECT id FROM objects WHERE id < 100", Some(1000));
    let (_, n, _) = parts(&mut rows);
    assert_eq!((n, rows.rows(), rows.truncated()), (100, 100, false));
    // An empty result still has its schema.
    let mut rows = sql.start("SELECT id FROM objects WHERE id > id", None);
    let (first, n, _) = parts(&mut rows);
    assert_eq!((first.as_deref(), n), (Some("id"), 0));
    // A wrong query: its error, with the CLI's wording.
    let mut rows = sql.start("SELEC id FROM objects", None);
    let (first, _, e) = parts(&mut rows);
    assert!(first.is_none());
    assert!(matches!(e, Some(Error::Sql { .. })), "{e:?}");
    // Dropped while it runs: its scans stop and its tasks end.
    let start = sql.scan_batches();
    let rows = sql.start(SLOW, None);
    std::thread::sleep(Duration::from_millis(300));
    assert!(sql.scan_batches() > start, "the query did not start");
    assert!(sql.running_tasks() > 0);
    drop(rows);
    let a = settled(&sql);
    assert!(
        a - start < 300_000 / 64,
        "{a} batches: the query finished before it was dropped"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while sql.running_tasks() > 0 {
        assert!(Instant::now() < deadline, "tasks still alive after 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn streams_work_from_another_executor() {
    let sql = small().sql(true);
    let batches: Vec<RecordBatch> = futures::executor::block_on(async {
        use futures::StreamExt;
        sql.stream("SELECT id FROM objects WHERE id < 10")
            .map(|b| b.unwrap())
            .collect()
            .await
    });
    assert_eq!(common::len(&batches), 10);
    let v: Vec<u32> = batches
        .iter()
        .flat_map(|b| {
            b.column(0)
                .as_primitive::<verne_sql::arrow::datatypes::UInt32Type>()
                .values()
                .to_vec()
        })
        .collect();
    assert_eq!(v, (0..10).collect::<Vec<u32>>());
    let _ = v.len();
    let _ = batches[0].column(0).len();
}

#[test]
fn an_attached_dump_has_its_own_schema_and_functions() {
    // The baseline has 40 nodes, the newer dump 41 (both full and graph).
    let newer = indexed(41);
    for full in [true, false] {
        let mut sql = newer.sql(full);
        let base = Arc::new(small().stored(full));
        let src = Arc::clone(&small().src) as Arc<dyn verne_store::DumpSource>;
        sql.attach("base", base, Some(src)).unwrap();
        assert_eq!(sql.attached().collect::<Vec<_>>(), [("base", sql.stage())]);
        let count = |q: &str| numbers(&sql, q)[0];
        assert_eq!(
            count("SELECT count(*) FROM all_objects") - 1,
            count("SELECT count(*) FROM base.all_objects")
        );
        // Every table is in the schema, with the main dump's columns.
        for t in verne_sql::schema::TABLES {
            if t.full && !full {
                continue;
            }
            let cols = |schema: &str| {
                query(
                    &sql,
                    &format!(
                        "SELECT column_name, data_type FROM information_schema.columns \
                         WHERE table_schema = '{schema}' AND table_name = '{}' \
                         ORDER BY ordinal_position",
                        t.name
                    ),
                )
            };
            assert_eq!(cols("base"), cols("public"), "{}", t.name);
        }
        // Functions answer about the attached dump.
        let node = "com.example.Node";
        let q =
            format!("SELECT count(*) FROM base.objects WHERE base_class_name(class_id) = '{node}'");
        assert_eq!(count(&q), 40);
        let q = format!("SELECT count(*) FROM objects WHERE class_name(class_id) = '{node}'");
        assert_eq!(count(&q), 41);
        let id = count(&format!(
            "SELECT min(id) FROM base.objects WHERE base_class_name(class_id) = '{node}'"
        ));
        assert_eq!(
            count(&format!(
                "SELECT base_address_to_id(base_id_to_address({id}))"
            )),
            id
        );
        assert_eq!(
            count(&format!("SELECT count(*) FROM base_referents({id})")),
            count(&format!(
                "SELECT count(*) FROM base.refs WHERE src_id = {id}"
            ))
        );
        if full {
            let own = count(&format!(
                "SELECT retained_size FROM base.objects WHERE id = {id}"
            ));
            let set = count(&format!(
                "SELECT sum(shallow_size) FROM base_dominated({id})"
            ));
            assert_eq!(own, set);
        } else {
            assert!(matches!(
                err(&sql, &format!("SELECT * FROM base_dominated({id})")),
                Error::NeedsFull { .. }
            ));
        }
        // What objects hold, read from the attached dump.
        assert_eq!(
            query(&sql, &format!("SELECT name, type FROM base_fields({id})")),
            [["next", "object"]]
        );
        let next = count(&format!("SELECT object_id FROM base_fields({id})"));
        assert_eq!(count(&format!("SELECT base_field_ref({id}, 'next')")), next);
        assert_eq!(count("SELECT count(*) FROM base.collections"), 1);
        assert_eq!(count("SELECT count(*) FROM base.strings"), 0);
        assert_eq!(count("SELECT count(*) FROM base_strings(0)"), 0);
        assert_eq!(
            count("SELECT size FROM base.collections"),
            count("SELECT size FROM collections") - 1
        );
        // The examples run, and the histogram difference is the added node.
        for e in verne_sql::schema::ATTACH_EXAMPLES {
            if e.full && !full {
                continue;
            }
            let q = e.sql.replace("1234", &id.to_string());
            let b = sql.collect(&q).unwrap_or_else(|x| panic!("{q}: {x}"));
            assert!(common::len(&b) > 0, "{q}");
        }
        let first = &query(&sql, verne_sql::schema::ATTACH_EXAMPLES[0].sql)[0];
        assert_eq!(first[0], node, "{first:?}");
        assert_eq!(first[1], "1");
    }
    // Names that cannot be a schema, and a name used twice.
    let mut sql = newer.sql(false);
    for bad in ["", "Base", "1x", "a-b", "public", "information_schema"] {
        let e = sql.attach(bad, Arc::new(small().stored(false)), None);
        assert!(matches!(e, Err(Error::Sql { .. })), "{bad:?}");
    }
    sql.attach("old", Arc::new(small().stored(false)), None)
        .unwrap();
    assert!(matches!(
        sql.attach("old", Arc::new(small().stored(false)), None),
        Err(Error::Sql { .. })
    ));
}

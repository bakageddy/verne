//! What objects hold: the strings, collections and system properties tables, the scalar
//! functions that read fields and texts, and the table functions that list fields, elements,
//! members and duplicate texts.

#![allow(clippy::unwrap_used, clippy::panic, clippy::too_many_lines)]

mod common;

use std::time::{Duration, Instant};

use common::{HOLDER, LIST, MAP, NAMED_THREAD, TEXTS, numbers, query};
use verne_sql::{Error, Query, Sink};

fn rich() -> &'static common::Indexed {
    static R: std::sync::OnceLock<common::Indexed> = std::sync::OnceLock::new();
    R.get_or_init(|| common::indexed_rich(40))
}

/// The object id at `address`.
fn id(sql: &verne_sql::Sql, address: u64) -> u64 {
    numbers(sql, &format!("SELECT address_to_id('{address:#x}')"))[0]
}

fn one(sql: &verne_sql::Sql, q: &str) -> String {
    let r = query(sql, q);
    assert_eq!(r.len(), 1, "{q}: {r:?}");
    r[0][0].clone()
}

fn err(sql: &verne_sql::Sql, q: &str) -> String {
    match sql.collect(q) {
        Ok(_) => panic!("{q} succeeded"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn string_value_reads_every_text_and_cuts_it() {
    let sql = rich().sql(false);
    for (a, text) in TEXTS {
        let s = id(&sql, a);
        assert_eq!(one(&sql, &format!("SELECT string_value({s})")), text);
        assert_eq!(one(&sql, &format!("SELECT string_value({s}, 0)")), text);
        let two: String = text.chars().take(2).collect();
        assert_eq!(one(&sql, &format!("SELECT string_value({s}, 2)")), two);
        assert_ne!(one(&sql, &format!("SELECT label({s})")), "NULL");
    }
    // Not a string, not an object, NULL: NULL.
    let h = id(&sql, HOLDER);
    for q in [
        format!("SELECT string_value({h})"),
        "SELECT string_value(4000000000)".to_owned(),
        "SELECT string_value(NULL)".to_owned(),
    ] {
        assert_eq!(one(&sql, &q), "NULL", "{q}");
    }
    // Over a column: one value per row, in order.
    let got = query(
        &sql,
        "SELECT string_value(id) FROM strings WHERE length < 6 ORDER BY id LIMIT 3",
    );
    assert_eq!(got.len(), 3);
    // The text of a label: a string's own, an Integer's value, a thread's name.
    let seven = one(&sql, "SELECT label(address_to_id('0xb0100'))");
    assert_eq!(seven, "7");
    let t = id(&sql, NAMED_THREAD);
    assert_eq!(one(&sql, &format!("SELECT label({t})")), "worker-name");
    assert_eq!(one(&sql, &format!("SELECT label({t}, 3)")), "wor...");
    assert_eq!(one(&sql, &format!("SELECT label({h})")), "NULL");
}

#[test]
fn field_functions_follow_paths() {
    let sql = rich().sql(false);
    let h = id(&sql, HOLDER);
    let map = id(&sql, MAP);
    let cases = [
        (format!("field_value({h}, 'count')"), "-3"),
        (format!("field_value({h}, 'flag')"), "true"),
        (format!("field_value({h}, 'ratio')"), "1.5"),
        (format!("field_value({h}, 'letter')"), "x"),
        (format!("field_long({h}, 'count')"), "-3"),
        (format!("field_long({h}, 'flag')"), "1"),
        (format!("field_long({h}, 'letter')"), "120"),
        (format!("field_long({h}, 'ratio')"), "NULL"),
        (format!("field_value({h}, 'name')"), "NULL"),
        (format!("field_ref({h}, 'count')"), "NULL"),
        (format!("field_ref({h}, 'missing')"), "NULL"),
        (format!("field_ref({h}, 'map')"), &map.to_string()),
        (format!("field_long({h}, 'map.size')"), "2"),
        (format!("field_long({h}, 'list.size')"), "2"),
        (format!("field_long({h}, 'name.value.size')"), "NULL"),
        (format!("string_value(field_ref({h}, 'name'))"), "alpha"),
        (format!("array_length(field_ref({h}, 'map.table'))"), "4"),
        (format!("array_length(field_ref({h}, 'name.value'))"), "5"),
        (format!("array_length({h})"), "NULL"),
        (
            "field_long(address_to_id('0xb0000'), 'count')".to_owned(),
            "1",
        ),
    ];
    let mut got = Vec::new();
    let mut want = Vec::new();
    for (expr, w) in &cases {
        got.push(one(&sql, &format!("SELECT {expr}")));
        want.push((*w).to_owned());
    }
    assert_eq!(got, want, "{cases:?}");
    // A class object's statics: System.props is the Properties object.
    let system = numbers(
        &sql,
        "SELECT id FROM classes WHERE name = 'java.lang.System'",
    )[0];
    assert_eq!(
        one(&sql, &format!("SELECT field_ref({system}, 'props')")),
        id(&sql, 0xB_0000).to_string()
    );
    // Over a column, as a filter.
    let n = numbers(
        &sql,
        "SELECT count(*) FROM instances_of('java.util.ArrayList') \
         WHERE field_long(id, 'size') = 0",
    );
    assert_eq!(n, [1]);
    // MAT's buckets.
    assert_eq!(one(&sql, "SELECT ratio_bucket(0.5, 1, 5)"), "0.6");
    assert_eq!(one(&sql, "SELECT ratio_bucket(0, 5, 5)"), "0.0");
}

#[test]
fn fields_and_elements_list_what_objects_hold() {
    let sql = rich().sql(false);
    let h = id(&sql, HOLDER);
    let got = query(
        &sql,
        &format!("SELECT ord, name, type, object_id IS NULL, value FROM fields({h}) ORDER BY ord"),
    );
    let want = [
        ["0", "count", "int", "true", "-3"],
        ["1", "flag", "boolean", "true", "true"],
        ["2", "ratio", "double", "true", "1.5"],
        ["3", "letter", "char", "true", "x"],
        ["4", "name", "object", "false", "NULL"],
        ["5", "map", "object", "false", "NULL"],
        ["6", "list", "object", "false", "NULL"],
    ];
    assert_eq!(
        got,
        want.iter()
            .map(|r| r.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    // The same as the engine's inspector and as the field functions.
    let refs = query(
        &sql,
        &format!("SELECT name, object_id FROM fields({h}) WHERE type = 'object' ORDER BY ord"),
    );
    for r in &refs {
        assert_eq!(
            one(&sql, &format!("SELECT field_ref({h}, '{}')", r[0])),
            r[1]
        );
    }
    // A class object: its statics.
    let system = numbers(
        &sql,
        "SELECT id FROM classes WHERE name = 'java.lang.System'",
    )[0];
    let got = query(
        &sql,
        &format!("SELECT name, declaring_class_id, object_id FROM fields({system})"),
    );
    assert_eq!(
        got,
        [[
            "props".to_owned(),
            system.to_string(),
            id(&sql, 0xB_0000).to_string()
        ]]
    );
    // Array elements: an object array with nulls, a byte[].
    let table = numbers(&sql, &format!("SELECT field_ref({h}, 'map.table')"))[0];
    let got = query(
        &sql,
        &format!("SELECT index, object_id, value FROM array_elements({table})"),
    );
    let n1 = id(&sql, 0xB_0200).to_string();
    assert_eq!(
        got,
        [
            ["0", "NULL", "NULL"],
            ["1", n1.as_str(), "NULL"],
            ["2", "NULL", "NULL"],
            ["3", "NULL", "NULL"]
        ]
        .map(|r| r.map(str::to_owned))
    );
    let bytes = numbers(&sql, &format!("SELECT field_ref({h}, 'name.value')"))[0];
    let got = query(
        &sql,
        &format!("SELECT value FROM array_elements({bytes}) ORDER BY index"),
    );
    let want: Vec<Vec<String>> = b"alpha".iter().map(|b| vec![b.to_string()]).collect();
    assert_eq!(got, want);
    // A LIMIT is met without reading the rest; an offset too.
    assert_eq!(
        numbers(
            &sql,
            &format!("SELECT index FROM array_elements({bytes}) LIMIT 2")
        ),
        [0, 1]
    );
    let e = err(&sql, &format!("SELECT * FROM array_elements({h})"));
    assert!(e.contains("not an array"), "{e}");
    // Neither an object nor a literal.
    let e = err(&sql, "SELECT * FROM fields(4000000000)");
    assert!(e.contains("fields"), "{e}");
}

#[test]
fn collection_entries_walk_maps_lists_and_errors() {
    let sql = rich().sql(false);
    let map = id(&sql, MAP);
    let got = query(
        &sql,
        &format!(
            "SELECT ord, string_value(key_id), label(value_id) FROM collection_entries({map}) \
             ORDER BY ord"
        ),
    );
    assert_eq!(
        got,
        [["0", "alpha", "7"], ["1", "beta", "NULL"]].map(|r| r.map(str::to_owned))
    );
    let list = id(&sql, LIST);
    let got = query(
        &sql,
        &format!("SELECT key_id, string_value(value_id) FROM collection_entries({list})"),
    );
    assert_eq!(
        got,
        [["NULL", "alpha"], ["NULL", "grün 😀"]].map(|r| r.map(str::to_owned))
    );
    assert_eq!(
        numbers(
            &sql,
            &format!("SELECT count(*) FROM collection_entries({list})")
        ),
        [2]
    );
    let h = id(&sql, HOLDER);
    let e = err(&sql, &format!("SELECT * FROM collection_entries({h})"));
    assert!(e.contains("not a collection"), "{e}");
}

#[test]
fn strings_table_holds_every_readable_string() {
    let graph = rich().sql(false);
    let full = rich().sql(true);
    // 8 reachable strings and 40 unreachable ones.
    assert_eq!(numbers(&graph, "SELECT count(*) FROM strings"), [48]);
    assert_eq!(numbers(&full, "SELECT count(*) FROM strings"), [8]);
    let got = query(
        &full,
        "SELECT value, length, string_value(id, 0) = value FROM strings ORDER BY id",
    );
    let mut want: Vec<Vec<String>> = TEXTS
        .iter()
        .map(|(_, t)| {
            vec![
                (*t).to_owned(),
                t.encode_utf16().count().to_string(),
                "true".to_owned(),
            ]
        })
        .collect();
    want.sort();
    let mut got = got;
    got.sort();
    assert_eq!(got, want);
    // array_id is the backing array.
    let n = numbers(
        &full,
        "SELECT count(*) FROM strings WHERE array_id = field_ref(id, 'value')",
    );
    assert_eq!(n, [8]);
    // strings(n) cuts at n characters, strings(0) not at all.
    assert_eq!(
        numbers(
            &full,
            "SELECT count(*) FROM strings(2) WHERE length(value) = least(length, 2)"
        ),
        [8]
    );
    assert_eq!(
        numbers(
            &full,
            "SELECT count(*) FROM strings(0) WHERE value LIKE 'alph%'"
        ),
        [3]
    );
    let e = err(&full, "SELECT * FROM strings('x')");
    assert!(e.contains("max_chars"), "{e}");
    // A LIMIT stops the scan.
    assert_eq!(query(&graph, "SELECT id FROM strings LIMIT 5").len(), 5);
    // Duplicates: "alpha" three times.
    let got = query(
        &full,
        "SELECT value, length, strings, value_arrays FROM duplicate_strings()",
    );
    assert_eq!(
        got,
        [["alpha", "5", "3", "3"]].map(|r| r.map(str::to_owned))
    );
    // Below 2 counts as 2 (as verne duplicate-strings --min-count).
    let all = numbers(&graph, "SELECT sum(strings) FROM duplicate_strings(1)");
    assert_eq!(all, [3]);
    assert_eq!(query(&graph, "SELECT * FROM duplicate_strings(4)").len(), 0);
    // Texts are cut as asked; a projection without them reads none.
    assert_eq!(
        one(&full, "SELECT value FROM duplicate_strings(2, 3)"),
        "alp"
    );
    assert_eq!(
        one(&full, "SELECT wasted_bytes > 0 FROM duplicate_strings()"),
        "true"
    );
}

#[test]
fn collections_table_has_mats_numbers() {
    let sql = rich().sql(true);
    let map = id(&sql, MAP);
    let got = query(
        &sql,
        &format!(
            "SELECT layout, kind, size, capacity, fill_ratio, collision_ratio, \
             shallow_size = (SELECT shallow_size FROM objects WHERE id = {map}) \
             FROM collections WHERE id = {map}"
        ),
    );
    assert_eq!(
        got,
        [["java.util.HashMap", "map", "2", "4", "0.5", "0.5", "true"]]
            .map(|r| r.map(str::to_owned))
    );
    let list = id(&sql, LIST);
    let got = query(
        &sql,
        &format!("SELECT kind, size, capacity, collision_ratio FROM collections WHERE id = {list}"),
    );
    assert_eq!(
        got,
        [["list", "2", "4", "NULL"]].map(|r| r.map(str::to_owned))
    );
    // System.props is a Properties read as a Hashtable.
    let props = id(&sql, 0xB_0000);
    assert_eq!(
        one(
            &sql,
            &format!("SELECT layout FROM collections WHERE id = {props}")
        ),
        "java.util.Hashtable"
    );
    // Reachable ones only at the full stage, all at the graph stage: 40 Object[1] more.
    let graph = rich().sql(false);
    let (f, g) = (
        numbers(&sql, "SELECT count(*) FROM collections")[0],
        numbers(&graph, "SELECT count(*) FROM collections")[0],
    );
    assert_eq!(g - f, 40, "{f} {g}");
    assert_eq!(
        numbers(
            &graph,
            "SELECT count(*) FROM collections WHERE layout = 'java.lang.Object[]' AND size = 1"
        )[0],
        // The map's table and the properties' table have one entry each.
        40 + 2
    );
    // What collection_entries walks is what size counts.
    for (id, size) in query(&sql, "SELECT id, size FROM collections WHERE kind <> 'map'")
        .iter()
        .map(|r| (r[0].clone(), r[1].clone()))
    {
        let n = numbers(
            &sql,
            &format!("SELECT count(*) FROM collection_entries({id})"),
        )[0];
        assert_eq!(n.to_string(), size, "{id}");
    }
}

#[test]
fn system_properties_and_thread_names() {
    let sql = rich().sql(false);
    assert_eq!(
        query(&sql, "SELECT key, value FROM system_properties"),
        [["java.version", "21"]].map(|r| r.map(str::to_owned))
    );
    let t = id(&sql, NAMED_THREAD);
    let got = query(&sql, "SELECT thread_id, name FROM threads ORDER BY name");
    assert_eq!(
        got.iter().map(|r| r[1].as_str()).collect::<Vec<_>>(),
        ["worker-1", "worker-name"]
    );
    assert!(got.iter().any(|r| r[0] == t.to_string()));
}

#[test]
fn functions_need_the_dump() {
    let sql = rich().sql_with(false, |o| o.dump = None);
    for q in [
        "SELECT string_value(1)",
        "SELECT * FROM fields(1)",
        "SELECT count(*) FROM strings",
        "SELECT count(*) FROM collections",
    ] {
        let e = err(&sql, q);
        assert!(e.contains("without it"), "{q}: {e}");
    }
}

/// Producer threads of `sql` once they have stopped (or 30 s).
fn settled(sql: &verne_sql::Sql) -> usize {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let n = sql.running_producers();
        if n == 0 || Instant::now() > deadline {
            return n;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Counts rows, taking `pause` per batch (a slow reader: the query is still running when a
/// timeout or a drop comes).
struct Slow(usize, Duration);

impl Sink for Slow {
    fn schema(&mut self, _: &verne_sql::arrow::datatypes::SchemaRef) -> Result<(), Error> {
        Ok(())
    }

    fn batch(&mut self, b: &verne_sql::arrow::array::RecordBatch) -> Result<(), Error> {
        self.0 += b.num_rows();
        std::thread::sleep(self.1);
        Ok(())
    }
}

#[test]
fn dropped_and_timed_out_pass_queries_stop() {
    let big = common::indexed_rich(100_000);
    let sql = big.sql_with(false, |o| o.batch_size = 64);
    // 100,000 rows in batches of 64, read 2 ms a batch: 3 s unless stopped.
    let slow = [
        "SELECT value FROM strings",
        "SELECT id, size FROM collections",
        "SELECT value FROM duplicate_strings(2, 0)",
        "SELECT * FROM array_elements(address_to_id('0x30000'))",
    ];
    for q in slow {
        let t0 = Instant::now();
        let mut sink = Slow(0, Duration::from_millis(2));
        let r = sql.run(
            q,
            &Query {
                max_rows: None,
                timeout: Some(Duration::from_millis(200)),
            },
            &mut sink,
        );
        if q.contains("duplicate") {
            // No duplicates in this dump: nothing to read slowly, the pass itself is short.
            assert!(r.is_ok(), "{q}");
        } else {
            let e = r.unwrap_err();
            assert!(matches!(e, Error::Timeout(_)), "{q}: {e}");
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "{q}: {:?}",
                t0.elapsed()
            );
        }
        assert_eq!(settled(&sql), 0, "{q}: its producer still runs");
        // Dropping the stream stops the producer.
        let stream = sql.stream(q);
        std::thread::sleep(Duration::from_millis(20));
        drop(stream);
        assert_eq!(
            settled(&sql),
            0,
            "{q}: its producer still runs after a drop"
        );
    }
    // A LIMIT ends the producer before it reads everything.
    let b0 = sql.scan_batches();
    assert_eq!(query(&sql, "SELECT id FROM strings LIMIT 10").len(), 10);
    assert_eq!(settled(&sql), 0);
    assert!(
        sql.scan_batches() - b0 < 100_000 / 64,
        "the limit read everything"
    );
}

//! The same dump through two sessions, one over its stored index and one over its in-memory
//! index ([`Sql::open_memory`]): every table, every function and every example query gives the
//! same schema and the same rows.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::sync::Arc;

use verne_engine::Session;
use verne_index::IndexOptions;
use verne_sql::arrow::array::RecordBatch;
use verne_sql::arrow::datatypes::SchemaRef;
use verne_sql::{Error, Options, Query, Sink, Sql};

/// Columns whose values legitimately differ between the two sessions.
/// `summary.dump_path`: the stored index records the path it was built from; an in-memory
/// index knows none unless its owner gives one ([`verne_sql::SessionOwner::dump_path`]).
const DIFFERS: &[&str] = &["dump_path"];

struct Both {
    stored: Sql,
    memory: Sql,
    /// The in-memory session, kept to check that the SQL session shares it.
    session: Arc<Session>,
}

fn both(ix: &common::Indexed) -> Both {
    let stored = ix.sql(true);
    let src = Arc::clone(&ix.src);
    let scan = verne_index::scan(&*src).unwrap();
    let index =
        verne_index::build_index(&*src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
    let session = Arc::new(Session::in_memory(index, scan, src).unwrap());
    // No `dump` given: the session's own dump is read.
    let opts = Options::new(ix.tmp.path().join("scratch-memory"));
    let memory = Sql::open_memory(Arc::clone(&session) as _, &opts).unwrap();
    Both {
        stored,
        memory,
        session,
    }
}

/// A result as text: its columns (name and type) and its rows, sorted, with the columns of
/// [`DIFFERS`] left out; or the error.
type Result = std::result::Result<(Vec<String>, Vec<Vec<String>>), String>;

fn result(sql: &Sql, q: &str) -> Result {
    struct Keep(Option<SchemaRef>, Vec<RecordBatch>);
    impl Sink for Keep {
        fn schema(&mut self, s: &SchemaRef) -> std::result::Result<(), Error> {
            self.0 = Some(Arc::clone(s));
            Ok(())
        }
        fn batch(&mut self, b: &RecordBatch) -> std::result::Result<(), Error> {
            self.1.push(b.clone());
            Ok(())
        }
    }
    let mut k = Keep(None, Vec::new());
    sql.run(q, &Query::default(), &mut k)
        .map_err(|e| format!("{}: {e}", e.kind()))?;
    let schema = k.0.ok_or("no schema")?;
    let keep: Vec<bool> = schema
        .fields()
        .iter()
        .map(|f| !DIFFERS.contains(&f.name().as_str()))
        .collect();
    let cols = schema
        .fields()
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(f, _)| format!("{} {} {}", f.name(), f.data_type(), f.is_nullable()))
        .collect();
    let mut rows: Vec<Vec<String>> = common::rows(&k.1)
        .into_iter()
        .map(|r| {
            r.into_iter()
                .zip(&keep)
                .filter(|(_, k)| **k)
                .map(|(c, _)| c)
                .collect()
        })
        .collect();
    rows.sort();
    Ok((cols, rows))
}

impl Both {
    /// Runs `q` both ways and requires the same result; returns its row count.
    fn same(&self, q: &str) -> usize {
        let a = result(&self.stored, q);
        let b = result(&self.memory, q);
        assert_eq!(a, b, "{q}");
        a.map_or(0, |(_, r)| r.len())
    }

    fn id(&self, address: u64) -> u64 {
        common::numbers(
            &self.stored,
            &format!("SELECT address_to_id('{address:#x}')"),
        )[0]
    }
}

#[test]
fn every_table_is_the_same_in_memory() {
    let ix = common::indexed_rich(40);
    let b = both(&ix);
    for t in verne_sql::schema::TABLES {
        let n = b.same(&format!("SELECT * FROM {}", t.name));
        assert!(
            n > 0 || t.name == "unreachable_classes",
            "{} is empty",
            t.name
        );
    }
    assert!(
        Arc::strong_count(&b.session) > 1,
        "the SQL session shares the index"
    );
}

#[test]
#[allow(clippy::too_many_lines)] // one call per function
fn every_function_is_the_same_in_memory() {
    let ix = common::indexed_rich(40);
    let b = both(&ix);
    let n = b.id(common::node(2));
    let head = b.id(common::node(0));
    let holder = b.id(common::HOLDER);
    let map = b.id(common::MAP);
    let array = b.id(common::ARRAY);
    let thread = b.id(common::THREAD);
    let calls: &[(&str, String)] = &[
        ("referents", format!("SELECT * FROM referents({n})")),
        ("referrers", format!("SELECT * FROM referrers({n})")),
        ("dominated", format!("SELECT * FROM dominated({head})")),
        (
            "dominator_children",
            format!("SELECT * FROM dominator_children({head})"),
        ),
        ("path_to_root", format!("SELECT * FROM path_to_root({n})")),
        (
            "instances_of",
            "SELECT * FROM instances_of('com.example.Node')".to_owned(),
        ),
        (
            "instances_of",
            "SELECT * FROM instances_of('java.lang.Object', true)".to_owned(),
        ),
        (
            "class_name",
            "SELECT id, class_name(class_id) FROM all_objects".to_owned(),
        ),
        (
            "object_class",
            "SELECT id, object_class(id) FROM all_objects".to_owned(),
        ),
        (
            "address_to_id",
            "SELECT address_to_id(address) FROM all_objects".to_owned(),
        ),
        (
            "address_to_id",
            format!("SELECT address_to_id('{:#x}')", common::THREAD),
        ),
        (
            "id_to_address",
            "SELECT id, id_to_address(id) FROM all_objects".to_owned(),
        ),
        (
            "hex_address",
            "SELECT hex_address(address) FROM all_objects".to_owned(),
        ),
        (
            "human_bytes",
            "SELECT human_bytes(retained_size) FROM objects".to_owned(),
        ),
        ("fields", format!("SELECT * FROM fields({holder})")),
        ("fields", format!("SELECT * FROM fields({thread})")),
        (
            "array_elements",
            format!("SELECT * FROM array_elements({array})"),
        ),
        (
            "collection_entries",
            format!("SELECT * FROM collection_entries({map})"),
        ),
        (
            "duplicate_strings",
            "SELECT * FROM duplicate_strings()".to_owned(),
        ),
        (
            "duplicate_strings",
            "SELECT * FROM duplicate_strings(1, 3)".to_owned(),
        ),
        ("strings", "SELECT * FROM strings(4)".to_owned()),
        (
            "string_value",
            "SELECT id, string_value(id), string_value(id, 2) FROM all_objects".to_owned(),
        ),
        (
            "label",
            "SELECT id, label(id), label(id, 5) FROM all_objects".to_owned(),
        ),
        (
            "field_ref",
            "SELECT id, field_ref(id, 'next') FROM all_objects".to_owned(),
        ),
        (
            "field_value",
            "SELECT id, field_value(id, 'next'), field_value(id, 'name') FROM all_objects"
                .to_owned(),
        ),
        (
            "field_long",
            "SELECT id, field_long(id, 'next') FROM all_objects".to_owned(),
        ),
        (
            "array_length",
            "SELECT id, array_length(id) FROM all_objects".to_owned(),
        ),
        (
            "ratio_bucket",
            "SELECT ratio_bucket(retained_size / 1000.0, 1.0, 4) FROM objects".to_owned(),
        ),
    ];
    for f in verne_sql::schema::FUNCTIONS {
        assert!(
            calls.iter().any(|(name, _)| *name == f.name),
            "no call of {} here",
            f.name
        );
    }
    for (name, q) in calls {
        assert!(b.same(q) > 0, "{name}: {q} gives no rows");
    }
}

#[test]
fn every_example_is_the_same_in_memory() {
    let ix = common::indexed_rich(40);
    let b = both(&ix);
    let thread = b.id(common::THREAD);
    for e in verne_sql::schema::EXAMPLES {
        // The examples use id 1234 and an address; this dump has others (as in `sql.rs`).
        let q = e
            .sql
            .replace("thread_id = 1234", &format!("thread_id = {thread}"))
            .replace(
                "collection_entries(1234)",
                &format!("collection_entries({})", b.id(common::MAP)),
            )
            .replace("fields(1234)", &format!("fields({})", b.id(common::HOLDER)))
            .replace("1234", &b.id(common::node(2)).to_string())
            .replace("0x7ff0012a8", &format!("{:#x}", common::THREAD));
        b.same(&q);
    }
}

#[test]
fn a_stored_session_is_refused() {
    let ix = common::indexed(20);
    let stored = verne_index::disk::StoredIndex::open(&ix.full).unwrap();
    let session = Session::stored(stored, Arc::clone(&ix.src) as _).unwrap();
    let opts = Options::new(ix.tmp.path().join("scratch-refused"));
    let e = Sql::open_memory(Arc::new(session), &opts).unwrap_err();
    assert!(matches!(e, Error::NotInMemory), "{e}");
}

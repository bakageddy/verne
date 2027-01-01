//! The collection queries on the collections fixture (`target/fixtures/collections-*.hprof`,
//! from `just fixtures --scenarios=collections`): every structure's size, capacity, occupied
//! table slots and members equal `expected.json`'s, which the JVM that built them wrote by
//! reflection.
//!
//! Ignored by default (the dumps are generated):
//! `cargo test -p verne-engine --release --test collection_fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::cast_possible_wrap
)]

use std::path::PathBuf;

use serde_json::Value as Json;
use verne_engine::{
    Body, CollectionScope, ContentItem, DumpReader, Labeler, Objects, Pattern, StringsIn,
    collection_contents, collections_by_size, duplicate_strings, find_strings, jvm_info,
    system_properties,
};
use verne_hprof::{BasicType, Value};
use verne_index::{IndexOptions, build_index, scan};
use verne_store::FileSource;

const VARIANTS: [&str; 2] = ["g1", "nocoops"];

fn fixture_dir() -> PathBuf {
    std::env::var_os("VERNE_FIXTURES").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures"),
        PathBuf::from,
    )
}

/// What `expected.json` writes for a member: its text for strings, `{class, id}` for
/// `Colliding` keys, null for null.
fn member(objects: &Objects<'_, '_>, item: &ContentItem<'_>) -> Json {
    let Some(b) = &item.object else {
        return Json::Null;
    };
    if let Some(s) = &b.string {
        return Json::String(s.text.clone());
    }
    let mut buf = Vec::new();
    let o = objects.read(b.id, 0, &mut buf).unwrap();
    let Body::Instance(fields) = o.body else {
        panic!("member {} is no instance", b.class);
    };
    let id = fields
        .filter(|f| f.name == b"id")
        .find_map(|f| match f.value {
            Value::Int(i) => Some(i),
            _ => None,
        });
    match id {
        Some(id) => serde_json::json!({"class": b.class, "id": id}),
        None => Json::String(format!("<{}>", b.class)),
    }
}

fn sorted(mut v: Vec<Json>) -> Vec<Json> {
    v.sort_by_key(std::string::ToString::to_string);
    v
}

fn check_variant(variant: &str) -> Option<usize> {
    let dir = fixture_dir();
    let path = dir.join(format!("collections-{variant}.hprof"));
    if !path.exists() {
        return None;
    }
    let expected: Json = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("collections-{variant}.expected.json"))).unwrap(),
    )
    .unwrap();
    let src = FileSource::open(&path).unwrap();
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let view = hi.view(&s.strings).unwrap();
    let reader = DumpReader::new(&view, &src);
    let objects = Objects::new(&view, &reader);

    // The structures: the elements of `collfixture.Roots.ALL`.
    let roots = view.classes.by_name("collfixture.Roots").next().unwrap();
    let all = view
        .classes
        .get(roots)
        .unwrap()
        .statics
        .iter()
        .find(|st| st.ty == BasicType::Object && view.strings.get(st.name_id) == Some(b"ALL"))
        .unwrap()
        .value;
    let mut slots = Vec::new();
    objects
        .for_each_element(objects.id_at(all).unwrap(), 0, |_, a| {
            slots.push(a);
            true
        })
        .unwrap();
    let mut checks = 0;
    let mut counted = 0;
    // Labels: the text the program printed, in MAT's form for stack frames
    // (`class.method() (file:line)`; a native frame without a file shows no line).
    let mut labels = Labeler::new(&objects);
    for st in expected["structures"].as_array().unwrap() {
        if st["kind"] != "label" {
            continue;
        }
        let slot = st["slot"].as_u64().unwrap() as usize;
        let mut want = st["text"].as_str().unwrap().to_owned();
        if st["class"] == "java.lang.StackTraceElement" {
            let (method, rest) = want.split_once('(').unwrap();
            let rest = rest.trim_end_matches(')');
            want = if rest == "Native Method" {
                format!("{method}()")
            } else {
                format!("{method}() ({rest})")
            };
        }
        let id = objects.id_at(slots[slot]).unwrap();
        assert_eq!(
            labels.label(id).unwrap(),
            Some(want),
            "{variant}: label of {}",
            st["class"]
        );
        checks += 1;
    }
    for st in expected["structures"].as_array().unwrap() {
        let kind = st["kind"].as_str().unwrap();
        if kind != "collection" && kind != "map" {
            continue;
        }
        let name = st["name"].as_str().unwrap();
        let slot = st["slot"].as_u64().unwrap() as usize;
        let id = objects.id_at(slots[slot]).unwrap();
        let c = collection_contents(&objects, id, 0, 100_000, 1000)
            .unwrap()
            .unwrap_or_else(|e| panic!("{variant} {name}: {e:?}"));
        let size = st["size"].as_i64().unwrap();
        // `size()` of a ConcurrentHashMap whose count is partly in counter cells.
        if st["counter_cells"] == true {
            counted += 1;
        }
        assert_eq!(c.size, Some(size), "{variant} {name}: size");
        assert_eq!(c.members.len() as i64, size, "{variant} {name}: members");
        checks += 2;
        let class = c.collection.class;
        if let Some(len) = st["backing_length"].as_i64() {
            // MAT counts an identity map's capacity in pairs of slots.
            let pairs = class == "java.util.IdentityHashMap"
                || class == "java.util.ImmutableCollections$MapN";
            let cap = c.capacity.map(|x| if pairs { 2 * x } else { x });
            // Sets over a map report the map's table.
            assert_eq!(cap, Some(len), "{variant} {name}: capacity");
            checks += 1;
        }
        if let Some(used) = st["buckets_used"].as_i64()
            && size > 0
            && !class.contains("Identity")
            && !class.contains("ImmutableCollections")
        {
            let want = (size - used) as f64 / size as f64;
            assert_eq!(
                c.collision_ratio,
                Some(want),
                "{variant} {name}: collisions"
            );
            checks += 1;
        }
        let ordered = st["ordered"].as_bool().unwrap();
        let got: Vec<Json> = c
            .members
            .iter()
            .map(|m| match &m.key {
                Some(k) => Json::Array(vec![member(&objects, k), member(&objects, &m.value)]),
                None => member(&objects, &m.value),
            })
            .collect();
        let want_key = if kind == "map" { "entries" } else { "elements" };
        // expected.json lists the members of the small ones only.
        let want: Vec<Json> = st[want_key].as_array().cloned().unwrap_or_default();
        if want.len() as i64 == size {
            if ordered {
                assert_eq!(got, want, "{variant} {name}: members in order");
            } else {
                assert_eq!(sorted(got), sorted(want), "{variant} {name}: members");
            }
            checks += 1;
        }
    }
    // System properties and the JVM's arguments, as the program saw them.
    let props = system_properties(&objects).unwrap().unwrap();
    let all = expected["system_properties"]["all"].as_object().unwrap();
    let got: std::collections::BTreeMap<&str, &str> = props
        .entries
        .iter()
        .filter_map(|e| Some((e.key.as_deref()?, e.value.as_deref()?)))
        .collect();
    for (k, v) in all {
        assert_eq!(
            got.get(k.as_str()).copied(),
            v.as_str(),
            "{variant}: property {k}"
        );
    }
    assert_eq!(props.entries.len(), all.len(), "{variant}: properties");
    let jvm = jvm_info(&objects).unwrap();
    assert_eq!(
        jvm.java_version.as_deref(),
        expected["jvm"]["java_version"].as_str()
    );
    let args: Vec<&str> = expected["jvm"]["input_arguments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    // JDK 21 does not keep them (`VMManagementImpl.vmArgs` stays null); older JDKs do.
    if let Some(a) = &jvm.arguments {
        assert_eq!(a, &args, "{variant}: arguments");
    }
    assert!(
        jvm.command
            .as_deref()
            .is_some_and(|c| c.starts_with("collfixture.Main"))
    );
    checks += 2;

    // Duplicate strings: each group of equal texts is found, with its arrays (the program's
    // string literal may add one string and one array).
    let dups = duplicate_strings(&objects, StringsIn::Heap, 2, 1_000_000, 1000, 4).unwrap();
    for st in expected["structures"].as_array().unwrap() {
        if st["kind"] != "strings" || st["same_text"] != true {
            continue;
        }
        let text = st["text"].as_str().unwrap();
        let n = st["length"].as_u64().unwrap();
        let arrays = st["distinct_value_arrays"].as_u64().unwrap();
        let row = dups
            .rows
            .iter()
            .find(|r| r.text == text)
            .unwrap_or_else(|| panic!("{variant}: no duplicate group for {text}"));
        assert!(
            (n..=n + 1).contains(&row.strings),
            "{variant} {text}: {row:?}"
        );
        assert!(
            (arrays..=arrays + 1).contains(&row.value_arrays),
            "{variant} {text}: {row:?}"
        );
        assert!(row.complete);
        checks += 1;
    }
    let p = Pattern::whole("verne-find-[0-9]+").unwrap();
    let found = find_strings(&objects, StringsIn::Heap, &p, 0, 100, 100, 4).unwrap();
    assert_eq!(found.matches, 12, "{variant}: find-strings");
    checks += 1;

    // The whole-heap query sees every structure at its size.
    let by_size = collections_by_size(&objects, CollectionScope::Heap, 4).unwrap();
    assert!(by_size.counts.collections > 100);
    assert_eq!(by_size.counts.unknown_layout, 0);
    println!("{variant}: {counted} ConcurrentHashMaps with counter cells");
    Some(checks)
}

#[test]
#[ignore = "needs the generated fixture dumps (just fixtures)"]
fn collections_match_the_fixtures() {
    let mut any = false;
    for v in VARIANTS {
        if let Some(n) = check_variant(v) {
            println!("{v}: {n} checks");
            any = true;
        }
    }
    assert!(any, "no collections fixture in {}", fixture_dir().display());
}

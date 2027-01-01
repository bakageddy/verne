//! The set queries and listings on the fixture dumps (`target/fixtures/graph-*.hprof`, from
//! `just fixtures`): histogram groupings add up to the heap, retained sets of the fixture's
//! shared and diamond shapes have the sizes `expected.json` implies, and the listings agree
//! with what the index stores.
//!
//! Ignored by default (the dumps are generated):
//! `cargo test -p verne-engine --release --test set_fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::cast_possible_truncation
)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value as Json;
use verne_engine::{
    Body, DumpReader, HistogramGrouping, HistogramOptions, HistogramScope, ObjectSet, Objects,
    class_loaders, duplicate_classes, gc_roots, histogram, retained_set_of, root_objects,
};
use verne_hprof::Value;
use verne_index::{HeapView, IndexOptions, build_index, scan};
use verne_store::FileSource;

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

/// The `int id` field of a fixture object.
fn fixture_id(objects: &Objects<'_, '_>, id: u32) -> Option<i64> {
    let mut buf = Vec::new();
    let o = objects.read(id, 0, &mut buf).ok()?;
    let Body::Instance(fields) = o.body else {
        return None;
    };
    fields
        .filter(|f| f.name == b"id")
        .find_map(|f| match f.value {
            Value::Int(i) => Some(i64::from(i)),
            _ => None,
        })
}

/// The objects of `class` by their fixture id.
fn by_fixture_id(view: &HeapView<'_>, objects: &Objects<'_, '_>, class: &str) -> Vec<(i64, u32)> {
    let c = view.classes.by_name(class).next().unwrap();
    let set = ObjectSet::instances_of(view, &[c], false);
    set.iter()
        .filter_map(|id| fixture_id(objects, id).map(|f| (f, id)))
        .collect()
}

/// Objects and shallow bytes in a histogram.
fn sums(h: &verne_engine::Histogram<'_>) -> (u64, u64) {
    (
        h.rows.iter().map(|r| r.objects).sum(),
        h.rows.iter().map(|r| r.shallow_bytes).sum(),
    )
}

fn check_variant(variant: &str) -> Option<usize> {
    let dir = fixture_dir();
    let path = dir.join(format!("graph-{variant}.hprof"));
    if !path.exists() {
        return None;
    }
    let expected: Json = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("graph-{variant}.expected.json"))).unwrap(),
    )
    .unwrap();
    let src = FileSource::open(&path).unwrap();
    let s = scan(&src).unwrap();
    let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
    let view = hi.view(&s.strings).unwrap();
    let reader = DumpReader::new(&view, &src);
    let objects = Objects::new(&view, &reader);
    let full = view.full.as_ref().unwrap();
    let mut checks = 0usize;

    // Histogram groupings add up to the reachable heap.
    let heap = histogram(&view, HistogramScope::Heap, &HistogramOptions::default()).unwrap();
    assert_eq!(sums(&heap), (heap.objects, heap.shallow_bytes), "{variant}");
    assert_eq!(heap.shallow_bytes, full.reachable_bytes, "{variant}");
    for g in [HistogramGrouping::ClassLoader, HistogramGrouping::Package] {
        let opts = HistogramOptions {
            grouping: g,
            retained: true,
            ..HistogramOptions::default()
        };
        let h = histogram(&view, HistogramScope::Heap, &opts).unwrap();
        assert_eq!(
            sums(&h),
            (heap.objects, heap.shallow_bytes),
            "{variant} {g:?}"
        );
        // Groups nest in the dominator tree, so only each one is bounded by the heap.
        assert!(
            h.rows
                .iter()
                .all(|r| r.retained_bytes.unwrap() <= full.reachable_bytes),
            "{variant} {g:?}"
        );
        checks += 2;
    }
    // Rows for the fixture's two loaders.
    let loaders = histogram(
        &view,
        HistogramScope::Heap,
        &HistogramOptions {
            grouping: HistogramGrouping::ClassLoader,
            ..HistogramOptions::default()
        },
    )
    .unwrap();
    for key in ["plugin", "app"] {
        let want = expected["loaders"][key]["class"].as_str().unwrap();
        assert!(
            loaders
                .rows
                .iter()
                .any(|r| r.label == want && r.key_id.is_some()),
            "{variant}: no {want} row"
        );
        checks += 1;
    }
    let sup = histogram(
        &view,
        HistogramScope::Heap,
        &HistogramOptions {
            grouping: HistogramGrouping::Superclass,
            ..HistogramOptions::default()
        },
    )
    .unwrap();
    let object = sup
        .rows
        .iter()
        .find(|r| r.label == "java.lang.Object")
        .unwrap();
    assert_eq!(object.objects, heap.objects, "{variant}");
    checks += 1;

    // Retained sets of the fixture shapes.
    let nodes = by_fixture_id(&view, &objects, "fixture.DomNode");
    let node = |f: i64| nodes.iter().find(|n| n.0 == f).unwrap().1;
    for (members, retains) in [
        // Two holders of one shared object: together they retain it too.
        (&[103, 104][..], &[103, 104, 105][..]),
        // The diamond's two sides retain the bottom and its tail.
        (&[202, 203], &[202, 203, 204, 205]),
        (&[101], &[101, 102, 103, 104, 105]),
    ] {
        let set = ObjectSet::from_ids(view.objects, members.iter().map(|&f| node(f))).unwrap();
        let r = retained_set_of(&view, &set).unwrap();
        let got: BTreeSet<u32> = r.objects.iter().collect();
        let want: BTreeSet<u32> = retains.iter().map(|&f| node(f)).collect();
        assert_eq!(got, want, "{variant} {members:?}");
        let bytes: u64 = want.iter().map(|&i| view.shallow_of(i).unwrap()).sum();
        assert_eq!(r.bytes, bytes, "{variant} {members:?}");
        assert!(r.lower_bound_bytes <= r.bytes);
        checks += 1;
    }
    // Every instance of a class: at least the class's stored lower bound.
    for class in [
        "fixture.DNode",
        "java.lang.String",
        "java.util.HashMap$Node",
    ] {
        let c = view.classes.by_name(class).next().unwrap();
        let set = ObjectSet::instances_of(&view, &[c], true);
        let r = retained_set_of(&view, &set).unwrap();
        assert_eq!(
            r.lower_bound_bytes, full.class_retained[c as usize],
            "{variant} {class}"
        );
        assert!(r.bytes >= r.lower_bound_bytes, "{variant} {class}");
        assert!(
            set.iter().all(|m| r.objects.contains(m)),
            "{variant} {class}"
        );
        checks += 1;
    }
    // Roots by kind against the index's records.
    let roots = gc_roots(&view);
    let records = (view.roots.entries.len() + view.roots.thread_locals.len()) as u64;
    assert_eq!(roots.records, records, "{variant}");
    assert_eq!(
        roots.kinds.iter().map(|k| k.records).sum::<u64>(),
        records,
        "{variant}"
    );
    for k in &roots.kinds {
        assert_eq!(
            k.classes.iter().map(|c| c.objects).sum::<u64>(),
            k.objects,
            "{variant}"
        );
        assert_eq!(
            root_objects(&view, k.kind).unwrap().len(),
            k.objects,
            "{variant}"
        );
    }
    // The fixture's worker threads hold locals in Java frames.
    let frames = roots.kinds.iter().find(|k| k.kind == "java_frame").unwrap();
    assert!(
        frames.classes.iter().any(|c| c.class == "fixture.Local"),
        "{variant}"
    );
    checks += 3;

    // Loaders: the fixture's two, the plugin one named and with its parent; every class
    // defined once; fixture.DupName defined by both.
    let loaders = class_loaders(&objects).unwrap();
    let defined: u64 = loaders.iter().map(|l| l.classes).sum();
    assert_eq!(defined, view.classes.len() as u64, "{variant}");
    let plugin_class = expected["loaders"]["plugin"]["class"].as_str().unwrap();
    let plugin_name = expected["loaders"]["plugin"]["name"].as_str().unwrap();
    let plugin = loaders
        .iter()
        .find(|l| l.name.as_deref() == Some(plugin_name))
        .unwrap_or_else(|| panic!("{variant}: no loader named {plugin_name}"));
    assert_eq!(plugin.loader.class, plugin_class, "{variant}");
    assert!(plugin.parent.is_some(), "{variant}");
    assert!(
        plugin.classes >= 2,
        "{variant}: PluginObject and its DupName"
    );
    let app_class = expected["loaders"]["app"]["class"].as_str().unwrap();
    let dups = duplicate_classes(&view);
    let dup = dups.iter().find(|d| d.name == "fixture.DupName").unwrap();
    let mut loader_classes: Vec<&str> = dup.definitions.iter().map(|x| x.loader_class).collect();
    loader_classes.sort_unstable();
    let mut want = vec![app_class, plugin_class];
    want.sort_unstable();
    assert_eq!(loader_classes, want, "{variant}");
    assert!(
        dup.definitions.iter().all(|x| x.instances == 1),
        "{variant}"
    );
    checks += 2;
    Some(checks)
}

#[test]
#[ignore = "needs the fixture dumps: just fixtures"]
fn set_queries_match_the_fixtures() {
    let mut ran = 0;
    for v in VARIANTS {
        match check_variant(v) {
            Some(n) => {
                println!("{v}: {n} checks");
                ran += 1;
            }
            None => println!("{v}: no dump"),
        }
    }
    assert!(ran > 0, "no fixture dumps in {}", fixture_dir().display());
}

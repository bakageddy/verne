//! Two dumps compared on the fixture dumps (`target/fixtures/graph-*.hprof`, from `just
//! fixtures`): each dump against itself is all zeros; every collector variant agrees with g1 on
//! the fixture's own classes, with the counts `expected.json` lists; and the generated pair
//! (`just fixtures --out=target/fixtures-pair --variants=g1,g1-grow`, 5,000 more list items in
//! the newer dump) shows exactly that difference.
//!
//! Ignored by default (the dumps are generated):
//! `cargo test -p verne-engine --release --test compare_fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory of the variants, `VERNE_FIXTURE_PAIR` that of the
//! pair (default `target/fixtures-pair`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

use std::path::{Path, PathBuf};

use serde_json::Value as Json;
use verne_engine::{
    ComparisonOptions, DiffOptions, DomDiffOptions, DumpReader, HeapView, HistogramDiff,
    HistogramGrouping, Objects, ThreadNames, compare_suspects, dominator_diff, histogram_diff,
    thread_diff, thread_name, thread_objects,
};
use verne_index::{HeapIndex, IndexOptions, Scan, build_index, scan};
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

fn pair_dir() -> PathBuf {
    std::env::var_os("VERNE_FIXTURE_PAIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures-pair"),
        PathBuf::from,
    )
}

struct Dump {
    src: FileSource,
    scan: Scan,
    index: HeapIndex,
    expected: Json,
}

fn load(dir: &Path, variant: &str) -> Option<Dump> {
    let path = dir.join(format!("graph-{variant}.hprof"));
    if !path.exists() {
        return None;
    }
    let expected = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("graph-{variant}.expected.json"))).unwrap(),
    )
    .unwrap();
    let src = FileSource::open(&path).unwrap();
    let scan = scan(&src).unwrap();
    let index = build_index(&src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
    Some(Dump {
        src,
        scan,
        index,
        expected,
    })
}

fn names(d: &Dump) -> ThreadNames {
    let v = d.index.view(&d.scan.strings).unwrap();
    let reader = DumpReader::new(&v, &d.src);
    let objects = Objects::new(&v, &reader);
    let heap = HeapView::from_view(&v).unwrap();
    ThreadNames::resolve(&thread_objects(&heap), |t| thread_name(&objects, t)).unwrap()
}

fn by_class<'v>(
    b: &verne_index::HeapView<'v>,
    c: &verne_index::HeapView<'v>,
    all: bool,
) -> HistogramDiff<'v> {
    histogram_diff(
        b,
        c,
        &DiffOptions {
            retained: true,
            changed_only: !all,
            ..DiffOptions::default()
        },
    )
    .unwrap()
}

#[test]
#[ignore = "needs the fixture dumps (just fixtures)"]
fn each_fixture_against_itself_is_all_zeros() {
    let mut seen = 0;
    for variant in VARIANTS {
        let Some(d) = load(&fixture_dir(), variant) else {
            continue;
        };
        seen += 1;
        let v = d.index.view(&d.scan.strings).unwrap();
        for grouping in [
            HistogramGrouping::Class,
            HistogramGrouping::Superclass,
            HistogramGrouping::ClassLoader,
            HistogramGrouping::Package,
        ] {
            let h = histogram_diff(
                &v,
                &v,
                &DiffOptions {
                    grouping,
                    retained: true,
                    ..DiffOptions::default()
                },
            )
            .unwrap();
            assert_ne!(h.rows.len(), 0, "{variant} {grouping:?}");
            assert!(
                h.rows.iter().all(|r| r.objects_delta == 0
                    && r.shallow_delta == 0
                    && r.retained_delta.unwrap_or(0) == 0),
                "{variant} {grouping:?}"
            );
        }
        let heap = HeapView::from_view(&v).unwrap();
        let t = dominator_diff(
            &heap,
            &heap,
            &DomDiffOptions {
                depth: 3,
                limit: 50,
            },
        );
        assert!(
            t.nodes
                .iter()
                .all(|n| n.retained_delta == 0 && n.objects_delta == 0)
        );
        let n = names(&d);
        let th = thread_diff(&heap, &n, &heap, &n);
        assert_eq!((th.new, th.gone), (0, 0), "{variant}");
        assert!(th.rows.iter().all(|r| r.retained_delta == 0));
        let s = compare_suspects(
            &v,
            &v,
            &heap,
            &heap,
            &ComparisonOptions {
                threshold_percent: 0.0,
                ..ComparisonOptions::default()
            },
        )
        .unwrap();
        assert!(s.classes.is_empty() && s.dominators.is_empty(), "{variant}");
        println!("{variant}: against itself, all zeros");
    }
    assert!(seen > 0, "no fixture dumps in {}", fixture_dir().display());
}

#[test]
#[ignore = "needs the fixture dumps (just fixtures)"]
fn collector_variants_agree_on_the_fixture_classes() {
    let dir = fixture_dir();
    let Some(base) = load(&dir, "g1") else {
        panic!("no graph-g1.hprof in {}", dir.display());
    };
    let bn = names(&base);
    for variant in VARIANTS.iter().skip(1) {
        let Some(d) = load(&dir, variant) else {
            continue;
        };
        // The views of both dumps share one lifetime: a fresh one of the baseline per variant.
        let bv = base.index.view(&base.scan.strings).unwrap();
        let cv = d.index.view(&d.scan.strings).unwrap();
        let h = by_class(&bv, &cv, true);
        let expected = d.expected["classes"].as_object().unwrap();
        // Epsilon's dump is not live: it keeps garbage, but the full stage counts reachable
        // objects only, as the expectation does.
        let base_expected = base.expected["classes"].as_object().unwrap();
        for (name, e) in expected {
            let want = e["reachable_instances"].as_u64().unwrap();
            // Collectors that clear soft references before a live dump differ from g1 there;
            // the expectation of each dump says by how much.
            let want_base = base_expected[name]["reachable_instances"].as_u64().unwrap();
            let classes = e["classes"].as_u64().unwrap();
            let Some(r) = h.rows.iter().find(|r| r.label == name.as_str()) else {
                assert_eq!((want, want_base), (0, 0), "{variant} {name}: no row");
                continue;
            };
            let side = |s: Option<verne_engine::DiffSide>| {
                s.map_or((0, 0), |s| (s.objects, u64::from(s.definitions)))
            };
            let (b, c) = (side(r.baseline), side(r.current));
            assert_eq!((b.0, c.0), (want_base, want), "{variant} {name}");
            assert_eq!(
                r.objects_delta,
                i64::try_from(want).unwrap() - i64::try_from(want_base).unwrap(),
                "{variant} {name}"
            );
            assert_eq!(c.1, classes, "{variant} {name}");
        }
        // Threads by name: the fixture's workers are in both.
        let heap_b = HeapView::from_view(&bv).unwrap();
        let heap_c = HeapView::from_view(&cv).unwrap();
        let cn = names(&d);
        let th = thread_diff(&heap_b, &bn, &heap_c, &cn);
        for t in d.expected["threads"].as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            let row = th.rows.iter().find(|r| r.name == Some(name)).unwrap();
            assert_eq!(
                row.presence,
                verne_engine::Presence::Both,
                "{variant} {name}"
            );
        }
        println!(
            "{variant}: {} fixture classes agree with g1; {} thread names matched",
            expected.len(),
            th.matched
        );
    }
}

#[test]
#[ignore = "needs the generated pair (just fixtures --out=target/fixtures-pair --variants=g1,g1-grow)"]
fn the_generated_pair_shows_the_known_growth() {
    let dir = pair_dir();
    let (Some(base), Some(cur)) = (load(&dir, "g1"), load(&dir, "g1-grow")) else {
        panic!("no generated pair in {}", dir.display());
    };
    let bv = base.index.view(&base.scan.strings).unwrap();
    let cv = cur.index.view(&cur.scan.strings).unwrap();
    let h = by_class(&bv, &cv, false);
    let fixture: Vec<_> = h
        .rows
        .iter()
        .filter(|r| r.label.starts_with("fixture."))
        .collect();
    assert_eq!(fixture.len(), 1, "{fixture:?}");
    assert_eq!(fixture[0].label, "fixture.Item");
    assert_eq!(fixture[0].objects_delta, 5000);
    let node = h
        .rows
        .iter()
        .find(|r| r.label == "java.util.LinkedList$Node")
        .unwrap();
    assert_eq!(node.objects_delta, 5000);
    // Each item holds a byte[64]: those 5,000 arrays are in the byte[] row.
    let bytes = h.rows.iter().find(|r| r.label == "byte[]").unwrap();
    assert!(bytes.objects_delta >= 5000, "{bytes:?}");

    let (bh, ch) = (
        HeapView::from_view(&bv).unwrap(),
        HeapView::from_view(&cv).unwrap(),
    );
    let s = compare_suspects(
        &bv,
        &cv,
        &bh,
        &ch,
        &ComparisonOptions {
            threshold_percent: 2.0,
            ..ComparisonOptions::default()
        },
    )
    .unwrap();
    let g = &s.dominators[0];
    let a = g.accumulation.as_ref().unwrap();
    assert_eq!(a.point.class, "java.util.LinkedList");
    assert_eq!(g.fans_out_into, Some("java.util.LinkedList$Node"));
    assert_eq!(g.path.last(), Some(&"java.util.LinkedList"));
    assert!(s.classes.iter().any(|r| r.label == "fixture.Item"));
    println!(
        "pair: grew {} bytes along {}, accumulating in {} (id {})",
        g.point_growth,
        g.path.join(" > "),
        a.point.class,
        a.point.id
    );
}

//! Two built heaps that differ in known ways: a class that grew, one that vanished, one that
//! is new, same-named classes under two loaders, a thread that is gone and one that is new.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::too_many_lines
)]

use verne_hprof::GcRootKind;

use crate::tests::schema;

use super::*;
use crate::histogram::HistogramGrouping as G;
use crate::pattern::Pattern;
use crate::report::ThreadNames;
use crate::testheap::{Built, C_LOADER, C_OBJECT, Rng, TestHeap, random_heap};
use crate::thread_objects;
use crate::view::HeapView;

/// The shape both heaps share, with `grow` instances of `Grow` (each holding a `byte[64]`),
/// `gone` of `Gone`, `new` of `New`, `dup_a`/`dup_b` instances of the two `Dup` classes, and
/// threads named from `threads`.
struct Shape {
    grow: usize,
    gone: usize,
    new: usize,
    dup_a: usize,
    dup_b: usize,
    threads: &'static [&'static str],
}

fn build(s: &Shape) -> (Built, Vec<(u64, &'static str)>) {
    let mut h = TestHeap::new();
    let grow = h.class("com.example.Grow", C_OBJECT, &["data"]);
    let gone = h.class("com.example.Gone", C_OBJECT, &[]);
    let new = h.class("com.example.other.New", C_OBJECT, &[]);
    let lc = h.class("com.example.PluginLoader", C_LOADER, &[]);
    let dup_a = h.class("com.example.Dup", C_OBJECT, &[]);
    let dup_b = h.class("com.example.Dup", C_OBJECT, &[]);
    let loader = h.object(lc, &[0]);
    h.root(GcRootKind::JniGlobal, loader);
    h.set_loader(dup_b, loader);
    let holder = h.class("com.example.Holder", C_OBJECT, &["a", "b", "c", "d"]);
    for _ in 0..s.grow {
        let b = h.bytes(64);
        let g = h.object(grow, &[b]);
        h.root(GcRootKind::JniGlobal, g);
    }
    for (class, n) in [
        (gone, s.gone),
        (new, s.new),
        (dup_a, s.dup_a),
        (dup_b, s.dup_b),
    ] {
        for _ in 0..n {
            let o = h.object(class, &[]);
            h.root(GcRootKind::JniGlobal, o);
        }
    }
    let x = h.object(holder, &[0, 0, 0, 0]);
    h.root(GcRootKind::JniGlobal, x);
    let mut names = Vec::new();
    for (serial, &name) in (1u32..).zip(s.threads) {
        let t = h.thread(serial);
        names.push((t, name));
    }
    (h.build(), names)
}

fn names(b: &Built, named: &[(u64, &'static str)]) -> ThreadNames {
    let v = b.view();
    let heap = HeapView::from_view(&v).unwrap();
    let ids: Vec<(u32, &str)> = named.iter().map(|&(a, n)| (b.id(a), n)).collect();
    ThreadNames::resolve(&thread_objects(&heap), |t| {
        Ok::<_, ()>(ids.iter().find(|e| e.0 == t).map(|e| e.1.to_owned()))
    })
    .unwrap()
}

const BASE: Shape = Shape {
    grow: 3,
    gone: 2,
    new: 0,
    dup_a: 1,
    dup_b: 1,
    threads: &["main", "worker"],
};

const CURRENT: Shape = Shape {
    grow: 10,
    gone: 0,
    new: 4,
    dup_a: 2,
    dup_b: 5,
    threads: &["main", "fresh"],
};

fn row<'a>(d: &'a HistogramDiff<'_>, label: &str) -> &'a DiffRow<'a> {
    d.rows
        .iter()
        .find(|r| r.label == label)
        .unwrap_or_else(|| panic!("no {label}"))
}

#[test]
fn histogram_difference_by_class() {
    let (b, _) = build(&BASE);
    let (c, _) = build(&CURRENT);
    let (bv, cv) = (b.view(), c.view());
    let opts = DiffOptions {
        retained: true,
        ..DiffOptions::default()
    };
    let d = histogram_diff(&bv, &cv, &opts).unwrap();
    assert_eq!(d.objects_counted, "reachable");
    assert!(d.retained);
    let g = row(&d, "com.example.Grow");
    assert_eq!(g.objects_delta, 7);
    let one = g.baseline.unwrap();
    assert_eq!(one.objects, 3);
    assert_eq!(g.current.unwrap().objects, 10);
    assert_eq!(g.shallow_delta, signed_i(one.shallow_bytes) / 3 * 7);
    // Each Grow retains itself and its byte[].
    let per = one.retained_bytes.unwrap() / 3;
    assert_eq!(g.retained_delta, Some(signed_i(per) * 7));
    assert!((g.shallow_growth_percent.unwrap() - 700.0 / 3.0).abs() < 1e-9);
    let gone = row(&d, "com.example.Gone");
    assert!(gone.current.is_none());
    assert_eq!(gone.objects_delta, -2);
    assert!((gone.shallow_growth_percent.unwrap() + 100.0).abs() < 1e-9);
    let new = row(&d, "com.example.other.New");
    assert!(new.baseline.is_none());
    assert_eq!(new.objects_delta, 4);
    assert_eq!(new.shallow_growth_percent, None);
    // Same-named classes of two loaders: one row, added up, as MAT's delta histogram.
    let dup = row(&d, "com.example.Dup");
    assert_eq!(dup.baseline.unwrap().definitions, 2);
    assert_eq!(dup.baseline.unwrap().objects, 2);
    assert_eq!(dup.current.unwrap().objects, 7);
    assert_eq!(dup.objects_delta, 5);
    assert_eq!(
        d.rows
            .iter()
            .filter(|r| r.label == "com.example.Dup")
            .count(),
        1
    );
    // Default order: largest growth in shallow bytes first.
    assert_eq!(d.rows[0].label, "byte[]", "the byte[]s grew most");
    assert!(
        d.rows
            .is_sorted_by(|x, y| x.shallow_delta >= y.shallow_delta)
    );
    // The rows add up to the totals.
    let sum: i64 = d.rows.iter().map(|r| r.objects_delta).sum();
    assert_eq!(
        sum,
        signed_i(d.current.objects) - signed_i(d.baseline.objects)
    );
}

fn signed_i(x: u64) -> i64 {
    i64::try_from(x).unwrap()
}

#[test]
fn every_grouping_sort_and_filter() {
    let (b, _) = build(&BASE);
    let (c, _) = build(&CURRENT);
    let (bv, cv) = (b.view(), c.view());
    for grouping in [G::Class, G::Superclass, G::ClassLoader, G::Package] {
        for sort in [
            DiffSort::Shallow,
            DiffSort::Objects,
            DiffSort::Retained,
            DiffSort::Percent,
        ] {
            let opts = DiffOptions {
                grouping,
                sort,
                retained: true,
                ..DiffOptions::default()
            };
            let d = histogram_diff(&bv, &cv, &opts).unwrap();
            assert_eq!(d.retained, grouping != G::Superclass);
            assert_eq!(d.groups, d.rows.len() as u64);
            if grouping != G::Superclass {
                let sum: i64 = d.rows.iter().map(|r| r.shallow_delta).sum();
                assert_eq!(
                    sum,
                    signed_i(d.current.shallow_bytes) - signed_i(d.baseline.shallow_bytes),
                    "{grouping:?}"
                );
            }
            let key = |r: &DiffRow<'_>| -> f64 {
                #[allow(clippy::cast_precision_loss)]
                match sort {
                    DiffSort::Shallow => r.shallow_delta as f64,
                    DiffSort::Objects => r.objects_delta as f64,
                    DiffSort::Retained => r.retained_delta.map_or(f64::MIN, |x| x as f64),
                    DiffSort::Percent => {
                        r.shallow_growth_percent.unwrap_or(if r.shallow_delta > 0 {
                            f64::INFINITY
                        } else {
                            0.0
                        })
                    }
                }
            };
            assert!(
                d.rows.is_sorted_by(|x, y| key(x) >= key(y)),
                "{grouping:?} {sort:?}"
            );
        }
    }
    let pkg = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            grouping: G::Package,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(row(&pkg, "com.example.other").objects_delta, 4);
    let loaders = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            grouping: G::ClassLoader,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    // The plugin loader defined one Dup class: 1 -> 5 objects.
    assert_eq!(row(&loaders, "com.example.PluginLoader").objects_delta, 4);
    let sup = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            grouping: G::Superclass,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        row(&sup, "java.lang.Object").objects_delta,
        signed_i(sup.current.objects) - signed_i(sup.baseline.objects)
    );

    // Filters.
    let p = Pattern::find("example\\.G").unwrap();
    let f = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            filter: Some(&p),
            ..DiffOptions::default()
        },
    )
    .unwrap();
    let labels: Vec<&str> = f.rows.iter().map(|r| r.label).collect();
    assert_eq!(labels, ["com.example.Grow", "com.example.Gone"]);
    assert!(f.groups > 2);
    let m = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            min_objects: Some(5),
            ..DiffOptions::default()
        },
    )
    .unwrap();
    let mut labels: Vec<&str> = m.rows.iter().map(|r| r.label).collect();
    labels.sort_unstable();
    assert_eq!(labels, ["byte[]", "com.example.Dup", "com.example.Grow"]);
    let s = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            min_shallow: Some(1),
            min_retained: Some(1),
            retained: true,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert!(
        s.rows
            .iter()
            .all(|r| r.shallow_delta >= 1 && r.retained_delta.unwrap() >= 1)
    );
    assert!(s.rows.iter().any(|r| r.label == "com.example.Grow"));
    // Without retained sizes, a retained condition keeps nothing.
    let none = histogram_diff(
        &bv,
        &cv,
        &DiffOptions {
            min_retained: Some(0),
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(none.rows, []);
}

#[test]
fn the_graph_stage_on_either_side_counts_every_object() {
    let (b, _) = build(&BASE);
    let (c, _) = build(&CURRENT);
    let opts = DiffOptions {
        retained: true,
        ..DiffOptions::default()
    };
    for (bv, cv) in [
        (b.graph_view(), c.view()),
        (b.view(), c.graph_view()),
        (b.graph_view(), c.graph_view()),
    ] {
        let d = histogram_diff(&bv, &cv, &opts).unwrap();
        assert_eq!(d.objects_counted, "all");
        assert!(!d.retained);
        assert!(d.rows.iter().all(|r| r.retained_delta.is_none()));
        assert_eq!(row(&d, "com.example.Grow").objects_delta, 7);
    }
}

#[test]
fn a_dump_against_itself_is_all_zeros() {
    let mut rng = Rng(0x00C0_FFEE);
    for _ in 0..20 {
        let n = 1 + rng.below(60);
        let (h, _) = random_heap(&mut rng, n);
        let built = h.build();
        let v = built.view();
        for grouping in [G::Class, G::Superclass, G::ClassLoader, G::Package] {
            let d = histogram_diff(
                &v,
                &v,
                &DiffOptions {
                    grouping,
                    retained: true,
                    ..DiffOptions::default()
                },
            )
            .unwrap();
            assert_ne!(d.rows.len(), 0);
            assert!(d.rows.iter().all(|r| r.objects_delta == 0
                && r.shallow_delta == 0
                && r.retained_delta.unwrap_or(0) == 0
                && r.baseline == r.current));
            let changed = histogram_diff(
                &v,
                &v,
                &DiffOptions {
                    grouping,
                    retained: true,
                    changed_only: true,
                    ..DiffOptions::default()
                },
            )
            .unwrap();
            assert_eq!(changed.rows, []);
        }
        let heap = HeapView::from_view(&v).unwrap();
        let t = dominator_diff(
            &heap,
            &heap,
            &DomDiffOptions {
                depth: 3,
                limit: 100,
            },
        );
        assert!(t.nodes.iter().all(|n| n.retained_delta == 0
            && n.objects_delta == 0
            && n.baseline.map(|s| s.retained_bytes) == n.current.map(|s| s.retained_bytes)));
        let top: u64 = t
            .nodes
            .iter()
            .filter(|n| n.depth == 1)
            .map(|n| n.current.unwrap().objects)
            .sum();
        assert_eq!(top, t.current_top_level);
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
        assert!(s.classes.is_empty() && s.dominators.is_empty());
        let names = ThreadNames::none();
        let th = thread_diff(&heap, &names, &heap, &names);
        assert!(th.rows.iter().all(|r| r.retained_delta == 0));
        assert_eq!((th.new, th.gone), (0, 0));
    }
}

#[test]
fn empty_dumps() {
    let b = TestHeap::new().build();
    let v = b.view();
    let d = histogram_diff(&v, &v, &DiffOptions::default()).unwrap();
    assert!(d.rows.iter().all(|r| r.objects_delta == 0));
    let heap = HeapView::from_view(&v).unwrap();
    let t = dominator_diff(&heap, &heap, &DomDiffOptions::default());
    assert!(t.nodes.iter().all(|n| n.retained_delta == 0));
    let names = ThreadNames::none();
    assert_eq!(thread_diff(&heap, &names, &heap, &names).rows, []);
}

#[test]
fn dominator_tree_by_class_and_threads() {
    let (b, bn) = build(&BASE);
    let (c, cn) = build(&CURRENT);
    let (bv, cv) = (b.view(), c.view());
    let (bh, ch) = (
        HeapView::from_view(&bv).unwrap(),
        HeapView::from_view(&cv).unwrap(),
    );
    let t = dominator_diff(
        &bh,
        &ch,
        &DomDiffOptions {
            depth: 2,
            limit: 50,
        },
    );
    let top = &t.nodes[0];
    assert_eq!((top.label, top.depth), ("com.example.Grow", 1));
    assert_eq!(top.objects_delta, 7);
    assert_eq!(
        top.retained_delta,
        signed_i(top.current.unwrap().retained_bytes)
            - signed_i(top.baseline.unwrap().retained_bytes)
    );
    // Its child: the byte[] of each.
    let kid = &t.nodes[1];
    assert_eq!((kid.label, kid.depth, kid.parent), ("byte[]", 2, Some(0)));
    assert_eq!(kid.objects_delta, 7);
    let gone = t
        .nodes
        .iter()
        .find(|n| n.label == "com.example.Gone")
        .unwrap();
    assert!(gone.current.is_none() && gone.retained_delta < 0);
    let new = t
        .nodes
        .iter()
        .find(|n| n.label == "com.example.other.New")
        .unwrap();
    assert!(new.baseline.is_none());
    // Siblings largest growth first.
    let level1: Vec<i64> = t
        .nodes
        .iter()
        .filter(|n| n.depth == 1)
        .map(|n| n.retained_delta)
        .collect();
    assert!(level1.is_sorted_by(|x, y| x >= y));
    let limited = dominator_diff(&bh, &ch, &DomDiffOptions { depth: 1, limit: 2 });
    assert_eq!(limited.nodes.len(), 2);
    for n in &t.nodes {
        schema::validate_type(&serde_json::to_value(n).unwrap(), "DomDiffNode");
    }

    let (bnames, cnames) = (names(&b, &bn), names(&c, &cn));
    let th = thread_diff(&bh, &bnames, &ch, &cnames);
    assert_eq!((th.baseline_threads, th.current_threads), (2, 2));
    assert_eq!((th.matched, th.new, th.gone), (1, 1, 1));
    let find = |n: &str| th.rows.iter().find(|r| r.name == Some(n)).unwrap();
    assert_eq!(find("main").presence, Presence::Both);
    assert_eq!(find("fresh").presence, Presence::New);
    assert_eq!(find("worker").presence, Presence::Gone);
    assert!(find("worker").current.is_none());

    let s = compare_suspects(
        &bv,
        &cv,
        &bh,
        &ch,
        &ComparisonOptions {
            threshold_percent: 10.0,
            ..ComparisonOptions::default()
        },
    )
    .unwrap();
    assert_eq!(s.classes[0].label, "com.example.Grow");
    assert!(
        s.classes
            .iter()
            .all(|r| r.retained_delta.unwrap() > signed_i(s.threshold_bytes))
    );
    let g = &s.dominators[0];
    assert_eq!(g.node.label, "com.example.Grow");
    assert_eq!(g.path[0], "com.example.Grow");
    assert!(g.point_growth > 0);
    assert!(g.accumulation.is_some());
    assert!(
        s.dominators
            .iter()
            .all(|n| n.node.retained_delta > signed_i(s.threshold_bytes))
    );
    assert!(
        s.dominators
            .iter()
            .all(|n| n.node.label != "com.example.Gone")
    );
    for r in &s.classes {
        schema::validate_type(&serde_json::to_value(r).unwrap(), "DiffRow");
    }
    for g in &s.dominators {
        schema::validate_type(&serde_json::to_value(g).unwrap(), "GrownNode");
    }
    let text = ComparisonText(&s).to_string();
    assert!(text.contains("com.example.Grow"), "{text}");
    // Needs the full stage.
    assert!(
        compare_suspects(
            &b.graph_view(),
            &cv,
            &bh,
            &ch,
            &ComparisonOptions::default()
        )
        .is_err()
    );
}

#[test]
fn hidden_class_names_match_without_their_address() {
    use super::match_name;
    assert_eq!(match_name("a.B$$Lambda+0x00007f00aa"), "a.B$$Lambda");
    assert_eq!(match_name("a.B$$Lambda/0x1f"), "a.B$$Lambda");
    assert_eq!(match_name("a.B"), "a.B");
    assert_eq!(match_name("a.B+0xzz"), "a.B+0xzz");
    assert_eq!(match_name("0x12"), "0x12");
    assert_eq!(match_name("+0x12"), "+0x12");
    assert_eq!(match_name("a.B$$Lambda+0x12[]"), "a.B$$Lambda+0x12[]");
}

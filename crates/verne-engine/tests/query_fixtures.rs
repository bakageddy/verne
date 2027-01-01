//! The per-object queries on the fixture dumps (`target/fixtures/graph-*.hprof`, from
//! `just fixtures`): decoded fields and statics equal `expected.json`'s, named references are
//! the index's, incoming references are the inverse of outgoing ones, paths to GC roots are
//! real and leave out weak and soft referents by default, and instance counts are the
//! histogram's.
//!
//! Ignored by default (the dumps are generated):
//! `cargo test -p verne-engine --release --test query_fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::float_cmp,
    clippy::cast_possible_truncation
)]

use std::path::PathBuf;

use serde_json::Value as Json;
use verne_engine::{
    AllReferences, Body, DumpReader, FieldValue, InspectOptions, InstanceOptions, MatExcludes,
    Objects, PathFilter, PathOptions, PathStatus, ValueView, Via, for_each_outgoing, incoming,
    inspect, instances, merged_paths, outgoing, path_to_root,
};
use verne_hprof::Value;
use verne_index::{IndexOptions, build_index, scan};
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

/// Checks a decoded value against `expected.json`'s description of it.
fn check_value(objects: &Objects<'_, '_>, what: &str, f: &FieldValue<'_>, want: &Json) {
    assert_eq!(f.ty.name(), want["type"].as_str().unwrap(), "{what}: type");
    let v = &want["value"];
    match &f.value {
        ValueView::Null => assert!(v.is_null(), "{what}: null, want {v}"),
        ValueView::Unresolved(a) => panic!("{what}: unresolved 0x{a:x}"),
        ValueView::Object(b) => {
            assert_eq!(b.class, v["class"].as_str().unwrap(), "{what}: class");
            if let Some(id) = v.get("id") {
                assert_eq!(fixture_id(objects, b.id), id.as_i64(), "{what}: id");
            }
            if let Some(s) = v.get("string") {
                assert_eq!(
                    b.string.as_ref().map(|t| t.text.as_str()),
                    s.as_str(),
                    "{what}: string"
                );
            }
        }
        ValueView::Primitive(p) => match *p {
            Value::Boolean(b) => assert_eq!(Some(b), v.as_bool(), "{what}"),
            Value::Char(c) => assert_eq!(Some(u64::from(c)), want["code"].as_u64(), "{what}"),
            Value::Float(x) => {
                let bits = format!("0x{:08x}", x.to_bits());
                assert_eq!(bits, want["bits"].as_str().unwrap(), "{what}");
            }
            Value::Double(x) => {
                let bits = format!("0x{:016x}", x.to_bits());
                assert_eq!(bits, want["bits"].as_str().unwrap(), "{what}");
            }
            Value::Byte(x) => assert_eq!(Some(i64::from(x)), v.as_i64(), "{what}"),
            Value::Short(x) => assert_eq!(Some(i64::from(x)), v.as_i64(), "{what}"),
            Value::Int(x) => assert_eq!(Some(i64::from(x)), v.as_i64(), "{what}"),
            Value::Long(x) => assert_eq!(Some(x), v.as_i64(), "{what}"),
            Value::Object(_) => unreachable!(),
        },
    }
}

/// Every step of a path is a reference of the index, and the first object is a GC root.
fn check_path(objects: &Objects<'_, '_>, ids: &[u32], vias: &[Option<Via<'_>>], what: &str) {
    let view = objects.view;
    let first = ids[0];
    assert!(
        view.roots.entries.iter().any(|r| r.object == first),
        "{what}: path starts at {first}, not a root"
    );
    for (i, w) in ids.windows(2).enumerate() {
        assert!(
            view.outbound_of(w[0]).contains(&w[1]),
            "{what}: step {} -> {} is no reference",
            w[0],
            w[1]
        );
        let via = vias[i].unwrap_or_else(|| panic!("{what}: step {i} without a field"));
        let mut found = false;
        for_each_outgoing(objects, w[0], |v, t| {
            found |= v == via && t == w[1];
            !found
        })
        .unwrap();
        assert!(found, "{what}: {via} of {} does not hold {}", w[0], w[1]);
    }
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

    // The Leaf instance, through the `fixture.Roots.LEAF` static.
    let roots_class = view.classes.by_name("fixture.Roots").next().unwrap();
    let statics = inspect(&objects, roots_class, &InspectOptions::default())
        .unwrap()
        .class
        .unwrap()
        .statics;
    let static_target = |name: &str| -> u32 {
        let f = statics
            .iter()
            .find(|f| f.name.to_string() == name)
            .unwrap_or_else(|| panic!("no static {name}"));
        match &f.value {
            ValueView::Object(b) => b.id,
            v => panic!("{name}: {v:?}"),
        }
    };
    for inst in expected["instances"].as_array().unwrap() {
        let field = inst["select"]["static"]
            .as_str()
            .unwrap()
            .rsplit('.')
            .next()
            .unwrap();
        let id = static_target(field);
        let got = inspect(&objects, id, &InspectOptions::default()).unwrap();
        assert_eq!(got.object.class, inst["class"].as_str().unwrap());
        let want = inst["fields"].as_array().unwrap();
        assert_eq!(got.fields.len(), want.len(), "{variant}: Leaf fields");
        // expected.json lists superclass fields first, the dump (and inspect) the class's own.
        for w in want {
            let (class, name) = (
                w["declared_in"].as_str().unwrap(),
                w["name"].as_str().unwrap(),
            );
            let what = format!("{variant}: {class}.{name}");
            let f = got
                .fields
                .iter()
                .find(|f| f.declared_in == class && f.name.to_string() == name)
                .unwrap_or_else(|| panic!("{what}: missing"));
            check_value(&objects, &what, f, w);
            checks += 1;
        }
        // Outgoing references: the class, then each non-null reference field in order.
        let page = outgoing(&objects, id, 0, 100, 0).unwrap();
        let mut names: Vec<String> = Vec::new();
        for r in &page.references {
            if let Via::Field { name, .. } = r.via {
                names.push(name.to_string());
            }
        }
        let want_refs: Vec<String> = got
            .fields
            .iter()
            .filter(|f| matches!(f.value, ValueView::Object(_)))
            .map(|f| f.name.to_string())
            .collect();
        assert_eq!(names, want_refs, "{variant}: refs --out of Leaf");
        assert_eq!(page.references[0].via, Via::Class);
    }

    // Statics of fixture.Leaf and fixture.Constants.
    for (class, fields) in expected["statics"].as_object().unwrap() {
        let Some(want) = fields.as_object() else {
            continue;
        };
        let c = view.classes.by_name(class).next().unwrap();
        let got = inspect(&objects, c, &InspectOptions::default())
            .unwrap()
            .class
            .unwrap()
            .statics;
        for (name, w) in want {
            let f = got
                .iter()
                .find(|f| f.name.to_string() == *name)
                .unwrap_or_else(|| panic!("{variant}: no static {class}.{name}"));
            check_value(&objects, &format!("{variant}: {class}.{name}"), f, w);
            checks += 1;
        }
    }

    // Named outgoing references are the index's lists, and incoming references are their
    // inverse, on a sample of objects.
    let step = (view.objects / 3000).max(1);
    let mut locator = verne_index::ObjectLocator::new();
    for u in (0..view.objects).step_by(step as usize) {
        assert_eq!(
            locator.locate(&view, &src, u).unwrap(),
            view.locate_object(&src, u).unwrap(),
            "{variant}: offset of {u}"
        );
        let mut got = Vec::new();
        let mut named = Vec::new();
        for_each_outgoing(&objects, u, |via, t| {
            got.push(t);
            named.push((via, t));
            true
        })
        .unwrap();
        assert_eq!(got, view.outbound_of(u), "{variant}: outgoing of {u}");
        if !full.is_reachable(u) {
            continue;
        }
        for (via, t) in named {
            if full.inbound_of(t).len() > 1000 {
                continue;
            }
            let inc = incoming(&objects, t, 0, usize::MAX, 0).unwrap();
            assert!(
                inc.references
                    .iter()
                    .any(|r| r.object.id == u && r.via == via),
                "{variant}: {u} --{via}--> {t} missing from incoming of {t}"
            );
            checks += 1;
        }
    }
    for v in (0..view.objects).step_by(step as usize * 7) {
        if full.inbound_of(v).len() > 1000 {
            continue;
        }
        let inc = incoming(&objects, v, 0, usize::MAX, 0).unwrap();
        for r in &inc.references {
            let mut found = false;
            for_each_outgoing(&objects, r.object.id, |via, t| {
                found |= via == r.via && t == v;
                !found
            })
            .unwrap();
            assert!(found, "{variant}: incoming {} of {v} not outgoing", r.via);
            checks += 1;
        }
    }

    // Paths: the reference targets. Strongly held ones have a path that does not go through
    // a referent; the ones only a weak or soft reference holds have none by default.
    let mat = MatExcludes::new(objects);
    let _ = &hi;
    let none = |_: u32, _: u32| None;
    let opts = PathOptions::default();
    let targets = instances(
        &objects,
        "fixture.RefTarget",
        &InstanceOptions {
            limit: 100,
            ..InstanceOptions::default()
        },
    )
    .unwrap();
    let mut seen_only = 0;
    for b in &targets.instances {
        let rid = fixture_id(&objects, b.id).unwrap();
        let strong = rid % 2 == 1;
        let p = path_to_root(&objects, &mat, true, &none, b.id, &opts).unwrap();
        let q = path_to_root(&objects, &AllReferences, false, &none, b.id, &opts).unwrap();
        assert_eq!(q.status, PathStatus::Found, "{variant}: RefTarget {rid}");
        let ids: Vec<u32> = q.steps.iter().map(|s| s.object.id).collect();
        let vias: Vec<Option<Via<'_>>> = q.steps.iter().map(|s| s.via).collect();
        check_path(
            &objects,
            &ids,
            &vias,
            &format!("{variant}: RefTarget {rid}"),
        );
        if strong {
            assert_eq!(p.status, PathStatus::Found, "{variant}: RefTarget {rid}");
            for s in &p.steps {
                if let Some(v) = &s.via {
                    assert!(
                        mat.allows_via(s.object.id, v),
                        "{variant}: RefTarget {rid} path uses {v}"
                    );
                }
            }
        } else {
            assert_eq!(
                p.status,
                PathStatus::NotFound,
                "{variant}: RefTarget {rid} is only weakly held"
            );
            seen_only += 1;
        }
        checks += 1;
    }
    // Soft-only RefTarget 4 is in every live dump but shenandoah's; all three in epsilon.
    let want_only = match variant {
        "epsilon" => 3,
        "shenandoah" => 0,
        _ => 1,
    };
    assert_eq!(seen_only, want_only, "{variant}: weakly held targets");

    // Paths of other structures are real references from a root.
    for class in [
        "fixture.Item",
        "fixture.DNode",
        "fixture.Local",
        "fixture.ArrayElem",
    ] {
        let page = instances(
            &objects,
            class,
            &InstanceOptions {
                limit: 3,
                ..InstanceOptions::default()
            },
        )
        .unwrap();
        for b in &page.instances {
            let p = path_to_root(&objects, &mat, true, &none, b.id, &opts).unwrap();
            assert_eq!(p.status, PathStatus::Found, "{variant}: {class}");
            let ids: Vec<u32> = p.steps.iter().map(|s| s.object.id).collect();
            let vias: Vec<Option<Via<'_>>> = p.steps.iter().map(|s| s.via).collect();
            check_path(&objects, &ids, &vias, &format!("{variant}: {class}"));
            let m = merged_paths(&objects, &mat, true, &none, b.id, &opts).unwrap();
            assert!(m.paths >= 1, "{variant}: {class} merged");
            for n in m.nodes.iter().skip(1) {
                let parent = &m.nodes[n.parent.unwrap() as usize];
                assert!(view.outbound_of(n.object.id).contains(&parent.object.id));
            }
            checks += 1;
        }
    }
    // A Local is held by its worker thread's frame.
    let local = instances(&objects, "fixture.Local", &InstanceOptions::default()).unwrap();
    let frames = |_: u32, _: u32| None;
    let p = path_to_root(&objects, &mat, true, &frames, local.instances[0].id, &opts).unwrap();
    let t = p.thread.unwrap();
    assert!(t.name.unwrap().starts_with("fixture-worker-"));
    assert_eq!(t.root_kind, Some("java_frame"));

    // Instance counts are the histogram's (reachable objects) and expected.json's.
    for (class, c) in expected["classes"].as_object().unwrap() {
        let page = instances(&objects, class, &InstanceOptions::default()).unwrap();
        let hist: u64 = hi
            .classes
            .by_name(class)
            .map(|k| full.reachable_histogram[k as usize][0])
            .sum();
        assert_eq!(page.total, hist, "{variant}: {class}");
        if let Some(n) = c["reachable_instances"].as_u64() {
            assert_eq!(page.total, n, "{variant}: {class} reachable instances");
        }
        checks += 1;
    }
    Some(checks)
}

#[test]
#[ignore = "needs the fixture dumps: just fixtures"]
fn queries_match_the_fixtures() {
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

/// The pass over all records on each fixture, from the in-memory index and from a stored one:
/// objects and shallow bytes per class from the records equal the histogram, and the `int id`
/// of every `fixture.*` instance, decoded from the lent record, is the one a single read gives,
/// with as many instances per class as `expected.json` counts and every `{class, id}` selector
/// of its dominator checks naming exactly one of them.
#[test]
#[ignore = "needs the fixture dumps: just fixtures"]
fn record_pass_matches_the_fixtures() {
    use std::collections::HashMap;
    use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
    use verne_store::Fingerprint;
    use verne_store::index::Stage;
    let mut ran = 0;
    for variant in VARIANTS {
        let dir = fixture_dir();
        let path = dir.join(format!("graph-{variant}.hprof"));
        if !path.exists() {
            continue;
        }
        let expected: Json = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("graph-{variant}.expected.json"))).unwrap(),
        )
        .unwrap();
        let src = FileSource::open(&path).unwrap();
        let s = scan(&src).unwrap();
        let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let fp = Fingerprint::of_file(&src).unwrap();
        let folder = tmp.path().join(fp.folder_name());
        ensure_index(
            &src,
            &path,
            &fp,
            &folder,
            Stage::Graph,
            false,
            &BuildOptions::default(),
            &mut |_| {},
        )
        .unwrap();
        let stored = StoredIndex::open(&folder).unwrap();
        for (how, view) in [
            ("memory", hi.view(&s.strings).unwrap()),
            ("stored", stored.view().unwrap()),
        ] {
            let reader = DumpReader::new(&view, &src);
            let objects = Objects::new(&view, &reader);
            let classes = view.classes.len();
            for threads in [1, 8] {
                let parts = objects
                    .for_each_record(
                        None,
                        threads,
                        || vec![[0u64; 2]; classes],
                        |h, r| {
                            h[r.class as usize][0] += 1;
                            h[r.class as usize][1] += view.shallow_of(r.id).unwrap();
                            Ok(())
                        },
                    )
                    .unwrap();
                let mut hist = vec![[0u64; 2]; classes];
                for p in &parts {
                    for (a, b) in hist.iter_mut().zip(p) {
                        a[0] += b[0];
                        a[1] += b[1];
                    }
                }
                let c = view.classes;
                hist[c.java_lang_class as usize][0] += classes as u64;
                hist[c.java_lang_class as usize][1] += c
                    .classes
                    .iter()
                    .map(|x| u64::from(x.class_shallow))
                    .sum::<u64>();
                hist[c.java_lang_class_loader as usize][0] += 1;
                hist[c.java_lang_class_loader as usize][1] +=
                    view.shallow_of(view.objects - 1).unwrap();
                assert_eq!(hist, view.histogram.as_slice(), "{variant} {how} {threads}");
            }

            // The `id` of every fixture instance, decoded from the records of their classes.
            let mut flags = vec![false; classes];
            for (i, c) in view.classes.classes.iter().enumerate() {
                flags[i] = c.name.starts_with("fixture.");
            }
            let decoder = objects.decoder();
            let parts = objects
                .for_each_record(Some(&flags), 0, Vec::new, |found, r| {
                    let o = decoder.decode(r.id, r.bytes, 0).unwrap();
                    let id = match o.body {
                        Body::Instance(fields) => {
                            fields
                                .filter(|f| f.name == b"id")
                                .find_map(|f| match f.value {
                                    Value::Int(i) => Some(i64::from(i)),
                                    _ => None,
                                })
                        }
                        _ => None,
                    };
                    found.push((r.id, r.class, id));
                    Ok(())
                })
                .unwrap();
            let found: Vec<(u32, u32, Option<i64>)> = parts.into_iter().flatten().collect();
            let mut per_class: HashMap<&str, u64> = HashMap::new();
            let mut by_id: HashMap<(&str, i64), u32> = HashMap::new();
            for &(o, class, id) in &found {
                assert_eq!(id, fixture_id(&objects, o), "{variant} {how}: id of {o}");
                let name = objects.class_name(class);
                *per_class.entry(name).or_default() += 1;
                if let Some(id) = id {
                    *by_id.entry((name, id)).or_default() += 1;
                }
            }
            for (class, c) in expected["classes"].as_object().unwrap() {
                if let Some(n) = c["instances_in_dump"].as_u64() {
                    let got = per_class.get(class.as_str()).copied().unwrap_or(0);
                    assert_eq!(got, n, "{variant} {how}: instances of {class}");
                }
            }
            let mut selected = 0;
            for d in expected["dominators"].as_array().unwrap() {
                let sel = &d["select"];
                if let (Some(class), Some(id)) = (sel["class"].as_str(), sel["id"].as_i64()) {
                    assert_eq!(by_id.get(&(class, id)), Some(&1), "{variant} {how}: {sel}");
                    selected += 1;
                }
            }
            assert!(selected > 0, "{variant}");
            println!(
                "{variant:>10} {how}: {} fixture instances decoded, {selected} selectors",
                found.len()
            );
        }
        ran += 1;
    }
    assert!(ran > 0, "no fixture dumps in {}", fixture_dir().display());
}

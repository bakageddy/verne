//! The leak report on the fixture dumps (`target/fixtures/graph-*.hprof`, from `just fixtures`):
//! the structures with known answers must come out as `*.expected.json` describes them.
//!
//! The dumps are generated, not checked in, so the test is ignored by default:
//! `cargo test -p verne-engine --release --test fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::many_single_char_names,
    clippy::too_many_lines,
    clippy::type_complexity
)]

mod schema;

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value as Json;
use verne_engine::{
    HeapView, ObjectKind, Options, PathStatus, Stacks, SuspectKind, TextReport, ThreadNames,
    accumulation, analyze, kept_alive_by, path_to_gc_root, thread_objects,
};
use verne_hprof::Value;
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

struct Fixture {
    src: FileSource,
    scan: Scan,
    hi: HeapIndex,
    expected: Json,
}

impl Fixture {
    fn class(&self, name: &str) -> Vec<u32> {
        self.hi.classes.by_name(name).collect()
    }

    fn class_name(&self, class: u32) -> &str {
        &self.hi.classes.get(class).unwrap().name
    }

    /// The object a `fixture.Roots` static refers to.
    fn static_target(&self, field: &str) -> u32 {
        let roots = self.class("fixture.Roots");
        let st = self
            .hi
            .classes
            .get(roots[0])
            .unwrap()
            .statics
            .iter()
            .find(|s| self.scan.strings.get(s.name_id) == Some(field.as_bytes()))
            .unwrap_or_else(|| panic!("no static {field}"));
        self.hi.address_index.raw_id(st.value).unwrap()
    }

    /// The `int id` field of a `fixture.*` instance.
    fn id_field(&self, raw: u32) -> Option<i32> {
        let addr = self.hi.address_of(raw)?;
        let mut buf = Vec::new();
        match self
            .hi
            .instance_field(&self.src, &self.scan, addr, None, "id", &mut buf)
            .ok()??
        {
            Value::Int(i) => Some(i),
            _ => None,
        }
    }

    /// `(class, id)` of a `fixture.*` object, as `expected.json` names it.
    fn describe(&self, raw: u32) -> (String, Option<i32>) {
        let class = self.class_name(self.hi.class_of(raw).unwrap()).to_owned();
        let id = if class.starts_with("fixture.") && !class.ends_with("[]") {
            self.id_field(raw)
        } else {
            None
        };
        (class, id)
    }

    fn names(&self) -> ThreadNames {
        let view = HeapView::from_index(&self.hi).unwrap();
        let mut buf = Vec::new();
        ThreadNames::resolve(&thread_objects(&view), |t| {
            let addr = self.hi.address_of(t).unwrap();
            self.hi.thread_name(&self.src, &self.scan, addr, &mut buf)
        })
        .unwrap()
    }
}

fn load(variant: &str) -> Option<Fixture> {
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
    let scan = scan(&src).unwrap();
    let hi = build_index(&src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
    Some(Fixture {
        src,
        scan,
        hi,
        expected,
    })
}

fn check_variant(variant: &str, f: &Fixture) {
    let view = HeapView::from_index(&f.hi).unwrap();
    let names = f.names();
    let stacks = Stacks::from_scan(&f.scan);
    let opts = Options {
        thread_details: 100,
        ..Options::default()
    };
    let report = analyze(&view, Some(stacks), &names, &opts);

    // The JSON is what docs/report-json.md says.
    let json = serde_json::to_value(&report).unwrap();
    schema::validate_json(&json);
    if variant == "g1" {
        println!("{}", TextReport::new(&report));
    }

    // Suspect: the application class loader, which holds every fixture.Roots static through
    // the class; the memory accumulates in the class fixture.Roots.
    let app_loader = f.class("jdk.internal.loader.ClassLoaders$AppClassLoader");
    let roots_class = f.class("fixture.Roots")[0];
    let s = &report.suspects[0];
    assert_eq!(s.kind, SuspectKind::Object, "{variant}");
    let o = s.object.unwrap();
    assert_eq!(o.kind, ObjectKind::ClassLoader, "{variant}");
    assert_eq!(f.hi.class_of(o.id), Some(app_loader[0]), "{variant}");
    assert_eq!(view.loader_of(roots_class), Some(o.id), "{variant}");
    let a = &s.accumulation;
    assert_eq!(a.point.id, roots_class, "{variant}");
    assert_eq!(a.point.describes, Some("fixture.Roots"));
    assert!(a.linked_run.is_none());
    assert_eq!(a.chain.first().unwrap().object.id, o.id);
    assert_eq!(a.chain.last().unwrap().object.id, roots_class);
    // What the class holds, by class: every structure's objects.
    let full = accumulation(
        &view,
        roots_class,
        &Options {
            holds_rows: 10_000,
            ..opts
        },
    );
    let count = |class: &str| {
        full.holds
            .iter()
            .find(|c| c.class == class)
            .map_or(0, |c| c.objects)
    };
    for (class, n) in [
        ("fixture.DNode", 100_000),
        ("fixture.DList", 1),
        ("fixture.Item", 10_000),
        ("fixture.ChainNode", 10_000),
        ("fixture.Value", 50_000),
        ("fixture.ArrayElem", 50_000),
    ] {
        assert_eq!(count(class), n, "{variant}: {class} under fixture.Roots");
    }
    assert_eq!(full.holds_rest.classes, 0);
    // The path: a GC root first, the suspect last, each step a reference.
    let k = &s.kept_alive_by;
    assert_eq!(k.status, PathStatus::Found);
    assert_ne!(k.root_kinds.len(), 0);
    assert_eq!(k.path.last().unwrap().id, o.id);
    for w in k.path.windows(2) {
        assert!(
            f.hi.outbound.of(w[0].id).contains(&w[1].id),
            "{variant}: {} -> {}",
            w[0].id,
            w[1].id
        );
    }
    let first = k.path[0].id;
    assert!(f.hi.roots.entries.iter().any(|r| r.object == first));

    // The doubly-linked list: DList dominates its 100,000 nodes directly, so the memory
    // accumulates in the DList itself.
    let dlist = f.static_target("DLIST");
    let a = accumulation(&view, dlist, &opts);
    assert_eq!((a.point.id, a.depth), (dlist, 0), "{variant}");
    assert!(a.linked_run.is_none());
    assert_eq!(a.holds[0].class, "fixture.DNode");
    assert_eq!(a.holds[0].objects, 100_000);
    assert_eq!(a.point.retained_objects, 100_001);

    // The singly-linked chain: each ChainNode dominates the next, a linked run of 10,000.
    let head = f.static_target("CHAIN_HEAD");
    let a = accumulation(&view, head, &opts);
    assert_eq!((a.point.id, a.depth), (head, 0), "{variant}");
    let run = a.linked_run.unwrap();
    assert_eq!((run.class, run.objects), ("fixture.ChainNode", 10_000));
    // From the class, the chain is one child among many: no run there.
    assert!(full.linked_run.is_none());

    // Class loaders: fixture.Roots is the app loader's; the plugin object's class and the
    // second fixture.DupName belong to the URLClassLoader named fixture-plugin.
    let plugin = f.static_target("PLUGIN");
    let plugin_class = f.hi.class_of(plugin).unwrap();
    let plugin_loader = view.loader_of(plugin_class).unwrap();
    assert_eq!(
        f.class_name(f.hi.class_of(plugin_loader).unwrap()),
        "java.net.URLClassLoader"
    );
    let dups = f.class("fixture.DupName");
    assert_eq!(dups.len(), 2);
    let loaders: BTreeSet<u32> = dups.iter().map(|&c| view.loader_of(c).unwrap()).collect();
    assert_eq!(loaders, BTreeSet::from([o.id, plugin_loader]), "{variant}");
    let names_none = ThreadNames::none();
    let k = kept_alive_by(&view, None, &names_none, plugin_class, &opts);
    assert_eq!(k.class_loader.unwrap().id, plugin_loader);
    assert_eq!(k.class_loader.unwrap().kind, ObjectKind::ClassLoader);

    // Threads: the three workers, with the fixture objects each fixture frame holds.
    assert_eq!(report.summary.threads, report.threads.len() as u64);
    for t in f.expected["threads"].as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        let row = report
            .threads
            .iter()
            .find(|r| r.name == Some(name))
            .unwrap_or_else(|| panic!("{variant}: thread {name}"));
        assert_eq!(row.object.class, t["class"].as_str().unwrap());
        assert_eq!(row.object.kind, ObjectKind::Thread);
        assert!(row.detailed);
        let got: Vec<(String, BTreeSet<(String, Option<i32>)>)> = row
            .frames
            .iter()
            .filter(|fr| fr.frame.class.to_string().starts_with("fixture."))
            .map(|fr| {
                let objects = fr
                    .objects
                    .iter()
                    .map(|l| f.describe(l.object.id))
                    .filter(|d| d.0.starts_with("fixture."))
                    .collect();
                (format!("{}.{}", fr.frame.class, fr.frame.method), objects)
            })
            .collect();
        let want: Vec<(String, BTreeSet<(String, Option<i32>)>)> = t["fixture_frames_top_down"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fr| {
                let objects = fr["objects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| {
                        let id = o["id"].as_i64().map(|i| i32::try_from(i).unwrap());
                        (o["class"].as_str().unwrap().to_owned(), id)
                    })
                    // The thread object itself is left out of its frames.
                    .filter(|d| d.0 != t["class"].as_str().unwrap())
                    .collect();
                (fr["method"].as_str().unwrap().to_owned(), objects)
            })
            .collect();
        assert_eq!(got, want, "{variant}: frames of {name}");
    }

    // DomNode 402 is held by worker 1's frame inner1 and by 401 (a static): the shortest path
    // starts at the thread, in that frame.
    let node = report
        .threads
        .iter()
        .find(|t| t.name == Some("fixture-worker-1"))
        .unwrap();
    let inner = node
        .frames
        .iter()
        .find(|fr| fr.frame.method.to_string() == "inner1")
        .unwrap();
    let n402 = inner
        .objects
        .iter()
        .map(|l| l.object.id)
        .find(|&id| f.describe(id) == ("fixture.DomNode".to_owned(), Some(402)))
        .unwrap();
    let (status, path) = path_to_gc_root(&view, n402, 1 << 20);
    assert_eq!(
        (status, path),
        (PathStatus::Found, vec![node.object.id, n402])
    );
    let k = kept_alive_by(&view, Some(stacks), &names, n402, &opts);
    let hold = k.thread.unwrap();
    assert_eq!(hold.name, Some("fixture-worker-1"));
    assert_eq!(hold.root_kind, Some("java_frame"));
    let frame = hold.frame.unwrap();
    assert_eq!(
        format!("{}.{}", frame.class, frame.method),
        "fixture.WorkerThread.inner1"
    );
    assert!(
        !inner
            .objects
            .iter()
            .find(|l| l.object.id == n402)
            .unwrap()
            .dominated_by_thread
    );

    // Unreachable objects are counted, never reported.
    assert_eq!(report.summary.unreachable_objects, f.hi.unreachable_objects);
    if f.expected["dump"]["garbage_in_dump"].as_bool().unwrap() {
        assert!(report.summary.unreachable_objects >= 2000);
    }
    println!(
        "{variant:>10}: suspects {} (top {:.1}%, point depth {}), threads {}, path {} hops",
        report.suspects.len(),
        s.retained_percent,
        s.accumulation.depth,
        report.threads.len(),
        s.kept_alive_by.path.len() - 1
    );
}

#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn report_on_fixtures() {
    let mut checked = 0;
    for variant in VARIANTS {
        let Some(f) = load(variant) else {
            println!("{variant:>10}: no dump, skipped");
            continue;
        };
        check_variant(variant, &f);
        checked += 1;
    }
    assert!(
        checked > 0,
        "no fixture dumps in {}",
        fixture_dir().display()
    );
}

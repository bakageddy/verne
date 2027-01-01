//! Tests on hand-built heaps: the dominator arrays come from the real kernels
//! ([`verne_graph::dominance::dominance`]), the heaps are small enough to check by hand.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
)]

use verne_graph::dominance::{Dominance, dominance};
use verne_graph::{Csr, Offsets, Tuning};
use verne_hprof::GcRootKind;
use verne_index::{GcRootEntry, ThreadLocal};
use verne_store::Backing;

#[path = "../tests/schema/mod.rs"]
mod schema;

use crate::totals::{breakdowns, class_totals_in, group_totals_in};
use crate::{
    ClassLookup, HeapView, ObjectKind, Options, PathStatus, Report, SuspectKind, TextReport,
    ThreadNames, Verdict, accumulation, analyze, path_to_gc_root, threshold_bytes,
};
use schema::validate_json;

/// Class 0 is `java.lang.Class`, class 1 `java.lang.ClassLoader`; the rest are the test's.
#[derive(Debug)]
struct Classes {
    names: Vec<&'static str>,
    supers: Vec<Option<u32>>,
}

impl ClassLookup for Classes {
    fn count(&self) -> u32 {
        self.names.len() as u32
    }
    fn name(&self, class: u32) -> Option<&str> {
        self.names.get(class as usize).copied()
    }
    fn superclass(&self, class: u32) -> Option<u32> {
        self.supers.get(class as usize).copied().flatten()
    }
    fn loader_edge(&self, _class: u32) -> Option<usize> {
        Some(1)
    }
    fn class_loader_class(&self) -> Option<u32> {
        Some(1)
    }
}

/// A heap under construction. Class objects (ids `0..classes`) point at `java.lang.Class` and
/// at a loader (the first object made with [`Heap::loader`], else nothing).
struct Heap {
    classes: Classes,
    edges: Vec<Vec<u32>>,
    shallow: Vec<u32>,
    roots: Vec<GcRootEntry>,
    locals: Vec<ThreadLocal>,
}

const CLASS: u32 = 0;
const LOADER: u32 = 1;

impl Heap {
    fn new(names: &[&'static str]) -> Self {
        let mut all = vec!["java.lang.Class", "java.lang.ClassLoader"];
        all.extend_from_slice(names);
        let n = all.len();
        Self {
            classes: Classes {
                names: all,
                supers: vec![None; n],
            },
            edges: vec![vec![CLASS]; n],
            shallow: vec![0; n],
            roots: Vec::new(),
            locals: Vec::new(),
        }
    }

    /// Class index of the test's `i`-th class name.
    fn class(i: u32) -> u32 {
        i + 2
    }

    fn obj(&mut self, class: u32, shallow: u32, refs: &[u32]) -> u32 {
        let id = self.edges.len() as u32;
        let mut e = vec![class];
        e.extend_from_slice(refs);
        self.edges.push(e);
        self.shallow.push(shallow);
        id
    }

    fn link(&mut self, from: u32, to: u32) {
        self.edges[from as usize].push(to);
    }

    fn root(&mut self, object: u32, kind: GcRootKind) {
        self.roots.push(GcRootEntry {
            object,
            kind,
            thread_serial: (kind == GcRootKind::ThreadObject).then_some(1),
            frame: None,
        });
    }

    /// A thread-local root: an edge from `thread` to `object`, recorded as the report sees it.
    fn local(&mut self, thread: u32, object: u32, frame: Option<u32>) {
        self.link(thread, object);
        self.locals.push(ThreadLocal {
            thread,
            object,
            kind: GcRootKind::JavaFrame,
            thread_serial: 1,
            frame,
        });
    }

    fn build(self) -> Built {
        let degree: Vec<u32> = self.edges.iter().map(|e| e.len() as u32).collect();
        let offsets = Offsets::from_degrees(&degree).unwrap();
        let targets: Vec<u32> = self.edges.concat();
        let roots: Vec<u32> = self.roots.iter().map(|r| r.object).collect();
        let dom = {
            let csr = Csr::new(offsets.view(), &targets).unwrap();
            dominance(
                csr,
                &self.shallow,
                &roots,
                Backing::Heap,
                Tuning::default(),
                &verne_store::Outputs::ram(),
                &verne_graph::dominance::OutputNames::default(),
                &mut |_| {},
            )
            .unwrap()
        };
        let mut reachable_bytes = 0;
        let mut unreachable = (0, 0);
        for (i, &s) in self.shallow.iter().enumerate() {
            if dom.dom_pos[i] == verne_graph::NONE {
                unreachable.0 += 1;
                unreachable.1 += u64::from(s);
            } else {
                reachable_bytes += u64::from(s);
            }
        }
        Built {
            heap: self,
            offsets,
            targets,
            dom,
            reachable_bytes,
            unreachable,
        }
    }
}

struct Built {
    heap: Heap,
    offsets: Offsets,
    targets: Vec<u32>,
    dom: Dominance<'static>,
    reachable_bytes: u64,
    unreachable: (u64, u64),
}

impl Built {
    fn view(&self) -> HeapView<'_> {
        HeapView {
            outbound: Csr::new(self.offsets.view(), &self.targets).unwrap(),
            inbound: Csr::new(self.dom.in_offsets.view(), &self.dom.in_sources).unwrap(),
            shallow: &self.heap.shallow,
            shallow_overflow: &[],
            idom: &self.dom.idom,
            retained: &self.dom.retained,
            subtree: &self.dom.subtree,
            dom_pos: &self.dom.dom_pos,
            dom_order: &self.dom.dom_order,
            classes: &self.heap.classes,
            roots: &self.heap.roots,
            thread_locals: &self.heap.locals,
            reachable_bytes: self.reachable_bytes,
            unreachable_objects: self.unreachable.0,
            unreachable_bytes: self.unreachable.1,
        }
        .checked()
        .unwrap()
    }
}

fn report<'a>(view: &HeapView<'a>, names: &'a ThreadNames, threshold: f64) -> Report<'a> {
    analyze(
        view,
        None,
        names,
        &Options {
            threshold_percent: threshold,
            ..Options::default()
        },
    )
}

/// `count` objects of `class`, `size` bytes each, all held by `holder`.
fn fan(h: &mut Heap, holder: u32, class: u32, count: u32, size: u32) {
    for _ in 0..count {
        let x = h.obj(class, size, &[]);
        h.link(holder, x);
    }
}

#[test]
fn threshold_bytes_rounds_up() {
    assert_eq!(threshold_bytes(1000, 10.0), 100);
    assert_eq!(threshold_bytes(1001, 10.0), 101);
    assert_eq!(threshold_bytes(1000, 100.0), 1000);
    assert_eq!(threshold_bytes(0, 10.0), 0);
    assert_eq!(threshold_bytes(1000, 250.0), 1000);
}

/// A cache of 90 small entries (plus itself) and 10 independent small objects.
fn single() -> Built {
    let mut h = Heap::new(&["app.Cache", "app.Entry", "app.Small"]);
    let cache = h.obj(Heap::class(0), 10, &[]);
    fan(&mut h, cache, Heap::class(1), 90, 10);
    h.root(cache, GcRootKind::JniGlobal);
    for _ in 0..10 {
        let s = h.obj(Heap::class(2), 10, &[]);
        h.root(s, GcRootKind::JniGlobal);
    }
    h.build()
}

#[test]
fn single_suspect() {
    let b = single();
    let v = b.view();
    assert_eq!(v.reachable_bytes, 1010);
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    assert_eq!(r.suspects.len(), 1);
    let s = &r.suspects[0];
    assert_eq!(s.kind, SuspectKind::Object);
    let o = s.object.unwrap();
    assert_eq!(o.class, "app.Cache");
    assert_eq!(s.retained_bytes, 910);
    // The cache fans out: it is its own accumulation point.
    assert_eq!(s.accumulation.depth, 0);
    assert_eq!(s.accumulation.point.id, o.id);
    let holds = &s.accumulation.holds;
    assert_eq!(holds[0].class, "app.Entry");
    assert_eq!(holds[0].objects, 90);
    assert_eq!(holds[0].shallow_bytes, 900);
    assert_eq!(holds[1].class, "app.Cache");
    // It is a root itself.
    assert_eq!(s.kept_alive_by.status, PathStatus::Found);
    assert_eq!(s.kept_alive_by.path.len(), 1);
    assert_eq!(s.kept_alive_by.root_kinds, ["jni_global"]);
    let verdict = Verdict(&r).to_string();
    assert!(verdict.contains("app.Cache"), "{verdict}");
    assert!(verdict.contains("GC root (jni_global)"), "{verdict}");
    // Top consumers: the cache first.
    assert_eq!(r.top_objects[0].id, o.id);
    assert_eq!(r.top_classes[0].class, "app.Cache");
    // The cache, the 10 small objects, java.lang.Class and the class of the small objects (the
    // other classes are dominated by the cache or unreachable).
    assert_eq!(r.summary.top_level_objects, 13);
}

#[test]
fn no_suspect_above_a_high_threshold() {
    let b = single();
    let v = b.view();
    let names = ThreadNames::none();
    let r = report(&v, &names, 95.0);
    assert_eq!(r.suspects.len(), 0);
    let verdict = Verdict(&r).to_string();
    assert!(
        verdict.starts_with("No single retainer holds 95%"),
        "{verdict}"
    );
    assert!(verdict.contains("app.Cache"), "{verdict}");
}

#[test]
fn threshold_is_inclusive() {
    // Total 1000 bytes: one object retaining exactly 100, one exactly 99.
    let mut h = Heap::new(&["app.A", "app.B", "app.Rest"]);
    let a = h.obj(Heap::class(0), 100, &[]);
    let b = h.obj(Heap::class(1), 99, &[]);
    let rest = h.obj(Heap::class(2), 801, &[]);
    for x in [a, b, rest] {
        h.root(x, GcRootKind::JniGlobal);
    }
    let built = h.build();
    let v = built.view();
    assert_eq!(v.reachable_bytes, 1000);
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    let ids: Vec<u32> = r.suspects.iter().map(|s| s.object.unwrap().id).collect();
    assert_eq!(ids, [rest, a]);
    assert_eq!(r.threshold_bytes, 100);
    // Just above: only the rest.
    let r = report(&v, &names, 10.01);
    assert_eq!(r.suspects.len(), 1);
}

#[test]
fn group_suspect_counts_outermost_instances() {
    // 6 top-level sessions of 60 bytes each (36%), none alone at 10%; one session is nested in
    // another, so it must not be counted twice. 640 bytes of other things.
    let mut h = Heap::new(&["app.Session", "app.Data", "app.Other"]);
    let mut sessions = Vec::new();
    for _ in 0..6 {
        let s = h.obj(Heap::class(0), 10, &[]);
        fan(&mut h, s, Heap::class(1), 5, 10);
        h.root(s, GcRootKind::JniGlobal);
        sessions.push(s);
    }
    let inner = h.obj(Heap::class(0), 10, &[]);
    h.link(sessions[0], inner);
    for _ in 0..64 {
        let o = h.obj(Heap::class(2), 10, &[]);
        h.root(o, GcRootKind::JniGlobal);
    }
    let b = h.build();
    let v = b.view();
    assert_eq!(v.reachable_bytes, 6 * 60 + 10 + 640);
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    // app.Other: 64 top-level instances, 640 bytes = 63%: also a group. app.Data (30 instances,
    // 29%) is inside the sessions: not a group of its own.
    let groups: Vec<&str> = r.suspects.iter().map(|s| s.group.unwrap().class).collect();
    assert_eq!(groups, ["app.Other", "app.Session"]);
    // Without the sessions' shadow, app.Data would count.
    let data = r
        .top_classes
        .iter()
        .find(|c| c.class == "app.Data")
        .unwrap();
    assert_eq!((data.instances, data.retained_bytes), (30, 300));
    let g = r
        .suspects
        .iter()
        .find(|s| s.group.is_some_and(|g| g.class == "app.Session"))
        .unwrap();
    assert_eq!(g.kind, SuspectKind::ClassGroup);
    let group = g.group.unwrap();
    assert_eq!(group.instances, 6);
    assert_eq!(g.retained_bytes, 370);
    assert_eq!(group.largest.id, sessions[0]);
    assert_eq!(group.largest.retained_bytes, 70);
    assert_eq!(g.accumulation.point.id, sessions[0]);
    assert_eq!(g.accumulation.holds[0].class, "app.Data");
    // The class table agrees.
    let row = r
        .top_classes
        .iter()
        .find(|c| c.class == "app.Session")
        .unwrap();
    assert_eq!((row.instances, row.retained_bytes), (6, 370));
}

#[test]
fn groups_exclude_single_suspects() {
    // A holder retaining 50% holds 50 small items; 50 more items are top-level. The group of
    // items counts only the outside ones.
    let mut h = Heap::new(&["app.Holder", "app.Item"]);
    let holder = h.obj(Heap::class(0), 0, &[]);
    fan(&mut h, holder, Heap::class(1), 50, 10);
    h.root(holder, GcRootKind::JniGlobal);
    for _ in 0..50 {
        let x = h.obj(Heap::class(1), 10, &[]);
        h.root(x, GcRootKind::JniGlobal);
    }
    let b = h.build();
    let v = b.view();
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    assert_eq!(r.suspects.len(), 2);
    let g = r.suspects.iter().find(|s| s.group.is_some()).unwrap();
    assert_eq!(g.group.unwrap().instances, 50);
    assert_eq!(g.retained_bytes, 500);
    let row = r
        .top_classes
        .iter()
        .find(|c| c.class == "app.Item")
        .unwrap();
    assert_eq!(row.instances, 100);
}

#[test]
fn accumulation_at_depth() {
    // root -> wrapper -> wrapper -> map -> 10 values of 100 bytes, and a small sibling at each
    // wrapper.
    let mut h = Heap::new(&["app.Wrapper", "app.Map", "app.Value", "app.Small"]);
    let w1 = h.obj(Heap::class(0), 8, &[]);
    let w2 = h.obj(Heap::class(0), 8, &[]);
    let map = h.obj(Heap::class(1), 16, &[]);
    h.link(w1, w2);
    h.link(w2, map);
    fan(&mut h, map, Heap::class(2), 10, 100);
    fan(&mut h, w1, Heap::class(3), 1, 4);
    fan(&mut h, w2, Heap::class(3), 1, 4);
    h.root(w1, GcRootKind::StickyClass);
    let b = h.build();
    let v = b.view();
    let a = accumulation(&v, w1, &Options::default());
    assert_eq!(a.point.id, map);
    assert_eq!(a.depth, 2);
    assert!(a.linked_run.is_none());
    let chain: Vec<u32> = a.chain.iter().map(|l| l.object.id).collect();
    assert_eq!(chain, [w1, w2, map]);
    assert_eq!(a.holds[0].class, "app.Value");
    assert_eq!(a.holds[0].objects, 10);
    assert!((a.holds[0].percent - 100.0 * 1000.0 / 1016.0).abs() < 1e-9);
}

#[test]
fn accumulation_stops_where_the_memory_splits() {
    // A holder with two children of 55% and 45%: no child keeps 70%.
    let mut h = Heap::new(&["app.Holder", "app.Part", "app.Leaf"]);
    let holder = h.obj(Heap::class(0), 0, &[]);
    let p1 = h.obj(Heap::class(1), 0, &[]);
    let p2 = h.obj(Heap::class(1), 0, &[]);
    h.link(holder, p1);
    h.link(holder, p2);
    fan(&mut h, p1, Heap::class(2), 55, 1);
    fan(&mut h, p2, Heap::class(2), 45, 1);
    h.root(holder, GcRootKind::JniGlobal);
    let b = h.build();
    let v = b.view();
    let a = accumulation(&v, holder, &Options::default());
    assert_eq!((a.point.id, a.depth), (holder, 0));
    // With a lower ratio the descent goes on into the larger part.
    let a = accumulation(
        &v,
        holder,
        &Options {
            accumulation_ratio: 0.5,
            ..Options::default()
        },
    );
    assert_eq!((a.point.id, a.depth), (p1, 1));
}

#[test]
fn accumulation_on_a_long_chain() {
    // A list object -> 1,000 nodes, each dominating the next, 24 bytes each.
    let mut h = Heap::new(&["app.List", "app.Node"]);
    let list = h.obj(Heap::class(0), 16, &[]);
    let mut prev = list;
    let mut first = None;
    for _ in 0..1000 {
        let n = h.obj(Heap::class(1), 24, &[]);
        h.link(prev, n);
        first.get_or_insert(n);
        prev = n;
    }
    h.root(list, GcRootKind::JniGlobal);
    let b = h.build();
    let v = b.view();
    let opts = Options::default();
    let a = accumulation(&v, list, &opts);
    let head = first.unwrap();
    assert_eq!(a.point.id, head);
    assert_eq!(a.depth, 1);
    let run = a.linked_run.unwrap();
    assert_eq!((run.class, run.objects), ("app.Node", 1000));
    // The collapsed chain: the list and the head.
    assert_eq!(a.chain.len(), 2);
    // A short chain is not a run: 4 nodes under a fan-out point.
    let mut h = Heap::new(&["app.List", "app.Node", "app.Value"]);
    let list = h.obj(Heap::class(0), 16, &[]);
    let mut prev = list;
    for _ in 0..4 {
        let n = h.obj(Heap::class(1), 24, &[]);
        h.link(prev, n);
        prev = n;
    }
    fan(&mut h, prev, Heap::class(2), 100, 100);
    h.root(list, GcRootKind::JniGlobal);
    let b = h.build();
    let v = b.view();
    let a = accumulation(&v, list, &opts);
    assert!(a.linked_run.is_none());
    assert_eq!((a.point.id, a.depth), (prev, 4));
    // The chain is collapsed to `chain_rows` objects, ends kept.
    let a = accumulation(
        &v,
        list,
        &Options {
            chain_rows: 3,
            ..opts
        },
    );
    assert_eq!(a.chain.len(), 3);
    assert_eq!(a.chain[0].object.id, list);
    assert_eq!(a.chain[2].object.id, prev);
}

#[test]
fn path_through_a_thread_frame() {
    // A thread holds a buffer in frame 2; a cache object refers to it too, but the cache is
    // reached from a root only through two more objects, so the thread's path is shorter.
    let mut h = Heap::new(&["java.lang.Thread", "app.Buffer", "app.Link"]);
    let thread = h.obj(Heap::class(0), 100, &[]);
    h.root(thread, GcRootKind::ThreadObject);
    let buffer = h.obj(Heap::class(1), 1000, &[]);
    h.local(thread, buffer, Some(2));
    let l0 = h.obj(Heap::class(2), 8, &[]);
    let l1 = h.obj(Heap::class(2), 8, &[]);
    let l2 = h.obj(Heap::class(2), 8, &[buffer]);
    h.link(l0, l1);
    h.link(l1, l2);
    h.root(l0, GcRootKind::JniGlobal);
    let b = h.build();
    let v = b.view();
    let (status, path) = path_to_gc_root(&v, buffer, 1000);
    assert_eq!(status, PathStatus::Found);
    assert_eq!(path, [thread, buffer]);
    // The buffer is held by two roots' subtrees: it is top-level and a suspect.
    let names =
        ThreadNames::resolve(&[thread], |_| Ok::<_, ()>(Some("worker".to_owned()))).unwrap();
    let r = report(&v, &names, 50.0);
    let s = &r.suspects[0];
    assert_eq!(s.object.unwrap().id, buffer);
    let t = s.kept_alive_by.thread.unwrap();
    assert_eq!(t.name, Some("worker"));
    assert_eq!(t.root_kind, Some("java_frame"));
    assert!(t.frame.is_none(), "no stack metadata in this test");
    assert_eq!(r.threads.len(), 1);
    assert_eq!(r.threads[0].object.kind, ObjectKind::Thread);
    assert!(r.threads[0].detailed);
    assert_eq!(r.threads[0].other_locals.len(), 1);
    assert!(!r.threads[0].other_locals[0].dominated_by_thread);
    // The search limit is reported as such.
    let (status, path) = path_to_gc_root(&v, l2, 10);
    assert_eq!((status, path), (PathStatus::Found, vec![l0, l1, l2]));
    let (status, path) = path_to_gc_root(&v, l2, 2);
    assert_eq!(status, PathStatus::SearchLimit);
    assert_eq!(path.len(), 0);
}

#[test]
fn thread_suspect_and_class_loader() {
    // A thread retaining most of the heap through a local; a class whose loader is an instance
    // of a ClassLoader subclass.
    let mut h = Heap::new(&["java.lang.Thread", "app.Big", "app.Loader", "app.Thing"]);
    h.classes.supers[Heap::class(2) as usize] = Some(LOADER);
    let loader = h.obj(Heap::class(2), 40, &[]);
    h.link(Heap::class(3), loader);
    let thing = h.obj(Heap::class(3), 10, &[]);
    h.root(thing, GcRootKind::JniGlobal);
    h.root(Heap::class(3), GcRootKind::StickyClass);
    let thread = h.obj(Heap::class(0), 100, &[]);
    h.root(thread, GcRootKind::ThreadObject);
    let big = h.obj(Heap::class(1), 10_000, &[]);
    h.local(thread, big, None);
    let b = h.build();
    let v = b.view();
    assert_eq!(v.loader_of(Heap::class(3)), Some(loader));
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    let s = &r.suspects[0];
    assert_eq!(s.kind, SuspectKind::Thread);
    assert_eq!(s.object.unwrap().id, thread);
    assert!(r.threads[0].is_suspect);
    assert_eq!(s.accumulation.point.id, big);
    // The loader shows as one.
    let names = ThreadNames::none();
    let ctx_threads = crate::thread_objects(&v);
    assert_eq!(ctx_threads, [thread]);
    let class_suspect = r
        .top_objects
        .iter()
        .find(|o| o.id == Heap::class(3))
        .unwrap();
    assert_eq!(class_suspect.kind, ObjectKind::Class);
    assert_eq!(class_suspect.describes, Some("app.Thing"));
    let r = report(&v, &names, 0.1);
    let c = r
        .suspects
        .iter()
        .find(|s| s.object.is_some_and(|o| o.id == Heap::class(3)))
        .unwrap();
    let l = c.kept_alive_by.class_loader.unwrap();
    assert_eq!((l.id, l.kind), (loader, ObjectKind::ClassLoader));
}

#[test]
fn chunked_totals_match_one_chunk() {
    // Nested same-class objects across chunk boundaries.
    let mut h = Heap::new(&["app.A", "app.B"]);
    let mut prev = None;
    for i in 0..200u32 {
        let x = h.obj(Heap::class(i % 2), 1 + i % 7, &[]);
        match prev {
            Some(p) if i % 13 != 0 => h.link(p, x),
            _ => h.root(x, GcRootKind::JniGlobal),
        }
        fan(&mut h, x, Heap::class((i / 3) % 2), 2, 3);
        prev = Some(x);
    }
    let b = h.build();
    let v = b.view();
    let top: Vec<u32> = v.top_level().collect();
    let mut excluded = vec![top[1]];
    excluded.sort_unstable();
    let subtrees = [top[0], top[2]];
    let (one, b1) = class_totals_in(&v, &excluded, &subtrees, 1);
    for chunks in [2, 3, 7, 50, 1000] {
        let (many, bm) = class_totals_in(&v, &excluded, &subtrees, chunks);
        assert_eq!(one.retained, many.retained, "{chunks}");
        assert_eq!(one.instances, many.instances, "{chunks}");
        assert_eq!(one.outside_retained, many.outside_retained, "{chunks}");
        assert_eq!(b1, bm, "{chunks}");
    }
    // The group walk too.
    let ranked = [Heap::class(1), Heap::class(0)];
    for shadows in [[true, true], [false, true], [true, false]] {
        let one = group_totals_in(&v, &excluded, &ranked, &shadows, 1);
        for chunks in [2, 3, 7, 50, 1000] {
            assert_eq!(
                one,
                group_totals_in(&v, &excluded, &ranked, &shadows, chunks)
            );
        }
    }
    // Without shadows, the group walk gives the class walk's outside totals.
    let g = group_totals_in(&v, &excluded, &ranked, &[false, false], 1);
    assert_eq!(g.retained[0], one.outside_retained[Heap::class(1) as usize]);
    assert_eq!(g.retained[1], one.outside_retained[Heap::class(0) as usize]);
    // The id-order breakdowns agree with the walk.
    assert_eq!(breakdowns(&v, &subtrees), b1);
    // Top-level subtrees cover every reachable object.
    let covered: u64 = top.iter().map(|&t| u64::from(v.subtree_of(t))).sum();
    assert_eq!(covered, u64::from(v.reachable()));
}

#[test]
fn text_report_renders() {
    let b = single();
    let v = b.view();
    let names = ThreadNames::none();
    let r = report(&v, &names, 10.0);
    let text = TextReport::new(&r).to_string();
    for section in [
        "Verdict\n",
        "\nSummary\n",
        "\nSuspects (at least 10% of the reachable heap, 101 B)\n",
        "\nThreads (0, largest retained size first)\n",
        "\nTop classes by retained size",
        "\nTop top-level objects by retained size\n",
    ] {
        assert!(text.contains(section), "{section:?} in\n{text}");
    }
    assert!(!text.contains('\u{1b}'), "no escape codes");
}

#[test]
fn json_matches_the_documented_structure() {
    let b = single();
    let v = b.view();
    let names = ThreadNames::none();
    for threshold in [10.0, 95.0] {
        let r = report(&v, &names, threshold);
        validate_json(&serde_json::to_value(&r).unwrap());
    }
    // A report with a thread, a group, a chain and a class loader.
    let mut h = Heap::new(&["java.lang.Thread", "app.Node", "app.Loader", "app.Thing"]);
    h.classes.supers[Heap::class(2) as usize] = Some(LOADER);
    let loader = h.obj(Heap::class(2), 40, &[]);
    h.link(Heap::class(3), loader);
    let thread = h.obj(Heap::class(0), 100, &[]);
    h.root(thread, GcRootKind::ThreadObject);
    let mut prev = thread;
    for i in 0..100 {
        let n = h.obj(Heap::class(1), 24, &[]);
        if i == 0 {
            h.local(thread, n, Some(0));
        } else {
            h.link(prev, n);
        }
        prev = n;
    }
    for _ in 0..30 {
        let t = h.obj(Heap::class(3), 10, &[]);
        h.root(t, GcRootKind::JniGlobal);
    }
    let b = h.build();
    let v = b.view();
    let names = ThreadNames::resolve(&[thread], |_| Ok::<_, ()>(Some("t".to_owned()))).unwrap();
    let r = report(&v, &names, 5.0);
    assert!(r.suspects.iter().any(|s| s.group.is_some()));
    assert!(
        r.suspects
            .iter()
            .any(|s| s.accumulation.linked_run.is_some())
    );
    let value = serde_json::to_value(&r).unwrap();
    assert_eq!(value["format"], crate::FORMAT);
    validate_json(&value);
}

#[test]
fn instances_dominator_chain_and_root_kinds() {
    // root -> a (A) -> b (B) -> c (A); d (A) unreachable.
    let mut h = Heap::new(&["A", "B"]);
    let (ca, cb) = (Heap::class(0), Heap::class(1));
    let c = h.obj(ca, 10, &[]);
    let b = h.obj(cb, 20, &[c]);
    let a = h.obj(ca, 30, &[b]);
    let d = h.obj(ca, 40, &[]);
    h.root(a, GcRootKind::StickyClass);
    h.root(a, GcRootKind::JniGlobal);
    let built = h.build();
    let v = built.view();
    assert_eq!(crate::instances_of(&v, ca), vec![c, a, d]);
    assert_eq!(crate::instances_of(&v, cb), vec![b]);
    let mut ids = vec![c, a, d];
    crate::sort_by_retained(&v, &mut ids);
    // d is unreachable (retained 0), so last.
    assert_eq!(ids, vec![a, c, d]);
    assert_eq!(crate::dominator_chain(&v, c), Some(vec![a, b, c]));
    assert_eq!(crate::dominator_chain(&v, a), Some(vec![a]));
    assert_eq!(crate::dominator_chain(&v, d), None);
    assert_eq!(crate::root_kinds(&v, a).len(), 2);
    assert_eq!(crate::root_kinds(&v, b), Vec::<&str>::new());
}

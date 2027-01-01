//! Checks the raw graph of the `target/fixtures/graph-*.hprof` dumps against their
//! `*.expected.json` (class and instance counts, reachability, array lengths and elements,
//! the objects owned by named structures, and thread-local roots), and the full pipeline's
//! dominators and retained sets against the expectations verified with Eclipse MAT
//! (`dominators`, and `idom`, `retained_objects` and `retained_by_class` under `roots`).
//!
//! The dumps are generated, not checked in, so the test is ignored by default:
//! `cargo test -p verne-index --release --test fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::print_stdout
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;

use serde_json::Value as Json;
use verne_hprof::{BasicType, SubRecord, SubRecords};
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_index::verne_graph::{NONE, VIRTUAL_ROOT};
use verne_index::{
    FrontEnd, FrontOptions, HeapIndex, IndexOptions, Scan, build_index, build_raw_graph, scan,
};
use verne_store::index::Stage;
use verne_store::{DumpSource, FileSource, Fingerprint};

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

/// What the test needs beyond the graph, from a walk of the dump with the parser.
struct Fixture {
    fe: FrontEnd<'static>,
    scan: Scan,
    offsets: Vec<u64>,
    /// Class index of every non-class object, from its first edge.
    class_of: HashMap<u32, u32>,
    /// `int id` field of `fixture.*` instances.
    ids: HashMap<u32, i32>,
    /// Array lengths.
    lengths: HashMap<u32, u32>,
}

impl Fixture {
    fn load(path: &std::path::Path) -> Self {
        let src = FileSource::open(path).unwrap();
        let s = scan(&src).unwrap();
        let fe = build_raw_graph(&src, &s, &FrontOptions::default()).unwrap();
        let offsets = fe.graph.offsets();
        let mut f = Self {
            fe,
            scan: s,
            offsets,
            class_of: HashMap::new(),
            ids: HashMap::new(),
            lengths: HashMap::new(),
        };
        f.walk(&src);
        f
    }

    fn edges(&self, id: u32) -> &[u32] {
        let (a, b) = (self.offsets[id as usize], self.offsets[id as usize + 1]);
        &self.fe.graph.targets()[a as usize..b as usize]
    }

    fn class_name(&self, class: u32) -> &str {
        &self.fe.classes.get(class).unwrap().name
    }

    fn string(&self, id: u64) -> String {
        String::from_utf8_lossy(self.scan.strings.get(id).unwrap_or_default()).into_owned()
    }

    /// Byte offset of the int field `id` in instances of `class` (HPROF order: own fields,
    /// then each superclass's).
    fn id_offset(&self, class: u32) -> Option<usize> {
        let id_size = self.fe.layout.id_size;
        let mut offset = 0usize;
        let mut cur = Some(class);
        while let Some(c) = cur.and_then(|i| self.fe.classes.get(i)) {
            for fd in &c.fields {
                if fd.ty == BasicType::Int && self.string(fd.name_id) == "id" {
                    return Some(offset);
                }
                offset += usize::from(fd.ty.size(id_size));
            }
            cur = c.super_index;
        }
        None
    }

    fn walk(&mut self, src: &FileSource) {
        let id_size = self.fe.layout.id_size;
        let mut id_offsets: HashMap<u32, Option<usize>> = HashMap::new();
        let mut walked = 0u64;
        for seg in &self.scan.segments {
            let mut body = vec![0u8; usize::try_from(seg.body_len).unwrap()];
            src.read_exact_at(seg.body_offset, &mut body).unwrap();
            for rec in SubRecords::new(&body, id_size) {
                let (_, rec) = rec.unwrap();
                let (object, class) = match rec {
                    SubRecord::Instance(i) => {
                        let raw = self.fe.index.raw_id(i.object_id).unwrap();
                        let class = self.fe.index.class_index(i.class_id).unwrap();
                        let off = *id_offsets.entry(class).or_insert_with(|| {
                            if self.class_name(class).starts_with("fixture.") {
                                self.id_offset(class)
                            } else {
                                None
                            }
                        });
                        if let Some(o) = off {
                            let b: [u8; 4] = i.field_bytes[o..o + 4].try_into().unwrap();
                            self.ids.insert(raw, i32::from_be_bytes(b));
                        }
                        (raw, class)
                    }
                    SubRecord::ObjectArray(a) => {
                        let raw = self.fe.index.raw_id(a.array_id).unwrap();
                        let n = u32::try_from(a.elements.len_u64()).unwrap();
                        self.lengths.insert(raw, n);
                        (raw, self.fe.index.class_index(a.array_class_id).unwrap())
                    }
                    SubRecord::PrimitiveArray(a) => {
                        let raw = self.fe.index.raw_id(a.array_id).unwrap();
                        self.lengths.insert(raw, a.length);
                        let class = self
                            .fe
                            .classes
                            .primitive_array_class(a.element_type)
                            .unwrap();
                        (raw, class)
                    }
                    SubRecord::ClassDump(_)
                    | SubRecord::GcRoot(_)
                    | SubRecord::PrimitiveArrayNoData { .. }
                    | SubRecord::HeapDumpInfo { .. } => continue,
                };
                walked += 1;
                // The class pseudo-reference is every object's first edge.
                assert_eq!(self.edges(object).first(), Some(&class), "object {object}");
                self.class_of.insert(object, class);
            }
        }
        assert_eq!(walked, self.fe.counts.non_class_objects());
    }

    /// Objects reachable from the GC roots over every edge (thread locals are edges of their
    /// thread objects).
    fn reachable(&self) -> Vec<bool> {
        let n = self.fe.index.len() as usize;
        let mut seen = vec![false; n];
        let mut queue: VecDeque<u32> = VecDeque::new();
        for r in &self.fe.roots.entries {
            if !seen[r.object as usize] {
                seen[r.object as usize] = true;
                queue.push_back(r.object);
            }
        }
        while let Some(x) = queue.pop_front() {
            for &y in self.edges(x) {
                if !seen[y as usize] {
                    seen[y as usize] = true;
                    queue.push_back(y);
                }
            }
        }
        seen
    }

    /// The object of `select` ({"class", "id"}).
    fn by_id(&self, class: &str, id: i64) -> u32 {
        let hits: Vec<u32> = self
            .ids
            .iter()
            .filter(|(o, v)| i64::from(**v) == id && self.class_name(self.class_of[o]) == class)
            .map(|(o, _)| *o)
            .collect();
        assert_eq!(hits.len(), 1, "{class} id {id}: {hits:?}");
        hits[0]
    }

    fn describe(&self, o: u32) -> (String, Option<i32>) {
        (
            self.class_name(self.class_of[&o]).to_owned(),
            self.ids.get(&o).copied(),
        )
    }
}

fn expect_obj(j: &Json) -> (String, Option<i32>) {
    (
        j["class"].as_str().unwrap().to_owned(),
        j["id"].as_i64().map(|v| i32::try_from(v).unwrap()),
    )
}

fn check_variant(variant: &str) -> Vec<String> {
    let dir = fixture_dir();
    let expected: Json = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("graph-{variant}.expected.json"))).unwrap(),
    )
    .unwrap();
    let f = Fixture::load(&dir.join(format!("graph-{variant}.hprof")));
    let fe = &f.fe;
    let mut notes = Vec::new();
    let mut fails = Vec::new();

    assert_eq!(u64::from(fe.index.len()), fe.counts.objects() + 1);
    assert_eq!(
        fe.graph.edge_count(),
        fe.graph.degree().iter().map(|&d| u64::from(d)).sum::<u64>()
    );

    // Classes: number of classes per name, exact-class instance counts, reachable instances.
    let reachable = f.reachable();
    let mut per_class: HashMap<u32, (u64, u64)> = HashMap::new();
    for (&o, &c) in &f.class_of {
        let e = per_class.entry(c).or_default();
        e.0 += 1;
        e.1 += u64::from(reachable[o as usize]);
    }
    let mut checked_classes = 0;
    for (name, exp) in expected["classes"].as_object().unwrap() {
        let idx: Vec<u32> = fe.classes.by_name(name).collect();
        let want = exp["classes"].as_u64().unwrap();
        if u64::try_from(idx.len()).unwrap() != want {
            fails.push(format!("{name}: {} classes, expected {want}", idx.len()));
            continue;
        }
        let (inst, reach) = idx.iter().fold((0, 0), |acc, c| {
            let v = per_class.get(c).copied().unwrap_or_default();
            (acc.0 + v.0, acc.1 + v.1)
        });
        let wi = exp["instances_in_dump"].as_u64().unwrap();
        let hist: u64 = idx.iter().map(|&c| fe.graph.histogram.instances(c)).sum();
        if hist != wi {
            fails.push(format!("{name}: histogram {hist} instances, expected {wi}"));
        }
        let wr = exp["reachable_instances"].as_u64().unwrap();
        if (inst, reach) != (wi, wr) {
            fails.push(format!(
                "{name}: instances {inst} reachable {reach}, expected {wi} / {wr}"
            ));
        }
        checked_classes += 1;
    }
    // Same-named classes from two loaders keep their own instances.
    let dup: BTreeSet<Vec<i32>> = fe
        .classes
        .by_name("fixture.DupName")
        .map(|c| {
            let mut ids: Vec<i32> = f
                .class_of
                .iter()
                .filter(|(_, k)| **k == c)
                .map(|(o, _)| f.ids[o])
                .collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    assert_eq!(dup, BTreeSet::from([vec![1], vec![2]]));

    // Named structures: the objects fixture.Roots' static fields refer to.
    let roots_class = {
        let v: Vec<u32> = fe.classes.by_name("fixture.Roots").collect();
        assert_eq!(v.len(), 1);
        fe.classes.get(v[0]).unwrap()
    };
    let mut checked_roots = 0;
    for (key, exp) in expected["roots"].as_object().unwrap() {
        let field = key.strip_prefix("fixture.Roots.").unwrap();
        let st = roots_class
            .statics
            .iter()
            .find(|s| f.string(s.name_id) == field)
            .unwrap_or_else(|| panic!("no static {field}"));
        if st.value == 0 {
            assert!(exp.get("class").is_none(), "{key} is null in the dump");
            continue;
        }
        let target = fe.index.raw_id(st.value).unwrap();
        let (class, id) = f.describe(target);
        if let Some(c) = exp["class"].as_str() {
            assert_eq!(class, c, "{key}");
        }
        if let Some(want) = exp["id"].as_i64() {
            assert_eq!(id.map(i64::from), Some(want), "{key}");
        }
        if let Some(want) = exp["length"].as_u64() {
            assert_eq!(
                f.lengths.get(&target).copied().map(u64::from),
                Some(want),
                "{key}"
            );
        }
        if let Some(els) = exp["elements"].as_array() {
            let got: Vec<(String, Option<i32>)> = f.edges(target)[1..]
                .iter()
                .map(|&o| f.describe(o))
                .collect();
            let want: Vec<(String, Option<i32>)> = els.iter().map(expect_obj).collect();
            assert_eq!(got, want, "{key}");
        }
        if let Some(want) = exp["non_null"].as_u64() {
            assert_eq!(f.edges(target).len() as u64 - 1, want, "{key}");
        }
        if let Some(want) = exp["row_length"].as_u64() {
            for &row in &f.edges(target)[1..] {
                assert_eq!(f.lengths[&row], u32::try_from(want).unwrap(), "{key}");
            }
        }
        if let Some(rbc) = exp["retained_by_class"].as_object() {
            // Owned structure: everything reachable from the target through objects of the
            // listed classes (class objects excluded).
            let allowed: BTreeSet<&str> = rbc.keys().map(String::as_str).collect();
            let mut seen = BTreeSet::from([target]);
            let mut queue = VecDeque::from([target]);
            let mut got: BTreeMap<String, u64> = BTreeMap::new();
            while let Some(x) = queue.pop_front() {
                *got.entry(f.describe(x).0).or_default() += 1;
                for &y in &f.edges(x)[1..] {
                    if y < fe.index.class_count() || y == fe.index.system_loader() {
                        continue;
                    }
                    if allowed.contains(f.describe(y).0.as_str()) && seen.insert(y) {
                        queue.push_back(y);
                    }
                }
            }
            let want: BTreeMap<String, u64> = rbc
                .iter()
                .map(|(k, v)| (k.clone(), v.as_u64().unwrap()))
                .collect();
            if got != want {
                if field == "CYCLE2_ENTRY" {
                    notes.push(format!(
                        "{key}: reachable {got:?}, retained {want:?} (idom is the root)"
                    ));
                } else {
                    fails.push(format!("{key}: reachable {got:?}, retained {want:?}"));
                }
            }
        }
        checked_roots += 1;
    }

    // Threads: the fixture.* objects of a worker's Java frames are its thread-local edges.
    let mut checked_threads = 0;
    for t in expected["threads"].as_array().unwrap() {
        let thread = f.by_id(t["class"].as_str().unwrap(), t["id"].as_i64().unwrap());
        let want: BTreeSet<(String, Option<i32>)> = t["fixture_frames_top_down"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|fr| fr["objects"].as_array().unwrap().iter().map(expect_obj))
            .collect();
        let locals = fe.roots.locals_of(thread);
        let got: BTreeSet<(String, Option<i32>)> = locals
            .iter()
            .map(|&o| f.describe(o))
            .filter(|d| d.0.starts_with("fixture."))
            .collect();
        assert_eq!(got, want, "thread {}", t["name"]);
        // Locals are the last edges of the thread object.
        let e = f.edges(thread);
        assert_eq!(&e[e.len() - locals.len()..], locals);
        checked_threads += 1;
    }

    let st = &fe.graph.stats;
    println!(
        "{variant:>10}: objects {} edges {} classes {} (placeholders {}) roots {} thread locals {} \
         | refs {} compressed {} align {} ordered {} | unresolved refs {} statics {} loaders {} \
         lost locals {} | checked {checked_classes} classes, {checked_roots} roots, \
         {checked_threads} threads",
        fe.index.len(),
        fe.graph.edge_count(),
        fe.classes.len(),
        fe.classes.placeholders,
        fe.roots.entries.len(),
        fe.roots.thread_locals.len(),
        fe.layout.ref_size,
        fe.layout.compressed_refs,
        fe.layout.object_alignment,
        fe.index.is_address_ordered(),
        st.unresolved_refs,
        st.unresolved_statics,
        st.unresolved_loaders,
        fe.roots.lost_thread_locals,
    );
    for n in &notes {
        println!("{variant:>10}: note: {n}");
    }
    fails
}

#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixtures_match_expected() {
    let mut fails = Vec::new();
    for v in VARIANTS {
        for f in check_variant(v) {
            fails.push(format!("{v}: {f}"));
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// The full pipeline's view of a fixture, with the raw-id lookups of [`Fixture`]: the
/// in-memory index, or an on-disk index built into a temporary folder and opened.
struct Indexed {
    f: Fixture,
    hi: HeapIndex,
    /// When set, the dominator checks read this index instead of `hi`.
    stored: Option<(tempfile::TempDir, StoredIndex)>,
    /// (class name, `id` field) → raw ids.
    by_name_id: HashMap<(String, i32), Vec<u32>>,
}

impl Indexed {
    fn load(path: &std::path::Path, on_disk: bool) -> Self {
        let f = Fixture::load(path);
        let src = FileSource::open(path).unwrap();
        let hi = build_index(&src, &f.scan, &IndexOptions::default(), &mut |_| {}).unwrap();
        let stored = on_disk.then(|| {
            let tmp = tempfile::tempdir().unwrap();
            let fp = Fingerprint::of_file(&src).unwrap();
            let dir = tmp.path().join(fp.folder_name());
            ensure_index(
                &src,
                path,
                &fp,
                &dir,
                Stage::Full,
                false,
                &BuildOptions::default(),
                &mut |_| {},
            )
            .unwrap();
            let idx = StoredIndex::open(&dir).unwrap();
            (tmp, idx)
        });
        let mut by_name_id: HashMap<(String, i32), Vec<u32>> = HashMap::new();
        for (&o, &id) in &f.ids {
            by_name_id
                .entry((f.class_name(f.class_of[&o]).to_owned(), id))
                .or_default()
                .push(o);
        }
        Self {
            f,
            hi,
            stored,
            by_name_id,
        }
    }

    /// The opened on-disk index's borrowed view, if there is one.
    fn disk(&self) -> Option<verne_index::HeapView<'_>> {
        self.stored.as_ref().map(|(_, idx)| idx.view().unwrap())
    }

    fn is_reachable(&self, raw: u32) -> bool {
        match self.disk() {
            Some(v) => v.full.unwrap().is_reachable(raw),
            None => self.hi.is_reachable(raw),
        }
    }

    fn idom(&self, raw: u32) -> u32 {
        match self.disk() {
            Some(v) => v.full.unwrap().idom[raw as usize],
            None => self.hi.idom[raw as usize],
        }
    }

    fn subtree(&self, raw: u32) -> u32 {
        match self.disk() {
            Some(v) => v.full.unwrap().subtree[raw as usize],
            None => self.hi.subtree[raw as usize],
        }
    }

    /// Class names of the objects `raw` retains, counted.
    fn retained_by_class(&self, raw: u32) -> BTreeMap<String, u64> {
        let mut got: BTreeMap<String, u64> = BTreeMap::new();
        let mut count = |set: &[u32], class_of: &dyn Fn(u32) -> Option<u32>| {
            for &w in set {
                let name = &self.hi.classes.get(class_of(w).unwrap()).unwrap().name;
                *got.entry(name.clone()).or_default() += 1;
            }
        };
        match self.disk() {
            Some(v) => {
                let set = v.full.as_ref().unwrap().retained_set(raw);
                count(set, &|w| v.class_of(w));
            }
            None => count(self.hi.retained_set(raw), &|w| self.hi.class_of(w)),
        }
        got
    }

    fn by_id(&self, class: &str, id: i64) -> u32 {
        let id = i32::try_from(id).unwrap();
        let hits = self
            .by_name_id
            .get(&(class.to_owned(), id))
            .map_or(&[][..], Vec::as_slice);
        assert_eq!(hits.len(), 1, "{class} id {id}: {hits:?}");
        hits[0]
    }

    /// Raw id of the object a `fixture.Roots` static refers to, if not null.
    fn static_target(&self, field: &str) -> Option<u32> {
        let key = field.strip_prefix("fixture.Roots.").unwrap();
        let fe = &self.f.fe;
        let roots: Vec<u32> = fe.classes.by_name("fixture.Roots").collect();
        let st = fe
            .classes
            .get(roots[0])
            .unwrap()
            .statics
            .iter()
            .find(|s| self.f.string(s.name_id) == key)
            .unwrap_or_else(|| panic!("no static {key}"));
        (st.value != 0).then(|| fe.index.raw_id(st.value).unwrap())
    }

    /// The selected objects (raw ids).
    fn select(&self, sel: &Json) -> Vec<u32> {
        if let Some(field) = sel["static"].as_str() {
            return self.static_target(field).into_iter().collect();
        }
        let class = sel["class"].as_str().unwrap();
        if let Some(id) = sel["id"].as_i64() {
            return vec![self.by_id(class, id)];
        }
        let range = sel["id_range"].as_array().unwrap();
        let (a, b) = (range[0].as_i64().unwrap(), range[1].as_i64().unwrap());
        let step = sel["id_step"].as_i64().unwrap_or(1);
        let mut out = Vec::new();
        let mut id = a;
        while id <= b {
            out.push(self.by_id(class, id));
            id += step;
        }
        out
    }

    /// The expected immediate dominator of `raw` ([`VIRTUAL_ROOT`] = the virtual root).
    fn expected_idom(&self, raw: u32, idom: &Json) -> u32 {
        match idom["kind"].as_str().unwrap() {
            "root" => VIRTUAL_ROOT,
            "class" => {
                let name = idom["class"].as_str().unwrap();
                let v: Vec<u32> = self.f.fe.classes.by_name(name).collect();
                assert_eq!(v.len(), 1, "class {name}");
                v[0]
            }
            "static" => self.static_target(idom["field"].as_str().unwrap()).unwrap(),
            "object" => {
                let class = idom["class"].as_str().unwrap();
                let id = idom["id"].as_i64().unwrap_or_else(|| {
                    i64::from(self.f.ids[&raw]) + idom["id_offset"].as_i64().unwrap()
                });
                self.by_id(class, id)
            }
            k => panic!("idom kind {k}"),
        }
    }

    fn describe_id(&self, raw: u32) -> String {
        if raw == VIRTUAL_ROOT {
            return "<root>".into();
        }
        if raw == NONE {
            return "<unreachable>".into();
        }
        let (class, id) = if raw < self.f.fe.index.class_count() {
            (format!("class {}", self.f.class_name(raw)), None)
        } else {
            self.f.describe(raw)
        };
        match id {
            Some(id) => format!("{class} id {id}"),
            None => class,
        }
    }

    /// Checks one object: immediate dominator and retained object count.
    fn check_object(
        &self,
        what: &str,
        raw: u32,
        idom: &Json,
        retained: Option<u64>,
        fails: &mut Vec<String>,
    ) {
        if !self.is_reachable(raw) {
            fails.push(format!("{what}: unreachable"));
            return;
        }
        let want = self.expected_idom(raw, idom);
        let got = self.idom(raw);
        if got != want {
            fails.push(format!(
                "{what}: idom {}, expected {}",
                self.describe_id(got),
                self.describe_id(want)
            ));
        }
        if let Some(want) = retained {
            let got = u64::from(self.subtree(raw));
            if got != want {
                fails.push(format!("{what}: retains {got} objects, expected {want}"));
            }
        }
    }
}

/// Returns the failures and the number of objects checked, reading the in-memory index or
/// (`on_disk`) an on-disk index opened from its folder.
fn check_dominators(variant: &str, on_disk: bool) -> (Vec<String>, u64) {
    let dir = fixture_dir();
    let expected: Json = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("graph-{variant}.expected.json"))).unwrap(),
    )
    .unwrap();
    let x = Indexed::load(&dir.join(format!("graph-{variant}.hprof")), on_disk);
    let mut fails = Vec::new();
    let mut checked = 0u64;

    for d in expected["dominators"].as_array().unwrap() {
        let name = d["name"].as_str().unwrap();
        let objects = x.select(&d["select"]);
        assert!(!objects.is_empty(), "{name} selects nothing");
        for raw in objects {
            let retained = d["retained_objects"].as_u64().or_else(|| {
                let rule = d["retained_objects_rule"].as_str()?;
                let n: i64 = rule.strip_suffix(" - id")?.parse().ok()?;
                u64::try_from(n - i64::from(x.f.ids[&raw])).ok()
            });
            let what = format!("{name} ({:?})", x.f.describe(raw));
            x.check_object(&what, raw, &d["idom"], retained, &mut fails);
            checked += 1;
        }
    }

    for (key, exp) in expected["roots"].as_object().unwrap() {
        if exp.get("idom").is_none() {
            continue;
        }
        let raw = x
            .static_target(key)
            .unwrap_or_else(|| panic!("{key} is null but has an idom"));
        x.check_object(
            key,
            raw,
            &exp["idom"],
            exp["retained_objects"].as_u64(),
            &mut fails,
        );
        checked += 1;
        if let Some(rbc) = exp["retained_by_class"].as_object() {
            let got = x.retained_by_class(raw);
            let want: BTreeMap<String, u64> = rbc
                .iter()
                .map(|(k, n)| (k.clone(), n.as_u64().unwrap()))
                .collect();
            if got != want {
                fails.push(format!(
                    "{key}: retained by class {got:?}, expected {want:?}"
                ));
            }
        }
    }

    if let Some(v) = x.disk() {
        let full = v.full.unwrap();
        assert_eq!(full.reachable, x.hi.reachable, "{variant}");
        assert_eq!(
            full.unreachable_objects, x.hi.unreachable_objects,
            "{variant}"
        );
        assert_eq!(full.unreachable_bytes, x.hi.unreachable_bytes, "{variant}");
    }
    println!(
        "{variant:>10}: reachable {} unreachable {} ({} bytes) | checked {checked} objects, {} failures",
        x.hi.reachable,
        x.hi.unreachable_objects,
        x.hi.unreachable_bytes,
        fails.len()
    );
    (fails, checked)
}

#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixture_dominators_match_expected() {
    let mut fails = Vec::new();
    for v in VARIANTS {
        let (f, checked) = check_dominators(v, false);
        assert!(checked > 0);
        for f in f {
            fails.push(format!("{v}: {f}"));
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// The same expectations, read from each fixture's on-disk index after opening it.
#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixture_dominators_match_expected_through_the_stored_index() {
    let mut fails = Vec::new();
    for v in VARIANTS {
        let (f, checked) = check_dominators(v, true);
        assert!(checked > 0);
        for f in f {
            fails.push(format!("{v} (stored): {f}"));
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// Every object of every fixture is found through its checkpoint where a walk of the heap
/// segments with the parser finds it, in the in-memory index and in the stored one, mapped and
/// through positional reads; the unit walk agrees on a sample.
#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixture_objects_are_located_through_checkpoints() {
    for v in VARIANTS {
        let path = fixture_dir().join(format!("graph-{v}.hprof"));
        let x = Indexed::load(&path, true);
        let mapped = FileSource::open(&path).unwrap();
        let positional = FileSource::open_with(&path, verne_store::ReadMode::Positional).unwrap();
        let mem = x.hi.view(&x.f.scan.strings).unwrap();
        let disk = x.disk().unwrap();
        assert_eq!(mem.checkpoints, disk.checkpoints, "{v}");
        // Every instance and array in file order, as (offset, length).
        let all = mapped.as_slice().unwrap();
        let mut records = Vec::new();
        for seg in &x.f.scan.segments {
            let start = seg.body_offset as usize;
            let body = &all[start..start + seg.body_len as usize];
            for r in SubRecords::new(body, x.f.scan.header.id_size) {
                let (at, rec) = r.unwrap();
                if matches!(
                    rec,
                    SubRecord::Instance(_)
                        | SubRecord::ObjectArray(_)
                        | SubRecord::PrimitiveArray(_)
                        | SubRecord::PrimitiveArrayNoData { .. }
                ) {
                    records.push(seg.body_offset + at);
                }
            }
        }
        let classes = mem.address_index.class_count();
        assert_eq!(
            records.len() as u32,
            mem.address_index.system_loader() - classes
        );
        let mut locator = verne_index::ObjectLocator::new();
        for raw in 0..=x.hi.objects {
            let got = mem.locate_object(&mapped, raw).unwrap();
            let want_at = raw
                .checked_sub(classes)
                .and_then(|o| records.get(o as usize));
            assert_eq!(got.map(|g| g.0), want_at.copied(), "{v}: {raw}");
            assert_eq!(disk.locate_object(&mapped, raw).unwrap(), got, "{v}: {raw}");
            let through_reads = locator.locate(&disk, &positional, raw).unwrap();
            assert_eq!(through_reads, got, "{v}: {raw} positional");
            if raw % 997 == 0 {
                let walked = mem.locate_object_by_unit(&mapped, raw).unwrap();
                assert_eq!(walked, got, "{v}: {raw} unit walk");
            }
        }
        println!(
            "{v:>10}: {} objects located through checkpoints",
            records.len()
        );
        assert_ne!(records.len(), 0);
    }
}

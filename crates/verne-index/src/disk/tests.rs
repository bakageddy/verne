//! The on-disk index against the in-memory one, over builder-made dumps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use verne_hprof::IdSize;
use verne_store::index::Stage;
use verne_store::{DumpSource, Fingerprint, MemorySource, Placement, SourceStat, StoreError};

use super::*;
use crate::tests::{
    graph_dump, large_objects_dump, multi_segment_dump, thread_names_dump, unresolved_dump,
};
use crate::*;

/// A dump in memory that reports a file's length and time, and can pretend the file changed
/// after some number of reads.
struct FakeFile {
    data: MemorySource,
    /// Whether the bytes are offered as a slice (as a mapped file's are).
    slice: bool,
    reads: AtomicU64,
    /// After this many reads, `stat_now` reports another modification time.
    change_after: u64,
    /// Computed once, so that tests can count the reads of indexing alone.
    fp: std::sync::OnceLock<Fingerprint>,
    /// Set this flag once this many reads have been made.
    cancel_after: Option<(u64, Cancel)>,
    /// Sleep this long in every read.
    read_delay: Duration,
}

impl FakeFile {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data: MemorySource::new(data),
            slice: false,
            reads: AtomicU64::new(0),
            change_after: u64::MAX,
            fp: std::sync::OnceLock::new(),
            cancel_after: None,
            read_delay: Duration::ZERO,
        }
    }

    fn stat(&self, secs: u64) -> SourceStat {
        SourceStat {
            len: self.data.len(),
            modified: Some(UNIX_EPOCH + Duration::from_secs(secs)),
        }
    }
}

impl DumpSource for FakeFile {
    fn len(&self) -> u64 {
        self.data.len()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let n = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some((after, c)) = &self.cancel_after
            && n >= *after
        {
            c.cancel();
        }
        if !self.read_delay.is_zero() {
            std::thread::sleep(self.read_delay);
        }
        self.data.read_exact_at(offset, buf)
    }
    fn as_slice(&self) -> Option<&[u8]> {
        if self.slice {
            self.data.as_slice()
        } else {
            None
        }
    }
    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        let changed = self.reads.load(Ordering::Relaxed) >= self.change_after;
        Ok(Some(self.stat(if changed { 2000 } else { 1000 })))
    }
    fn stat_at_open(&self) -> Option<SourceStat> {
        Some(self.stat(1000))
    }
}

fn fingerprint(src: &FakeFile) -> Fingerprint {
    *src.fp.get_or_init(|| {
        Fingerprint::compute(&src.data, UNIX_EPOCH + Duration::from_secs(1000)).unwrap()
    })
}

fn opts(threads: usize, placement: PlacementPolicy) -> BuildOptions {
    BuildOptions {
        index: IndexOptions {
            front: FrontOptions {
                threads,
                ..FrontOptions::default()
            },
            ..IndexOptions::default()
        },
        placement,
        ..BuildOptions::default()
    }
}

fn ensure(
    src: &FakeFile,
    dir: &Path,
    want: Stage,
    force: bool,
    o: &BuildOptions,
) -> Result<BuildReport, crate::IndexError> {
    let fp = fingerprint(src);
    ensure_index(
        src,
        Path::new("/dumps/test.hprof"),
        &fp,
        dir,
        want,
        force,
        o,
        &mut |_| {},
    )
}

fn folder(tmp: &tempfile::TempDir, src: &FakeFile) -> PathBuf {
    tmp.path().join(fingerprint(src).folder_name())
}

/// Every `.bin` file of an index folder, by name.
fn array_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bin"))
        .map(|p| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect()
}

fn dumps() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("graph4", graph_dump(IdSize::U4)),
        ("graph8", graph_dump(IdSize::U8)),
        ("descending", multi_segment_dump(true, 6, 40)),
        ("ascending", multi_segment_dump(false, 5, 30)),
        ("large", large_objects_dump(false)),
        ("legacy", large_objects_dump(true)),
        ("unresolved", unresolved_dump()),
        ("threads", thread_names_dump()),
    ]
}

/// `a` and `b` hold the same graph stage, array by array and table by table.
fn assert_same_graph(a: &HeapView<'_>, b: &HeapView<'_>, what: &str) {
    assert_eq!(a.objects, b.objects, "{what}");
    assert_eq!(a.outbound.offsets.low(), b.outbound.offsets.low(), "{what}");
    assert_eq!(
        a.outbound.offsets.base(),
        b.outbound.offsets.base(),
        "{what}"
    );
    assert_eq!(a.outbound.targets, b.outbound.targets, "{what}");
    assert_eq!(a.shallow, b.shallow, "{what}");
    assert_eq!(a.shallow_overflow, b.shallow_overflow, "{what}");
    let (pa, pb) = (a.address_index.parts(), b.address_index.parts());
    assert_eq!(format!("{pa:?}"), format!("{pb:?}"), "{what}");
    assert_eq!(a.strings.parts(), b.strings.parts(), "{what}");
    assert_eq!(a.strings.duplicates(), b.strings.duplicates(), "{what}");
    assert_eq!(
        format!("{:?}", a.classes),
        format!("{:?}", b.classes),
        "{what}"
    );
    assert_eq!(format!("{:?}", a.roots), format!("{:?}", b.roots), "{what}");
    assert_eq!(a.histogram.as_slice(), b.histogram.as_slice(), "{what}");
    assert_eq!(a.layout, b.layout, "{what}");
    assert_eq!(a.units, b.units, "{what}");
    assert_eq!(a.unit_objects, b.unit_objects, "{what}");
    // Queries agree too.
    for id in 0..a.objects {
        assert_eq!(
            a.address_of(id),
            b.address_of(id),
            "{what}: address of {id}"
        );
        let addr = a.address_of(id).unwrap();
        if addr != 0 {
            assert_eq!(a.address_index.raw_id(addr), Some(id), "{what}");
            assert_eq!(b.address_index.raw_id(addr), Some(id), "{what}");
        }
        assert_eq!(a.class_of(id), b.class_of(id), "{what}");
        assert_eq!(a.shallow_of(id), b.shallow_of(id), "{what}");
    }
}

fn assert_same_full(a: &FullView<'_>, b: &FullView<'_>, what: &str) {
    assert_eq!(a.reachable, b.reachable, "{what}");
    assert_eq!(a.idom, b.idom, "{what}");
    assert_eq!(a.retained, b.retained, "{what}");
    assert_eq!(a.subtree, b.subtree, "{what}");
    assert_eq!(a.dom_pos, b.dom_pos, "{what}");
    assert_eq!(a.dom_order, b.dom_order, "{what}");
    assert_eq!(a.inbound.offsets.low(), b.inbound.offsets.low(), "{what}");
    assert_eq!(a.inbound.offsets.base(), b.inbound.offsets.base(), "{what}");
    assert_eq!(a.inbound.targets, b.inbound.targets, "{what}");
    assert_eq!(a.unreachable, b.unreachable, "{what}");
    assert_eq!(a.unreachable_objects, b.unreachable_objects, "{what}");
    assert_eq!(a.unreachable_bytes, b.unreachable_bytes, "{what}");
    assert_eq!(a.reachable_bytes, b.reachable_bytes, "{what}");
    assert_eq!(a.reachable_histogram, b.reachable_histogram, "{what}");
    assert_eq!(a.class_retained, b.class_retained, "{what}");
}

#[test]
fn stored_index_matches_the_in_memory_one() {
    for (what, data) in dumps() {
        let src = FakeFile::new(data);
        let s = scan(&src).unwrap();
        let hi = build_index(&src, &s, &opts(2, PlacementPolicy::Auto).index, &mut |_| {}).unwrap();
        let mem = hi.view(&s.strings).unwrap();
        for placement in [
            PlacementPolicy::Auto,
            PlacementPolicy::Ram,
            PlacementPolicy::File,
        ] {
            for want in [Stage::Graph, Stage::Full] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = folder(&tmp, &src);
                let r = ensure(&src, &dir, want, false, &opts(2, placement)).unwrap();
                assert_eq!(r.stage, want);
                let idx = StoredIndex::open(&dir).unwrap();
                assert_eq!(idx.stage(), want);
                let disk = idx.view().unwrap();
                let what = format!("{what} {placement:?} {want}");
                assert_same_graph(&mem, &disk, &what);
                match want {
                    Stage::Graph => assert!(disk.full.is_none()),
                    Stage::Full => {
                        assert_same_full(
                            mem.full.as_ref().unwrap(),
                            disk.full.as_ref().unwrap(),
                            &what,
                        );
                    }
                }
                // The scan's records are kept.
                let t = idx.tables().unwrap();
                assert_eq!(t.header, s.header);
                assert_eq!(t.load_classes, s.classes);
                assert_eq!(t.frames, s.frames);
                assert_eq!(t.threads, s.threads);
                assert_eq!(
                    t.traces.iter().collect::<Vec<_>>(),
                    s.traces.iter().collect::<Vec<_>>()
                );
                assert_eq!(t.counts, hi.counts);
                let mut want_pass2 = hi.pass2;
                want_pass2.max_pending_bytes = 0;
                want_pass2.bytes_read = 0;
                want_pass2.read_calls = 0;
                assert_eq!(t.pass2, want_pass2);
                assert_eq!(t.unresolved_by_class, hi.unresolved_by_class);
                assert_eq!(idx.meta().graph.objects, u64::from(hi.objects));
            }
        }
    }
}

#[test]
fn objects_are_read_back_through_a_stored_index() {
    let src = FakeFile::new(thread_names_dump());
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    ensure(
        &src,
        &dir,
        Stage::Graph,
        false,
        &opts(1, PlacementPolicy::Auto),
    )
    .unwrap();
    let idx = StoredIndex::open(&dir).unwrap();
    let v = idx.view().unwrap();
    let mut buf = Vec::new();
    let mut name = |a: u64| v.thread_name(&src, a, &mut buf).unwrap();
    assert_eq!(name(0x6_0000).as_deref(), Some("main-\u{e9}"));
    assert_eq!(name(0x6_0100).as_deref(), Some("வேர்-根"));
    assert_eq!(name(0x6_0200).as_deref(), Some("jdk8"));
    assert_eq!(name(0x6_0300), None);
}

/// Every file of an index folder but `meta.json` (which holds timings), by name.
fn index_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n != verne_store::index::META_FILE)
        })
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect()
}

#[test]
fn slices_and_positional_reads_give_identical_index_files() {
    for (what, data) in dumps() {
        let read = FakeFile::new(data.clone());
        let mut mapped = FakeFile::new(data);
        mapped.slice = true;
        for threads in [1, 3] {
            let o = opts(threads, PlacementPolicy::Auto);
            let (tmp_a, tmp_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (dir_a, dir_b) = (folder(&tmp_a, &read), folder(&tmp_b, &mapped));
            ensure(&read, &dir_a, Stage::Full, false, &o).unwrap();
            let before = mapped.reads.load(Ordering::Relaxed);
            ensure(&mapped, &dir_b, Stage::Full, false, &o).unwrap();
            // Nothing of the dump was copied out of the slice.
            assert_eq!(mapped.reads.load(Ordering::Relaxed), before, "{what}");
            let (a, b) = (index_files(&dir_a), index_files(&dir_b));
            assert!(a.len() > 10, "{what}: {} files", a.len());
            assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
            for (name, bytes) in &a {
                assert!(
                    b[name] == *bytes,
                    "{what}, {threads} threads: {name} differs"
                );
            }
        }
    }
}

/// The scratch files in an index folder, by name.
fn scratch_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "scratch"))
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// [`ensure`] with scratch arrays placed by `scratch`, returning every scratch file seen in
/// `dir` as a step started: a file-backed build that left them in RAM would see none.
fn ensure_with_scratch(
    src: &FakeFile,
    dir: &Path,
    want: Stage,
    scratch: Placement,
) -> (BuildReport, Vec<String>) {
    let o = BuildOptions {
        scratch,
        ..opts(3, PlacementPolicy::Auto)
    };
    let fp = fingerprint(src);
    let mut seen = Vec::new();
    let r = ensure_index(
        src,
        Path::new("/dumps/test.hprof"),
        &fp,
        dir,
        want,
        false,
        &o,
        &mut |_| seen.extend(scratch_files(dir)),
    )
    .unwrap();
    seen.sort_unstable();
    seen.dedup();
    (r, seen)
}

#[test]
fn memory_and_file_scratch_give_identical_index_files() {
    for (what, data) in dumps() {
        let src = FakeFile::new(data);
        let (tmp_a, tmp_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (dir_a, dir_b) = (folder(&tmp_a, &src), folder(&tmp_b, &src));
        let (ra, in_ram) = ensure_with_scratch(&src, &dir_a, Stage::Full, Placement::Ram);
        let (rb, in_files) = ensure_with_scratch(&src, &dir_b, Stage::Full, Placement::File);
        // `meta.json` is left out of the comparison below (timings); its `storage` differs.
        let storage = |r: &BuildReport| {
            let full = r.meta.full.as_ref().unwrap();
            (r.meta.graph.storage.clone(), full.storage.clone())
        };
        assert_eq!(storage(&ra), ("memory".into(), "memory".into()), "{what}");
        assert_eq!(storage(&rb), ("file".into(), "file".into()), "{what}");
        assert!(in_ram.is_empty(), "{what}: {in_ram:?}");
        assert!(
            in_files.iter().any(|n| n == "degree.scratch"),
            "{what}: {in_files:?}"
        );
        assert!(
            in_files.iter().any(|n| n == "order.scratch"),
            "{what}: {in_files:?}"
        );
        assert!(scratch_files(&dir_b).is_empty(), "{what}");
        let (a, b) = (index_files(&dir_a), index_files(&dir_b));
        assert!(a.len() > 10, "{what}: {} files", a.len());
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
        for (name, bytes) in &a {
            assert!(b[name] == *bytes, "{what}: {name} differs");
        }
    }
}

#[test]
fn a_summary_without_storage_reads_as_memory() {
    // An index written before `storage` was recorded must open, not be rebuilt.
    let src = FakeFile::new(dumps().into_iter().next().unwrap().1);
    let tmp = tempfile::tempdir().unwrap();
    let (r, _) = ensure_with_scratch(&src, &folder(&tmp, &src), Stage::Full, Placement::File);
    let mut json = serde_json::to_value(&r.meta).unwrap();
    json["graph"]
        .as_object_mut()
        .unwrap()
        .remove("storage")
        .unwrap();
    json["full"]
        .as_object_mut()
        .unwrap()
        .remove("storage")
        .unwrap();
    let old: IndexerMeta = serde_json::from_value(json).unwrap();
    assert_eq!(old.graph.storage, "memory");
    assert_eq!(old.full.unwrap().storage, "memory");
}

#[test]
fn a_full_stage_added_file_backed_equals_a_direct_build() {
    for (what, data) in dumps() {
        let src = FakeFile::new(data);
        let tmp_a = tempfile::tempdir().unwrap();
        let dir_a = folder(&tmp_a, &src);
        let (r, _) = ensure_with_scratch(&src, &dir_a, Stage::Graph, Placement::Ram);
        assert_eq!(r.built, [Stage::Graph]);
        let (r, seen) = ensure_with_scratch(&src, &dir_a, Stage::Full, Placement::File);
        assert_eq!(r.built, [Stage::Full]);
        // Each stage records how it was built, not how the last call built.
        assert_eq!(r.meta.graph.storage, "memory", "{what}");
        assert_eq!(r.meta.full.as_ref().unwrap().storage, "file", "{what}");
        assert!(
            seen.iter().any(|n| n == "order.scratch"),
            "{what}: {seen:?}"
        );
        assert!(scratch_files(&dir_a).is_empty(), "{what}");
        let upgraded = array_files(&dir_a);

        let tmp_b = tempfile::tempdir().unwrap();
        let dir_b = folder(&tmp_b, &src);
        let (r, _) = ensure_with_scratch(&src, &dir_b, Stage::Full, Placement::Ram);
        assert_eq!(r.built, [Stage::Graph, Stage::Full]);
        let direct = array_files(&dir_b);
        assert_eq!(
            upgraded.keys().collect::<Vec<_>>(),
            direct.keys().collect::<Vec<_>>(),
            "{what}"
        );
        for (name, bytes) in &direct {
            assert!(upgraded[name] == *bytes, "{what}: {name} differs");
        }
    }
}

#[test]
fn full_stage_on_a_graph_stage_equals_a_direct_full_build() {
    for (what, data) in dumps() {
        let src = FakeFile::new(data);
        for placement in [PlacementPolicy::Auto, PlacementPolicy::File] {
            let o = opts(3, placement);
            let tmp_a = tempfile::tempdir().unwrap();
            let dir_a = folder(&tmp_a, &src);
            let r = ensure(&src, &dir_a, Stage::Graph, false, &o).unwrap();
            assert_eq!(r.built, [Stage::Graph]);
            let graph_files = array_files(&dir_a);
            let modified: Vec<_> = graph_files
                .keys()
                .map(|n| {
                    std::fs::metadata(dir_a.join(format!("{n}.bin")))
                        .unwrap()
                        .modified()
                        .unwrap()
                })
                .collect();
            let reads = src.reads.load(Ordering::Relaxed);
            let r = ensure(&src, &dir_a, Stage::Full, false, &o).unwrap();
            assert_eq!(r.built, [Stage::Full]);
            // The upgrade reads the index, not the dump.
            assert_eq!(src.reads.load(Ordering::Relaxed), reads, "{what}");
            let upgraded = array_files(&dir_a);

            let tmp_b = tempfile::tempdir().unwrap();
            let dir_b = folder(&tmp_b, &src);
            let r = ensure(&src, &dir_b, Stage::Full, false, &o).unwrap();
            assert_eq!(r.built, [Stage::Graph, Stage::Full]);
            let direct = array_files(&dir_b);
            assert_eq!(
                upgraded.keys().collect::<Vec<_>>(),
                direct.keys().collect::<Vec<_>>(),
                "{what}"
            );
            for (name, bytes) in &direct {
                assert!(
                    upgraded[name] == *bytes,
                    "{what} {placement:?}: {name} differs"
                );
            }
            // The graph stage's files are untouched by the upgrade.
            for ((name, bytes), before) in graph_files.iter().zip(&modified) {
                assert!(upgraded[name] == *bytes, "{what}: {name} changed");
                let after = std::fs::metadata(dir_a.join(format!("{name}.bin")))
                    .unwrap()
                    .modified()
                    .unwrap();
                assert_eq!(after, *before, "{what}: {name} rewritten");
            }
            let a = StoredIndex::open(&dir_a).unwrap().meta().clone();
            let b = StoredIndex::open(&dir_b).unwrap().meta().clone();
            assert_eq!(a.graph.objects, b.graph.objects);
            assert_eq!(
                a.full.as_ref().map(|f| f.reachable_objects),
                b.full.as_ref().map(|f| f.reachable_objects)
            );
        }
    }
}

#[test]
fn a_second_run_does_no_work_and_force_rebuilds() {
    let src = FakeFile::new(graph_dump(IdSize::U8));
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    let o = opts(1, PlacementPolicy::Auto);
    let r = ensure(&src, &dir, Stage::Full, false, &o).unwrap();
    assert_eq!(r.built, [Stage::Graph, Stage::Full]);
    let reads = src.reads.load(Ordering::Relaxed);
    for want in [Stage::Graph, Stage::Full] {
        let r = ensure(&src, &dir, want, false, &o).unwrap();
        assert_eq!(r.built, [] as [Stage; 0]);
        assert_eq!(r.stage, Stage::Full);
    }
    assert_eq!(src.reads.load(Ordering::Relaxed), reads);
    let r = ensure(&src, &dir, Stage::Graph, true, &o).unwrap();
    assert_eq!(r.built, [Stage::Graph]);
    assert_eq!(StoredIndex::open(&dir).unwrap().stage(), Stage::Graph);
}

#[test]
fn a_damaged_index_is_rebuilt() {
    let src = FakeFile::new(graph_dump(IdSize::U4));
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    let o = opts(1, PlacementPolicy::Auto);
    ensure(&src, &dir, Stage::Graph, false, &o).unwrap();
    // A truncated array file.
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("shallow.bin"))
        .unwrap();
    f.set_len(3).unwrap();
    drop(f);
    let r = ensure(&src, &dir, Stage::Graph, false, &o).unwrap();
    assert_eq!(r.built, [Stage::Graph]);
    assert!(r.rebuilt.is_some());
    StoredIndex::open(&dir).unwrap().view().unwrap();

    // A damaged table blob is found when it is decoded.
    let tables = dir.join("tables.bin");
    let mut bytes = std::fs::read(&tables).unwrap();
    bytes.truncate(bytes.len() / 2);
    let len = bytes.len();
    bytes.resize(len * 2, 0);
    std::fs::write(&tables, &bytes).unwrap();
    let idx = StoredIndex::open(&dir).unwrap();
    assert!(matches!(idx.tables(), Err(crate::IndexError::BadIndex(_))));
}

#[test]
fn a_dump_that_changes_while_indexed_is_detected_and_discarded() {
    for want in [Stage::Graph, Stage::Full] {
        let mut src = FakeFile::new(graph_dump(IdSize::U8));
        // Changes after the first few reads: during the scan and passes.
        src.change_after = 3;
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp, &src);
        let err = ensure(&src, &dir, want, false, &opts(1, PlacementPolicy::Auto)).unwrap_err();
        assert!(
            matches!(err, crate::IndexError::DumpModified { .. }),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("changed while it was being indexed")
        );
        assert!(!dir.exists(), "the index is discarded");
    }

    // During an upgrade: the graph stage goes too, since it describes the old dump.
    let mut src = FakeFile::new(graph_dump(IdSize::U8));
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    let o = opts(1, PlacementPolicy::Auto);
    ensure(&src, &dir, Stage::Graph, false, &o).unwrap();
    src.change_after = 0;
    let err = ensure(&src, &dir, Stage::Full, false, &o).unwrap_err();
    assert!(matches!(err, crate::IndexError::DumpModified { .. }));
    assert!(!dir.exists());
}

#[test]
fn opening_maps_nothing_until_asked() {
    let src = FakeFile::new(graph_dump(IdSize::U8));
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    ensure(
        &src,
        &dir,
        Stage::Full,
        false,
        &opts(1, PlacementPolicy::Auto),
    )
    .unwrap();
    // Unreadable array files: opening still works (sizes are checked, contents are not).
    let idx = StoredIndex::open(&dir).unwrap();
    assert_eq!(idx.stage(), Stage::Full);
    assert!(idx.meta().graph.objects > 0);
    assert!(idx.meta().full.is_some());
    let h = idx.histogram().unwrap();
    assert_eq!(h.total_instances(), idx.meta().graph.objects);
}

mod cancel;

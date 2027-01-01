//! Cancelling builds: at each stage, at each read of the dump, and from another thread. A
//! cancelled new index leaves no folder; a cancelled upgrade leaves the graph stage as it was.

use std::sync::Mutex;
use std::time::Instant;

use super::*;
use crate::IndexError;

fn ensure_c(
    src: &FakeFile,
    dir: &Path,
    want: Stage,
    o: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<BuildReport, IndexError> {
    let fp = fingerprint(src);
    ensure_index_cancellable(
        src,
        Path::new("/dumps/test.hprof"),
        &fp,
        dir,
        want,
        false,
        o,
        observe,
        cancel,
    )
}

/// The stage names `observe` gets while building `want` from nothing.
fn stage_names(src: &FakeFile, want: Stage, o: &BuildOptions) -> Vec<&'static str> {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, src);
    let names = Mutex::new(Vec::new());
    ensure_c(
        src,
        &dir,
        want,
        o,
        &mut |s| names.lock().unwrap().push(s),
        &Cancel::new(),
    )
    .unwrap();
    names.into_inner().unwrap()
}

/// Cancels from `observe` when stage `at` starts. No later stage may start: every stage is
/// left at its next check, the dominator kernels at their next stage boundary.
fn cancel_at(
    src: &FakeFile,
    dir: &Path,
    want: Stage,
    o: &BuildOptions,
    at: &str,
) -> Result<BuildReport, IndexError> {
    let cancel = Cancel::new();
    let c = cancel.clone();
    let mut after = Vec::new();
    let r = ensure_c(
        src,
        dir,
        want,
        o,
        &mut |s| {
            if c.is_cancelled() {
                after.push(s);
            }
            if s == at {
                c.cancel();
            }
        },
        &cancel,
    );
    assert!(
        after.is_empty(),
        "cancelled at {at}, then started {after:?}"
    );
    r
}

fn cancel_dumps() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("graph8", graph_dump(IdSize::U8)),
        ("descending", multi_segment_dump(true, 6, 40)),
        ("legacy", large_objects_dump(true)),
    ]
}

#[test]
fn a_set_flag_stops_before_anything_is_written() {
    let src = FakeFile::new(graph_dump(IdSize::U8));
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp, &src);
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(cancel.is_cancelled());
    let o = opts(1, PlacementPolicy::Auto);
    let err = ensure_c(&src, &dir, Stage::Full, &o, &mut |_| {}, &cancel).unwrap_err();
    assert!(matches!(err, IndexError::Cancelled), "{err}");
    assert!(!dir.exists());
    assert_eq!(src.reads.load(Ordering::Relaxed), 0);
    // The other entry points too.
    assert!(matches!(
        scan_cancellable(&src, &cancel),
        Err(IndexError::Cancelled)
    ));
    let s = scan(&src).unwrap();
    assert!(matches!(
        build_index_cancellable(&src, &s, &o.index, &mut |_| {}, &cancel),
        Err(IndexError::Cancelled)
    ));
}

#[test]
fn cancel_at_each_stage_of_a_new_index_leaves_no_folder() {
    for (what, data) in cancel_dumps() {
        let src = FakeFile::new(data);
        for threads in [1, 3] {
            for placement in [PlacementPolicy::Auto, PlacementPolicy::Ram] {
                let o = opts(threads, placement);
                for want in [Stage::Graph, Stage::Full] {
                    let names = stage_names(&src, want, &o);
                    assert!(
                        names.contains(&"scan") && names.contains(&"write"),
                        "{names:?}"
                    );
                    for at in names {
                        let what = format!("{what} {threads} {placement:?} {want} at {at}");
                        let tmp = tempfile::tempdir().unwrap();
                        let dir = folder(&tmp, &src);
                        let err = cancel_at(&src, &dir, want, &o, at).unwrap_err();
                        assert!(matches!(err, IndexError::Cancelled), "{what}: {err}");
                        assert!(!dir.exists(), "{what}: folder left");
                        // Opening again builds the index.
                        let r = ensure(&src, &dir, want, false, &o).unwrap();
                        assert_eq!(r.built.last(), Some(&want), "{what}");
                        assert_eq!(StoredIndex::open(&dir).unwrap().stage(), want, "{what}");
                    }
                }
            }
        }
    }
}

#[test]
fn cancel_at_each_stage_of_an_upgrade_keeps_the_graph_stage() {
    for (what, data) in cancel_dumps() {
        let src = FakeFile::new(data);
        for threads in [1, 3] {
            let o = opts(threads, PlacementPolicy::Auto);
            // The stages of an upgrade.
            let tmp = tempfile::tempdir().unwrap();
            let dir = folder(&tmp, &src);
            ensure(&src, &dir, Stage::Graph, false, &o).unwrap();
            let names = Mutex::new(Vec::new());
            ensure_c(
                &src,
                &dir,
                Stage::Full,
                &o,
                &mut |s| names.lock().unwrap().push(s),
                &Cancel::new(),
            )
            .unwrap();
            let names = names.into_inner().unwrap();
            assert!(
                names.contains(&"dfs") && names.contains(&"write"),
                "{names:?}"
            );
            for at in names {
                let what = format!("{what} {threads} at {at}");
                let tmp = tempfile::tempdir().unwrap();
                let dir = folder(&tmp, &src);
                ensure(&src, &dir, Stage::Graph, false, &o).unwrap();
                let before = array_files(&dir);
                let meta_before = std::fs::read(dir.join("meta.json")).unwrap();
                let err = cancel_at(&src, &dir, Stage::Full, &o, at).unwrap_err();
                assert!(matches!(err, IndexError::Cancelled), "{what}: {err}");
                // The graph stage is as it was, and nothing of the full stage is left.
                assert_eq!(array_files(&dir), before, "{what}");
                assert_eq!(
                    std::fs::read(dir.join("meta.json")).unwrap(),
                    meta_before,
                    "{what}"
                );
                let idx = StoredIndex::open(&dir).unwrap();
                assert_eq!(idx.stage(), Stage::Graph, "{what}");
                idx.view().unwrap();
                drop(idx);
                // The lock is free: the upgrade runs again.
                let r = ensure(&src, &dir, Stage::Full, false, &o).unwrap();
                assert_eq!(r.built, vec![Stage::Full], "{what}");
                assert_eq!(StoredIndex::open(&dir).unwrap().stage(), Stage::Full);
            }
        }
    }
}

/// A cancel at every read of the dump, with several workers and a pending limit so small
/// that pass 2's workers wait on each other: every build stops (none hangs) and leaves
/// nothing.
#[test]
fn cancel_at_every_read_stops_every_worker() {
    let data = multi_segment_dump(true, 12, 60);
    let mut o = opts(4, PlacementPolicy::Auto);
    o.index.front.pending_limit = 1;
    o.index.front.unit_target = 256;
    o.index.front.split_above = 512;
    o.index.front.fine_unit = 256;
    let total = {
        let src = FakeFile::new(data.clone());
        let tmp = tempfile::tempdir().unwrap();
        ensure(&src, &folder(&tmp, &src), Stage::Full, false, &o).unwrap();
        src.reads.load(Ordering::Relaxed)
    };
    assert!(total > 20, "{total} reads");
    for after in 1..=total {
        let mut src = FakeFile::new(data.clone());
        let cancel = Cancel::new();
        src.cancel_after = Some((after, cancel.clone()));
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp, &src);
        let err = ensure_c(&src, &dir, Stage::Full, &o, &mut |_| {}, &cancel).unwrap_err();
        assert!(matches!(err, IndexError::Cancelled), "after {after}: {err}");
        assert!(!dir.exists(), "after {after}");
    }
}

/// The in-memory pipeline stops at each stage too.
#[test]
fn build_index_cancellable_stops_at_each_stage() {
    let src = FakeFile::new(multi_segment_dump(false, 5, 30));
    let s = scan(&src).unwrap();
    let o = opts(2, PlacementPolicy::Auto).index;
    let names = Mutex::new(Vec::new());
    build_index_cancellable(
        &src,
        &s,
        &o,
        &mut |n| names.lock().unwrap().push(n),
        &Cancel::new(),
    )
    .unwrap();
    let names = names.into_inner().unwrap();
    for &at in names.iter().filter(|&&n| n != "done") {
        let cancel = Cancel::new();
        let c = cancel.clone();
        let r = build_index_cancellable(
            &src,
            &s,
            &o,
            &mut move |n| {
                if n == at {
                    c.cancel();
                }
            },
            &cancel,
        );
        assert!(matches!(r, Err(IndexError::Cancelled)), "at {at}");
    }
}

/// A cancel from another thread, while the (slowed) dump is being read, returns promptly.
#[test]
fn cancel_from_another_thread() {
    let data = multi_segment_dump(true, 40, 50);
    let o = opts(3, PlacementPolicy::Auto);
    let mut src = FakeFile::new(data);
    src.read_delay = Duration::from_millis(2);
    // The fastest of two builds: the machine may be busy.
    let full = (0..2)
        .map(|_| {
            let tmp = tempfile::tempdir().unwrap();
            let t = Instant::now();
            ensure(&src, &folder(&tmp, &src), Stage::Full, false, &o).unwrap();
            t.elapsed()
        })
        .min()
        .unwrap();
    let mut cancelled = 0;
    for fraction in [0.05, 0.2, 0.4] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp, &src);
        let cancel = Cancel::new();
        let delay = full.mul_f64(fraction);
        let (r, set, done) = std::thread::scope(|sc| {
            let c = cancel.clone();
            let h = sc.spawn(move || {
                std::thread::sleep(delay);
                c.cancel();
                Instant::now()
            });
            let r = ensure_c(&src, &dir, Stage::Full, &o, &mut |_| {}, &cancel);
            let done = Instant::now();
            (r, h.join().unwrap(), done)
        });
        match r {
            Err(IndexError::Cancelled) => {
                cancelled += 1;
                assert!(!dir.exists());
                // A few slowed reads per worker at most.
                let latency = done.saturating_duration_since(set);
                assert!(latency < Duration::from_secs(1), "{latency:?}");
            }
            // Only if the build was done before the flag was set.
            Ok(_) => assert!(set >= done, "{fraction} of {full:?}: not cancelled"),
            Err(e) => panic!("{e}"),
        }
    }
    assert!(cancelled > 0, "no build of {full:?} was cancelled");
}

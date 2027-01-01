//! Cancel latency on the generated `target/fixtures/graph-*.hprof` dumps: the time from setting
//! the flag to `ensure_index_cancellable` returning, at the start of every stage (flag set
//! from the stage observer) and from another thread at fractions of a whole build, for a new
//! index and for a full-stage upgrade; and the build time without a cancel, to compare with
//! a build before the checks existed.
//!
//! The dumps are generated, not checked in, so the tests are ignored by default:
//! `cargo test -p verne-index --release --test cancel_fixtures -- --ignored --nocapture`.
//! `VERNE_FIXTURES` overrides the directory. Indexes are written under
//! `target/cancel-fixtures` and deleted at the end.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::many_single_char_names,
    clippy::format_push_string
)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use verne_index::disk::{BuildOptions, StoredIndex, ensure_index, ensure_index_cancellable};
use verne_index::{Cancel, IndexError};
use verne_store::index::Stage;
use verne_store::{DumpSource, FileSource, Fingerprint};

const VARIANTS: [&str; 3] = ["g1", "epsilon", "zgc"];

fn fixture_dir() -> PathBuf {
    std::env::var_os("VERNE_FIXTURES").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures"),
        PathBuf::from,
    )
}

fn index_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/cancel-fixtures")
}

struct Dump {
    src: FileSource,
    path: PathBuf,
    fp: Fingerprint,
    dir: PathBuf,
}

/// The dump `graph-{variant}.hprof`, indexed into a folder of its own for the test `test`.
fn open(variant: &str, test: &str) -> Dump {
    let path = fixture_dir().join(format!("graph-{variant}.hprof"));
    let src = FileSource::open(&path).unwrap();
    let modified = src.stat_at_open().unwrap().modified.unwrap();
    let fp = Fingerprint::compute(&src, modified).unwrap();
    let dir = index_root().join(format!("{test}-{variant}-{}", fp.folder_name()));
    Dump { src, path, fp, dir }
}

fn build(
    d: &Dump,
    want: Stage,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<verne_index::disk::BuildReport, IndexError> {
    ensure_index_cancellable(
        &d.src,
        &d.path,
        &d.fp,
        &d.dir,
        want,
        false,
        &BuildOptions::default(),
        observe,
        cancel,
    )
}

fn remove(dir: &Path) {
    if dir.exists() {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Cancels when stage `at` starts; returns the time from the flag to the return.
fn cancel_at_stage(d: &Dump, want: Stage, at: &'static str) -> Duration {
    let cancel = Cancel::new();
    let c = cancel.clone();
    let set = Mutex::new(None);
    let r = build(
        d,
        want,
        &mut |s| {
            if s == at {
                *set.lock().unwrap() = Some(Instant::now());
                c.cancel();
            }
        },
        &cancel,
    );
    let done = Instant::now();
    assert!(matches!(r, Err(IndexError::Cancelled)), "at {at}: {r:?}");
    done - set.into_inner().unwrap().unwrap()
}

fn stage_names(d: &Dump, want: Stage) -> Vec<&'static str> {
    let names = Mutex::new(Vec::new());
    build(
        d,
        want,
        &mut |s| names.lock().unwrap().push(s),
        &Cancel::new(),
    )
    .unwrap();
    names.into_inner().unwrap()
}

fn check_graph_stage_intact(d: &Dump) {
    let idx = StoredIndex::open(&d.dir).unwrap();
    assert_eq!(idx.stage(), Stage::Graph);
    idx.view().unwrap();
}

#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixture_cancel_latency() {
    let mut worst = Duration::ZERO;
    for variant in VARIANTS {
        let d = open(variant, "latency");
        remove(&d.dir);
        // A whole build, for the timings of the thread cancels.
        let t = Instant::now();
        let names = stage_names(&d, Stage::Full);
        let whole = t.elapsed();
        remove(&d.dir);
        println!("{variant}: full build {:.1} ms", ms(whole));

        // New index: at each stage.
        let mut line = String::new();
        for &at in &names {
            let l = cancel_at_stage(&d, Stage::Full, at);
            assert!(!d.dir.exists(), "{variant} at {at}: folder left");
            worst = worst.max(l);
            line.push_str(&format!(" {at} {:.2}", ms(l)));
        }
        println!("  new index, cancel at stage start (ms):{line}");

        // New index: from another thread, at fractions of a whole build.
        let mut line = String::new();
        for fraction in [0.1, 0.25, 0.5, 0.75, 0.9] {
            let cancel = Cancel::new();
            let delay = whole.mul_f64(fraction);
            let (r, set, done) = std::thread::scope(|sc| {
                let c = cancel.clone();
                let h = sc.spawn(move || {
                    std::thread::sleep(delay);
                    let t = Instant::now();
                    c.cancel();
                    t
                });
                let r = build(&d, Stage::Full, &mut |_| {}, &cancel);
                let done = Instant::now();
                (r, h.join().unwrap(), done)
            });
            match r {
                Err(IndexError::Cancelled) => {
                    assert!(!d.dir.exists());
                    let l = done.saturating_duration_since(set);
                    worst = worst.max(l);
                    line.push_str(&format!(" {fraction}: {:.2}", ms(l)));
                }
                Ok(_) => {
                    assert!(set >= done, "{variant} {fraction}: not cancelled");
                    line.push_str(&format!(" {fraction}: finished first"));
                    remove(&d.dir);
                }
                Err(e) => panic!("{e}"),
            }
        }
        println!("  new index, cancel from a thread (ms):{line}");

        // Upgrade: at each full-stage step.
        remove(&d.dir);
        build(&d, Stage::Graph, &mut |_| {}, &Cancel::new()).unwrap();
        let before: Vec<_> = std::fs::read_dir(&d.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let mut line = String::new();
        for &at in names.iter().skip_while(|&&s| s != "offsets").skip(1) {
            let l = cancel_at_stage(&d, Stage::Full, at);
            worst = worst.max(l);
            check_graph_stage_intact(&d);
            let mut now: Vec<_> = std::fs::read_dir(&d.dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            now.retain(|n| n != "used");
            let mut b = before.clone();
            b.retain(|n| n != "used");
            now.sort();
            b.sort();
            assert_eq!(now, b, "{variant} upgrade at {at}: files left");
            line.push_str(&format!(" {at} {:.2}", ms(l)));
        }
        println!("  upgrade, cancel at stage start (ms):{line}");
        // And it completes afterwards.
        let r = build(&d, Stage::Full, &mut |_| {}, &Cancel::new()).unwrap();
        assert_eq!(r.built, vec![Stage::Full]);
        remove(&d.dir);
    }
    println!("worst cancel latency: {:.2} ms", ms(worst));
    let _ = std::fs::remove_dir(index_root());
}

/// Full builds without a cancel, through `ensure_index` alone (so that the same test runs on
/// the code before the checks existed).
#[test]
#[ignore = "needs the generated fixture dumps in target/fixtures"]
fn fixture_build_times() {
    for variant in VARIANTS {
        let d = open(variant, "times");
        let mut times: Vec<f64> = (0..7)
            .map(|_| {
                remove(&d.dir);
                let t = Instant::now();
                ensure_index(
                    &d.src,
                    &d.path,
                    &d.fp,
                    &d.dir,
                    Stage::Full,
                    false,
                    &BuildOptions::default(),
                    &mut |_| {},
                )
                .unwrap();
                ms(t.elapsed())
            })
            .collect();
        remove(&d.dir);
        times.sort_by(f64::total_cmp);
        println!(
            "{variant}: full build min {:.1} ms, median {:.1} ms",
            times[0], times[3]
        );
    }
    let _ = std::fs::remove_dir(index_root());
}

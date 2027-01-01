//! Compares two ways of getting a 512 MiB `u32` array into an index folder:
//!
//! - `mapped`: fill a file-backed array (`IndexWriter::array`) from 8 threads;
//! - `copied`: fill a `HugePageArray` from 8 threads, then `IndexWriter::write_array`.
//!
//! One path per process, so peak RSS is not mixed up between them:
//!
//! ```text
//! cargo run --release -p verne-store --example write_paths -- mapped target/bench-write
//! cargo run --release -p verne-store --example write_paths -- copied target/bench-write
//! ```
//!
//! Add `sync` as a third argument to `fsync` in `finish`. Linux only for the RSS figures.
#![allow(clippy::print_stdout)]

use std::error::Error;
use std::path::PathBuf;
use std::time::Instant;

use verne_store::index::{DumpInfo, IndexWriter, Stage, WriterOptions};
use verne_store::{Fingerprint, HugePageArray, MemorySource};

const LEN: u64 = 128 << 20; // 512 MiB of u32
const THREADS: usize = 8;

fn fill(a: &mut [u32]) {
    let chunk = a.len().div_ceil(THREADS);
    std::thread::scope(|s| {
        for (c, part) in a.chunks_mut(chunk).enumerate() {
            s.spawn(move || {
                let base = c * chunk;
                for (i, x) in part.iter_mut().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *x = (base + i) as u32;
                    }
                }
            });
        }
    });
}

fn status(key: &str) -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_owned()))
        })
        .unwrap_or_else(|| "?".to_owned())
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "?".to_owned(),
        |s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .ok_or("usage: write_paths mapped|copied <dir> [sync]")?;
    let root = PathBuf::from(args.next().ok_or("missing <dir>")?);
    let sync = args.next().as_deref() == Some("sync");
    let fp = Fingerprint::compute(
        &MemorySource::new(mode.clone().into_bytes()),
        std::time::UNIX_EPOCH,
    )?;
    let dir = root.join(fp.folder_name());
    let _ = std::fs::remove_dir_all(&dir);
    let load_before = load();

    let start = Instant::now();
    let w = IndexWriter::create(&dir, DumpInfo::new(&dir, &fp), WriterOptions { sync })?;
    let (fill_s, write_s, rss_anon, rss_file);
    match mode.as_str() {
        "mapped" => {
            let mut a = w.array::<u32>("x", LEN)?;
            fill(&mut a);
            fill_s = start.elapsed().as_secs_f64();
            (rss_anon, rss_file) = (status("RssAnon:"), status("RssFile:"));
            drop(a);
            write_s = 0.0;
        }
        "copied" => {
            let mut a = HugePageArray::<u32>::zeroed(usize::try_from(LEN)?);
            fill(&mut a);
            fill_s = start.elapsed().as_secs_f64();
            let t = Instant::now();
            w.write_array("x", &a)?;
            write_s = t.elapsed().as_secs_f64();
            (rss_anon, rss_file) = (status("RssAnon:"), status("RssFile:"));
        }
        other => return Err(format!("unknown mode {other:?}").into()),
    }
    w.finish(Stage::Graph, &())?;
    let total = start.elapsed().as_secs_f64();
    println!(
        "{mode:6} sync={sync:5} total {total:.3}s (fill {fill_s:.3}s, write {write_s:.3}s) \
         peak RSS {} | before drop: anon {rss_anon}, file {rss_file} | load before: {load_before}",
        status("VmHWM:"),
    );
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

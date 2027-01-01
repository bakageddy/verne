//! `verne debug report`: builds the index in memory and prints the leak report (becomes
//! `verne report` once the persisted index lands). Timings and memory go to stderr.

use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use verne_engine::{HeapView, Options, Stacks, TextReport, ThreadNames, analyze, thread_objects};
use verne_index::{FrontOptions, IndexOptions, build_index, scan};
use verne_store::FileSource;

use crate::{output, rss};

/// Output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    Text,
    Json,
}

#[derive(Debug)]
pub(crate) struct Args<'a> {
    pub dump: &'a Path,
    pub threshold: f64,
    pub format: Format,
    pub threads: usize,
}

pub(crate) fn run(args: &Args<'_>) -> anyhow::Result<()> {
    let dump = args.dump;
    let load = rss::load_average();
    let src = FileSource::open(dump)?;
    let t0 = Instant::now();
    let s = scan(&src).with_context(|| format!("scanning {}", dump.display()))?;
    let opts = IndexOptions {
        front: FrontOptions::default(),
        ..IndexOptions::default()
    };
    let hi = build_index(&src, &s, &opts, &mut |_| {})
        .with_context(|| format!("indexing {}", dump.display()))?;
    let index_s = t0.elapsed().as_secs_f64();

    let rss_before = rss::current_rss_bytes();
    let reset = rss::reset_peak_rss();
    let t = Instant::now();
    let view = HeapView::from_index(&hi)?;
    let threads = thread_objects(&view);
    let mut buf = Vec::new();
    let names = ThreadNames::resolve(&threads, |id| match hi.address_of(id) {
        Some(a) => hi.thread_name(&src, &s, a, &mut buf),
        None => Ok(None),
    })?;
    let names_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let report = analyze(
        &view,
        Some(Stacks::from_scan(&s)),
        &names,
        &Options {
            threshold_percent: args.threshold,
            thread_details: args.threads,
            ..Options::default()
        },
    );
    let analysis_s = t.elapsed().as_secs_f64();
    let peak = rss::peak_rss_bytes();

    match args.format {
        Format::Json => output::serialize(&report)?,
        Format::Text => output::text(&TextReport::new(&report))?,
    }
    let extra = match (reset, rss_before, peak) {
        (true, Some(b), Some(p)) => format!("{} MiB", p.saturating_sub(b) >> 20),
        _ => "unknown".to_owned(),
    };
    output::note(&format_args!(
        "index {index_s:.2} s, thread names {names_s:.3} s, analysis {analysis_s:.3} s, \
         peak RSS over the index during names and analysis {extra}, load {load:?}"
    ));
    Ok(())
}

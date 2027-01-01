//! `verne report`: the leak report over the stored index (suspects, where their memory
//! accumulates, what keeps them alive, threads, top consumers). It is the "whole analysis"
//! command, so it builds the full stage when it is missing. JSON: `docs/report-json.md`.

use std::path::Path;

use verne_engine::{
    DumpReader, Excludes, HeapView, Objects, Options, Stacks, TextReport, ThreadNames,
    analyze_with, thread_name, thread_objects,
};

use super::{Context, Needs, Opened};
use crate::output::{self, Format};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threshold: f64,
    pub(crate) detailed_threads: usize,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "report",
            build: true,
        },
        a.threads,
    )?;
    let view = o.index.view()?;
    let reader = DumpReader::new(&view, &o.dump.src);
    let objects = Objects::new(&view, &reader);
    let heap = HeapView::from_view(&view)?;
    let stacks = Stacks::from_tables(&view.strings, o.index.tables()?);
    let names = ThreadNames::resolve(&thread_objects(&heap), |t| thread_name(&objects, t))?;
    let filter = Excludes::leak_suspects(objects);
    let report = analyze_with(
        &heap,
        Some(stacks),
        &names,
        &filter,
        &Options {
            threshold_percent: a.threshold,
            thread_details: a.detailed_threads,
            ..Options::default()
        },
    );
    if let Some(e) = filter.take_error() {
        return Err(e.into());
    }
    match ctx.format {
        Format::Json => output::serialize(&report),
        Format::Table => output::text(&TextReport::new(&report)),
    }
}

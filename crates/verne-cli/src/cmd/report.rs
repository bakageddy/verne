//! `verne report`: the leak report over the stored index (suspects, where their memory
//! accumulates, what keeps them alive, threads, top consumers). It is the "whole analysis"
//! command, so it builds the full stage when it is missing. JSON: `docs/report-json.md`.

use std::path::Path;

use verne_engine::{
    Comparison, ComparisonOptions, ComparisonText, DumpReader, Excludes, HeapView, Objects,
    Options, Report, Stacks, TextReport, ThreadNames, analyze_with, compare_suspects, thread_name,
    thread_objects,
};

use super::{Context, Needs, Opened};
use crate::output::{self, Format};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threshold: f64,
    pub(crate) detailed_threads: usize,
    pub(crate) threads: Option<usize>,
    /// An older dump of the same program: adds what grew since it.
    pub(crate) baseline: Option<&'a Path>,
}

/// The report with the comparison section (`comparison` in `docs/report-json.md`).
#[derive(serde::Serialize)]
struct WithBaseline<'r, 'a> {
    #[serde(flatten)]
    report: &'r Report<'a>,
    comparison: BaselineSection<'r, 'a>,
}

#[derive(serde::Serialize)]
struct BaselineSection<'r, 'a> {
    baseline: &'r Path,
    #[serde(flatten)]
    comparison: &'r Comparison<'a>,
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
    let Some(baseline) = a.baseline else {
        return match ctx.format {
            Format::Json => output::serialize(&report),
            Format::Table => output::text(&TextReport::new(&report)),
        };
    };
    // The baseline needs the full stage too; like the report, build it when it is missing.
    let b = Opened::open(
        ctx,
        baseline,
        Needs::Full {
            what: "report --baseline",
            build: true,
        },
        a.threads,
    )?;
    let bv = b.index.view()?;
    let bheap = HeapView::from_view(&bv)?;
    let comparison = compare_suspects(
        &bv,
        &view,
        &bheap,
        &heap,
        &ComparisonOptions {
            threshold_percent: a.threshold,
            ..ComparisonOptions::default()
        },
    )?;
    match ctx.format {
        Format::Json => output::serialize(&WithBaseline {
            report: &report,
            comparison: BaselineSection {
                baseline,
                comparison: &comparison,
            },
        }),
        Format::Table => output::text(&format!(
            "{}\n{}",
            TextReport::new(&report),
            ComparisonText(&comparison)
        )),
    }
}

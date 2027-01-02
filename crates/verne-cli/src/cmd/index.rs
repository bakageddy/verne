//! `verne index`: build what is missing of a dump's index, reuse what exists.

use std::path::Path;

use serde_json::{Value as Json, json};
use verne_index::disk::{BuildReport, PlacementPolicy, storage_name};
use verne_store::index::Stage;

use super::{Context, Dump};
use crate::output::{self, Format};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) full: bool,
    pub(crate) force: bool,
    pub(crate) threads: Option<usize>,
    pub(crate) placement: PlacementPolicy,
    pub(crate) no_mmap: bool,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let dump = Dump::open(ctx, a.dump, a.no_mmap)?;
    let want = if a.full { Stage::Full } else { Stage::Graph };
    let report = dump.ensure(want, a.force, ctx.threads(a.threads), a.placement)?;
    match ctx.format {
        Format::Json => output::json(&report_json(&dump, &report)),
        Format::Table => output::text(&report_table(&dump, &report)),
    }
}

fn stages(s: &[Stage]) -> Vec<&'static str> {
    s.iter().map(|s| s.name()).collect()
}

pub(crate) fn report_json(dump: &Dump, r: &BuildReport) -> Json {
    let m = &r.meta;
    let timings: serde_json::Map<String, Json> = r
        .times
        .iter()
        .map(|t| (format!("{}_s", t.stage), json!(t.seconds)))
        .collect();
    json!({
        "format": "verne-index/1",
        "dump": dump.path.display().to_string(),
        "index_dir": r.dir.display().to_string(),
        "stage": r.stage.name(),
        "built": stages(&r.built),
        "rebuilt_because": r.rebuilt,
        "storage": storage_name(dump.scratch),
        "counts": {
            "objects": m.graph.objects,
            "classes": m.graph.classes,
            "outbound_edges": m.graph.outbound_edges,
            "gc_roots": m.graph.gc_roots,
            "thread_local_roots": m.graph.thread_local_roots,
            "strings": m.graph.strings,
            "reachable_objects": m.full.as_ref().map(|f| f.reachable_objects),
            "reachable_bytes": m.full.as_ref().map(|f| f.reachable_bytes),
            "unreachable_objects": m.full.as_ref().map(|f| f.unreachable_objects),
            "unreachable_bytes": m.full.as_ref().map(|f| f.unreachable_bytes),
            "inbound_edges": m.full.as_ref().map(|f| f.inbound_edges),
        },
        "timings": timings,
        "seconds": r.seconds,
    })
}

fn report_table(dump: &Dump, r: &BuildReport) -> String {
    let m = &r.meta;
    let built = if r.built.is_empty() {
        "nothing (already indexed)".to_owned()
    } else {
        stages(&r.built).join(", ")
    };
    let mut rows = vec![
        ("dump", dump.path.display().to_string()),
        ("index", r.dir.display().to_string()),
        ("stage", r.stage.name().to_owned()),
        ("storage", storage_name(dump.scratch).to_owned()),
        ("built", built),
        ("objects", output::count(m.graph.objects)),
        ("classes", output::count(m.graph.classes)),
        ("references", output::count(m.graph.outbound_edges)),
        ("gc roots", output::count(m.graph.gc_roots)),
    ];
    if let Some(f) = &m.full {
        rows.push((
            "reachable",
            format!(
                "{} objects, {}",
                output::count(f.reachable_objects),
                output::bytes(f.reachable_bytes)
            ),
        ));
        rows.push((
            "unreachable",
            format!(
                "{} objects, {}",
                output::count(f.unreachable_objects),
                output::bytes(f.unreachable_bytes)
            ),
        ));
    }
    if !r.times.is_empty() {
        let steps: Vec<String> = r
            .times
            .iter()
            .filter(|t| t.seconds >= 0.001)
            .map(|t| format!("{} {}", t.stage, output::seconds(t.seconds)))
            .collect();
        rows.push(("steps", steps.join(", ")));
    }
    rows.push(("time", output::seconds(r.seconds)));
    output::fields(&rows)
}

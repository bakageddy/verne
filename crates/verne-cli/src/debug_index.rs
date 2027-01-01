//! `verne debug index`: the whole in-memory pipeline (front end and graph kernels) with
//! per-stage times, memory and counts. The largest retainers are in `verne debug report`.

use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use serde_json::json;
use verne_index::verne_graph::VIRTUAL_ROOT;
use verne_index::{FrontOptions, HeapIndex, IndexOptions, build_index, scan};
use verne_store::{DumpSource, FileSource};

use crate::{output, rss};

/// Rows in the unreachable-by-class table.
const TOP: usize = 20;

pub(crate) fn run(dump: &Path, threads: usize) -> anyhow::Result<()> {
    let load_before = rss::load_average();
    let src = FileSource::open(dump)?;
    let t0 = Instant::now();
    let s = scan(&src).with_context(|| format!("scanning {}", dump.display()))?;
    let scan_s = t0.elapsed().as_secs_f64();
    let opts = IndexOptions {
        front: FrontOptions {
            threads,
            ..FrontOptions::default()
        },
        ..IndexOptions::default()
    };
    // RSS at the start of each stage: where the memory goes.
    let mut rss_at: Vec<(&'static str, Option<u64>)> = Vec::new();
    let hi = build_index(&src, &s, &opts, &mut |stage| {
        rss_at.push((stage, rss::current_rss_bytes()));
    })
    .with_context(|| format!("indexing {}", dump.display()))?;
    let index_s = hi.total_seconds();
    let peak_rss = rss::peak_rss_bytes();
    let faults = rss::page_faults();
    let load_after = rss::load_average();

    let mut stages = serde_json::Map::new();
    stages.insert("scan_s".into(), json!(scan_s));
    for st in &hi.times {
        stages.insert(format!("{}_s", st.stage), json!(st.seconds));
    }
    let front_s: f64 = hi
        .times
        .iter()
        .take_while(|t| t.stage != "offsets")
        .map(|t| t.seconds)
        .sum();
    let value = json!({
        "dump": { "path": dump.display().to_string(), "size_bytes": src.len() },
        "threads": hi.threads,
        "load_average_before": load_before,
        "load_average_after": load_after,
        "timing": {
            "stages": stages,
            "front_end_s": scan_s + front_s,
            "graph_s": index_s - front_s,
            "total_s": scan_s + index_s,
        },
        "memory": {
            "peak_rss_bytes": peak_rss,
            "rss_at_stage_start": rss_at.iter()
                .map(|(s, b)| json!({ "stage": s, "rss_bytes": b })).collect::<Vec<_>>(),
            "minor_page_faults": faults.map(|f| f[0]),
            "major_page_faults": faults.map(|f| f[1]),
        },
        "counts": {
            "objects": hi.objects,
            "classes": hi.classes.len(),
            "outbound_edges": hi.outbound.edge_count(),
            "inbound_edges": hi.inbound.edge_count(),
            "gc_roots": hi.roots.entries.len(),
            "thread_local_roots": hi.roots.thread_locals.len(),
            "reachable_objects": hi.reachable,
            "reachable_bytes": hi.reachable_bytes,
            "unreachable_objects": hi.unreachable_objects,
            "unreachable_bytes": hi.unreachable_bytes,
            "top_level_dominators": hi.idom.iter().filter(|&&d| d == VIRTUAL_ROOT).count(),
        },
        "unreachable_by_class": hi.unreachable.iter().take(TOP).map(|u| json!({
            "class": class_name(&hi, u.class),
            "objects": u.objects,
            "shallow_bytes": u.shallow_bytes,
        })).collect::<Vec<_>>(),
    });
    output::json(&value)
}

fn class_name(hi: &HeapIndex, class: u32) -> &str {
    hi.classes.get(class).map_or("?", |c| c.name.as_str())
}

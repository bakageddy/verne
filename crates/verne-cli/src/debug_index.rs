//! `verne debug index`: the whole in-memory pipeline (front end and graph kernels) with
//! per-stage times, memory, counts, and the seed of the leak report: the objects and the threads
//! with the largest retained sizes.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use serde_json::{Value as Json, json};
use verne_hprof::GcRootKind;
use verne_index::verne_graph::{NONE, VIRTUAL_ROOT};
use verne_index::{FrontOptions, HeapIndex, IndexOptions, Scan, build_index, scan};
use verne_store::{DumpSource, FileSource};

use crate::{output, rss};

/// Rows in each top table.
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

    let t = Instant::now();
    let top_objects = top_objects(&hi);
    let top_threads = top_threads(&src, &s, &hi)?;
    let report_s = t.elapsed().as_secs_f64();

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
            "report_s": report_s,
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
        "top_retained_objects": top_objects,
        "top_retained_threads": top_threads,
    });
    output::json(&value)
}

fn class_name(hi: &HeapIndex, class: u32) -> &str {
    hi.classes.get(class).map_or("?", |c| c.name.as_str())
}

#[allow(clippy::cast_precision_loss)]
fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * part as f64 / whole as f64
    }
}

fn object_json(hi: &HeapIndex, id: u32) -> Json {
    let retained = hi.retained.get(id as usize).copied().unwrap_or(0);
    let idom = hi.idom.get(id as usize).copied().unwrap_or(NONE);
    // A class object is shown as the class it is (its own class is java.lang.Class).
    let class = if id < hi.address_index.class_count() {
        format!("class {}", class_name(hi, id))
    } else {
        hi.class_of(id)
            .map_or("?", |c| class_name(hi, c))
            .to_owned()
    };
    json!({
        "id": id,
        "address": format!("{:#x}", hi.address_of(id).unwrap_or(0)),
        "class": class,
        "shallow_bytes": hi.shallow_of(id),
        "retained_bytes": retained,
        "retained_objects": hi.subtree.get(id as usize),
        "percent_of_reachable": percent(retained, hi.reachable_bytes),
        "dominator": if idom == VIRTUAL_ROOT { Json::Null } else { json!(idom) },
    })
}

/// The `TOP` objects with the largest retained sizes (ties by lower id), one pass.
fn top_objects(hi: &HeapIndex) -> Vec<Json> {
    let mut heap: BinaryHeap<Reverse<(u64, Reverse<u32>)>> = BinaryHeap::with_capacity(TOP + 1);
    for (id, &r) in (0u32..).zip(hi.retained.iter()) {
        if heap.len() < TOP
            || heap
                .peek()
                .is_some_and(|Reverse(min)| (r, Reverse(id)) > *min)
        {
            heap.push(Reverse((r, Reverse(id))));
            if heap.len() > TOP {
                heap.pop();
            }
        }
    }
    let mut ids: Vec<(u64, Reverse<u32>)> = heap.into_iter().map(|Reverse(k)| k).collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    ids.into_iter()
        .map(|(_, Reverse(id))| object_json(hi, id))
        .collect()
}

/// The `TOP` thread objects (`ROOT_THREAD_OBJECT` roots) with the largest retained sizes, with
/// their names where the `java.lang.Thread.name` string can be read.
fn top_threads<S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    hi: &HeapIndex,
) -> anyhow::Result<Vec<Json>> {
    let mut threads: Vec<u32> = hi
        .roots
        .entries
        .iter()
        .filter(|r| r.kind == GcRootKind::ThreadObject)
        .map(|r| r.object)
        .collect();
    threads.sort_unstable();
    threads.dedup();
    let retained = |id: u32| hi.retained.get(id as usize).copied().unwrap_or(0);
    threads.sort_by_key(|&id| (Reverse(retained(id)), id));
    let total = threads.len();
    let mut buf = Vec::new();
    let mut rows = Vec::with_capacity(TOP);
    for &id in threads.iter().take(TOP) {
        let mut row = object_json(hi, id);
        let name = match hi.address_of(id) {
            Some(a) => hi.thread_name(src, scan, a, &mut buf)?,
            None => None,
        };
        if let Json::Object(m) = &mut row {
            m.insert("name".into(), json!(name));
            m.insert("of_threads".into(), json!(total));
        }
        rows.push(row);
    }
    Ok(rows)
}

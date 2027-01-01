//! `verne debug graph`: the index front end (scan, pass 1, pass 2) with timings and counts as
//! one JSON object; optionally writes the raw graph as little-endian `u32` files.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use serde_json::{Map, Value as Json, json};
use verne_hprof::GcRootKind;
use verne_index::{FrontEnd, FrontOptions, build_raw_graph, scan};
use verne_store::{DumpSource, FileSource, ReadMode};

use crate::debug_scan::mb_per_s;
use crate::{output, rss};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threads: usize,
    pub(crate) pending_limit: u64,
    pub(crate) out: Option<&'a Path>,
    pub(crate) window: u64,
    pub(crate) mode: ReadMode,
}

pub(crate) fn run(a: &Args<'_>) -> anyhow::Result<()> {
    let load_before = rss::load_average();
    let src = FileSource::open_with(a.dump, a.mode)?;
    let sampler = rss::Sampler::start();
    let t0 = Instant::now();
    let s = scan(&src).with_context(|| format!("scanning {}", a.dump.display()))?;
    let scan_s = t0.elapsed().as_secs_f64();
    let opts = FrontOptions {
        threads: a.threads,
        window: a.window,
        pending_limit: a.pending_limit,
        ..FrontOptions::default()
    };
    let fe = build_raw_graph(&src, &s, &opts)
        .with_context(|| format!("building the raw graph of {}", a.dump.display()))?;
    let front_s = fe.times.total();
    let total_s = scan_s + front_s;
    let peak_rss = rss::peak_rss_bytes();
    let end_kinds = rss::rss_kinds();
    let peaks = sampler.stop();
    let load_after = rss::load_average();

    let written = match a.out {
        Some(dir) => {
            let t = Instant::now();
            let files = write_graph(dir, &fe)?;
            Some(json!({ "dir": dir.display().to_string(), "files": files,
                         "seconds": t.elapsed().as_secs_f64() }))
        }
        None => None,
    };

    let g = &fe.graph;
    let array_bytes = |n: usize| (n as u64) * 4;
    let output_bytes = array_bytes(g.degree().len())
        + array_bytes(g.targets().len())
        + array_bytes(g.shallow().len());
    let size = src.len();
    let cap = verne_index::size_cap(size);
    let layout_offsets = layout_offsets(&fe.classes);
    let t = &fe.times;
    let value = json!({
        "dump": { "path": a.dump.display().to_string(), "size_bytes": size, "mapped": src.is_mapped() },
        "threads": fe.threads,
        "units": fe.units.len(),
        "load_average_before": load_before,
        "load_average_after": load_after,
        "counts": counts_json(&fe),
        "dropped": dropped_json(&fe),
        "class_histogram": histogram_json(&fe),
        "layout": {
            "id_size": fe.layout.id_size.bytes(),
            "compressed_refs": fe.layout.compressed_refs,
            "ref_size": fe.layout.ref_size,
            "pointer_size": fe.layout.pointer_size,
            "object_alignment": fe.layout.object_alignment,
            "address_gcd": fe.layout.address_gcd,
            "address_ordered": fe.index.is_address_ordered(),
            "granule": fe.layout.granule,
        },
        "address_index": {
            "chunks_1mib": fe.index.bitmap().chunks(),
            "heap_bytes": fe.index.heap_bytes(),
            "cap_bytes": cap,
        },
        "class_layouts": {
            "offsets": layout_offsets,
            "bytes": layout_offsets * 4,
            "cap_bytes": cap,
        },
        "timing": {
            "scan_s": scan_s,
            "plan_units_s": t.plan_units,
            "pass1_s": t.pass1,
            "permutation_s": t.permutation,
            "class_table_s": t.class_table,
            "roots_s": t.roots,
            "pass2_s": t.pass2,
            "total_s": total_s,
            "file_mb_per_s": mb_per_s(size, total_s),
            "objects_per_s": per_s(g.node_count(), total_s),
            "edges_per_s": per_s(g.edge_count(), total_s),
        },
        "io": {
            "pass1_bytes_read": fe.pass1_bytes_read,
            "pass2_bytes_read": g.stats.bytes_read,
            "pass2_read_calls": g.stats.read_calls,
        },
        "memory": {
            "peak_rss_bytes": peak_rss,
            "peak_anon_bytes": peaks.map(|p| p[0]),
            "peak_file_bytes": peaks.map(|p| p[1]),
            "end_anon_bytes": end_kinds.map(|k| k[0]),
            "end_file_bytes": end_kinds.map(|k| k[1]),
            "peak_sample_interval_ms": rss::SAMPLE_INTERVAL.as_millis(),
            "output_array_bytes": output_bytes,
            "peak_rss_minus_output": peak_rss.map(|p| p.saturating_sub(output_bytes)),
            "scan_string_bytes": s.strings.heap_bytes(),
        },
        "written": written,
    });
    output::json(&value)
}

#[allow(clippy::cast_precision_loss)]
fn per_s(n: u64, seconds: f64) -> Option<f64> {
    (seconds > 0.0).then(|| n as f64 / seconds)
}

fn counts_json(fe: &FrontEnd<'_>) -> Json {
    let g = &fe.graph;
    let c = &fe.counts;
    let mut by_kind = Map::new();
    for kind in GcRootKind::ALL {
        let n = fe.roots.entries.iter().filter(|r| r.kind == kind).count();
        if n > 0 {
            by_kind.insert(kind.name().to_owned(), json!(n));
        }
    }
    let shallow_total: u64 = g
        .shallow()
        .iter()
        .zip(0u32..)
        .map(|(&s, i)| {
            if s == verne_index::SHALLOW_OVERFLOW {
                g.shallow_of(i).unwrap_or(0)
            } else {
                u64::from(s)
            }
        })
        .sum();
    json!({
        "objects": g.node_count(),
        "objects_in_file": c.objects(),
        "synthetic_objects": g.node_count() - c.objects(),
        "classes": fe.classes.len(),
        "placeholder_classes": fe.classes.placeholders,
        "instances": c.instances,
        "object_arrays": c.object_arrays,
        "primitive_arrays": c.primitive_arrays,
        "edges": g.edge_count(),
        "gc_roots": fe.roots.entries.len(),
        "gc_roots_by_kind": by_kind,
        "thread_local_roots": fe.roots.thread_locals.len(),
        "thread_local_edges": g.stats.thread_local_edges,
        "max_pending_bytes": g.stats.max_pending_bytes,
        "shallow_bytes_total": shallow_total,
        "shallow_overflow_objects": g.shallow_overflow.len(),
    })
}

fn dropped_json(fe: &FrontEnd<'_>) -> Json {
    let st = &fe.graph.stats;
    json!({
        "null_instance_fields": st.null_fields,
        "null_array_elements": st.null_elements,
        "unresolved_references": st.unresolved_refs,
        "unresolved_references_breakdown": unresolved_json(fe),
        "unresolved_static_references": st.unresolved_statics,
        "unresolved_class_loaders": st.unresolved_loaders,
        "roots_without_object": fe.roots.missing_objects,
        "thread_locals_without_thread_object": fe.roots.lost_thread_locals,
        "synthesized_sticky_class_roots": fe.roots.synthesized_sticky_classes,
        "short_instances": st.short_instances,
        "long_instances": st.long_instances,
        "duplicate_class_dumps": fe.classes.duplicate_class_dumps,
    })
}

/// Number of classes in the histogram table.
const HISTOGRAM_TOP: usize = 20;

/// The classes with the most shallow bytes. Counts include unreachable objects (pass 2 runs
/// before reachability), so they are not MAT's histogram, which counts reachable objects only.
fn histogram_json(fe: &FrontEnd<'_>) -> Json {
    let h = &fe.graph.histogram;
    let top: Vec<Json> = h
        .top_by_shallow(HISTOGRAM_TOP)
        .into_iter()
        .map(|c| {
            // The name is borrowed from the class table; `json!` copies it into the output
            // value here, at printing time.
            json!({
                "class": fe.classes.get(c).map_or("?", |k| k.name.as_str()),
                "instances": h.instances(c),
                "shallow_bytes": h.shallow_bytes(c),
            })
        })
        .collect();
    json!({
        "note": "all objects in the dump, reachable or not (MAT's histogram counts reachable objects only)",
        "classes_with_instances": h.classes_with_instances(),
        "instances": h.total_instances(),
        "shallow_bytes": h.total_shallow_bytes(),
        "top_by_shallow_bytes": top,
    })
}

/// Where the dropped references are: holder kind, address range, holding classes (top 10).
fn unresolved_json(fe: &FrontEnd<'_>) -> Json {
    let st = &fe.graph.stats;
    let by_class: Vec<Json> = fe
        .graph
        .unresolved_by_class
        .iter()
        .take(10)
        .map(|&(c, n)| {
            // Borrowed from the class table; `json!` copies it into the output value.
            let name = fe.classes.get(c).map_or("?", |k| k.name.as_str());
            json!({ "class": name, "references": n })
        })
        .collect();
    json!({
        "instance_fields": st.unresolved_fields,
        "array_elements": st.unresolved_elements,
        "inside_heap_range": st.unresolved_inside_heap,
        "outside_heap_range": st.unresolved_outside_heap,
        "holder_classes": fe.graph.unresolved_by_class.len(),
        "top_holder_classes": by_class,
    })
}

/// Writes `values` as little-endian `u32`s; returns the byte count.
fn write_u32s(path: &Path, values: impl Iterator<Item = u32>) -> anyhow::Result<u64> {
    let f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let mut n = 0u64;
    for v in values {
        w.write_all(&v.to_le_bytes())?;
        n += 4;
    }
    w.flush()?;
    Ok(n)
}

fn write_graph(dir: &Path, fe: &FrontEnd<'_>) -> anyhow::Result<Json> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let g = &fe.graph;
    let mut files = Map::new();
    let mut put = |name: &str, bytes: u64| {
        files.insert(name.to_owned(), json!(bytes));
    };
    put(
        "degree.u32",
        write_u32s(&dir.join("degree.u32"), g.degree().iter().copied())?,
    );
    put(
        "targets.u32",
        write_u32s(&dir.join("targets.u32"), g.targets().iter().copied())?,
    );
    put(
        "shallow.u32",
        write_u32s(&dir.join("shallow.u32"), g.shallow().iter().copied())?,
    );
    let none = u32::MAX;
    let roots = fe.roots.entries.iter().flat_map(|r| {
        [
            r.object,
            u32::try_from(r.kind.index()).unwrap_or(none),
            r.thread_serial.unwrap_or(none),
            r.frame.unwrap_or(none),
        ]
    });
    put("roots.u32", write_u32s(&dir.join("roots.u32"), roots)?);
    let locals = fe.roots.thread_locals.iter().flat_map(|t| {
        [
            t.thread,
            t.object,
            u32::try_from(t.kind.index()).unwrap_or(none),
            t.frame.unwrap_or(none),
        ]
    });
    put(
        "thread_locals.u32",
        write_u32s(&dir.join("thread_locals.u32"), locals)?,
    );
    let kinds: Vec<Json> = GcRootKind::ALL
        .iter()
        .map(|k| json!({ "index": k.index(), "name": k.name() }))
        .collect();
    let meta = json!({
        "format": "verne-raw-graph/1",
        "endianness": "little",
        "nodes": g.node_count(),
        "edges": g.edge_count(),
        "classes": fe.classes.len(),
        "class_ids": format!("0..{}", fe.classes.len()),
        "system_class_loader_id": fe.index.system_loader(),
        "java_lang_class_id": fe.classes.java_lang_class,
        "gc_roots": fe.roots.entries.len(),
        "thread_locals": fe.roots.thread_locals.len(),
        "shallow_overflow": g.shallow_overflow.iter()
            .map(|&(id, size)| json!({ "id": id, "bytes": size })).collect::<Vec<_>>(),
        "files": {
            "degree.u32": "out-degree per raw id (nodes entries)",
            "targets.u32": "adjacency lists concatenated in raw-id order (edges entries); the first entry of each list is the object's class id",
            "shallow.u32": "shallow size in bytes per raw id; 4294967295 = see shallow_overflow",
            "roots.u32": "virtual-root targets, 4 u32 per root: object id, kind index, thread serial, frame (4294967295 = none)",
            "thread_locals.u32": "thread-scoped roots turned into edges from their thread, 4 u32 each: thread id, object id, kind index, frame",
        },
        "root_kinds": kinds,
    });
    let meta_path = dir.join("meta.json");
    let f =
        File::create(&meta_path).with_context(|| format!("creating {}", meta_path.display()))?;
    serde_json::to_writer_pretty(BufWriter::new(f), &meta)?;
    put("meta.json", std::fs::metadata(&meta_path)?.len());
    Ok(Json::Object(files))
}

/// Reference-field offsets in the class table's layouts, all classes together.
fn layout_offsets(classes: &verne_index::ClassTable) -> u64 {
    (0..u32::try_from(classes.len()).unwrap_or(u32::MAX))
        .map(|c| classes.ref_offsets(c).len() as u64)
        .sum()
}

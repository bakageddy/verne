//! `verne debug scan`: stage 0 and pass-1 statistics with timings, as one JSON object.

use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use serde_json::{Value as Json, json};
use verne_hprof::{BasicType, GcRootKind, tag};
use verne_index::{Pass1, Pass1Options, Scan, UnitOptions, pass1, plan_units, scan};
use verne_store::{DumpSource, FileSource, ReadMode};

use crate::{output, rss};

pub(crate) fn run(dump: &Path, threads: usize, mode: ReadMode) -> anyhow::Result<()> {
    let src = FileSource::open_with(dump, mode)?;
    let t0 = Instant::now();
    let s = scan(&src).with_context(|| format!("scanning {}", dump.display()))?;
    let scan_s = t0.elapsed().as_secs_f64();

    let t1 = Instant::now();
    let units = plan_units(&src, s.header.id_size, &s.segments, &UnitOptions::default())
        .with_context(|| format!("planning units of {}", dump.display()))?;
    let opts = Pass1Options {
        threads,
        ..Pass1Options::default()
    };
    let p = pass1(&src, s.header.id_size, units, &opts)
        .with_context(|| format!("pass 1 over {}", dump.display()))?;
    let pass1_s = t1.elapsed().as_secs_f64();
    let total_s = scan_s + pass1_s;
    let peak_rss = rss::peak_rss_bytes();
    let walked: u64 = p.units.iter().map(verne_index::Unit::len).sum();

    let size = src.len();
    let value = json!({
        "dump": { "path": dump.display().to_string(), "size_bytes": size, "mapped": src.is_mapped() },
        "header": {
            "version": s.header.version.as_str(),
            "id_size": s.header.id_size.bytes(),
            "timestamp_ms": s.header.timestamp_ms,
            "header_len": s.header_len,
        },
        "scan": scan_json(&s),
        "pass1": pass1_json(&p),
        "cross_check": cross_check_json(&s, &p),
        "timing": {
            "scan_s": scan_s,
            "pass1_s": pass1_s,
            "total_s": total_s,
            "scan_file_mb_per_s": mb_per_s(size, scan_s),
            "pass1_segment_mb_per_s": mb_per_s(walked, pass1_s),
            "total_file_mb_per_s": mb_per_s(size, total_s),
        },
        "load_average": rss::load_average(),
        "peak_rss_bytes": peak_rss,
    });
    output::json(&value)
}

#[allow(clippy::cast_precision_loss)]
pub(crate) fn mb_per_s(bytes: u64, seconds: f64) -> Option<f64> {
    (seconds > 0.0).then(|| bytes as f64 / 1e6 / seconds)
}

fn scan_json(s: &Scan) -> Json {
    let tags: Vec<Json> = s
        .tags
        .iter()
        .map(|(t, count, bytes)| {
            json!({
                "tag": format!("0x{t:02x}"),
                "name": tag::name(t),
                "count": count,
                "body_bytes": bytes,
            })
        })
        .collect();
    let mut lens: Vec<u64> = s.segments.iter().map(|g| g.body_len).collect();
    lens.sort_unstable();
    let total: u64 = lens.iter().sum();
    json!({
        "records": s.records,
        "tags": tags,
        "strings": {
            "count": s.strings.len(),
            "bytes": s.strings.arena_bytes(),
            "duplicate_ids": s.strings.duplicates(),
            "table_heap_bytes": s.strings.heap_bytes(),
        },
        "load_class": s.classes.len(),
        "unload_class": s.unloaded_classes.len(),
        "stack_frames": s.frames.len(),
        "stack_traces": s.traces.len(),
        "stack_trace_frame_refs": s.traces.frame_refs(),
        "start_thread": s.threads.len(),
        "end_thread": s.ended_threads.len(),
        "segments": {
            "count": s.segments.len(),
            "heap_dump_records": s.segments.iter().filter(|g| g.tag == tag::HEAP_DUMP).count(),
            "total_body_bytes": total,
            "min_body_len": lens.first(),
            "median_body_len": lens.get(lens.len() / 2),
            "max_body_len": lens.last(),
        },
        "heap_dump_end_seen": s.heap_dump_end_seen,
        "truncated_at": s.truncated_at,
        "bytes_read": s.bytes_read,
        "read_calls": s.read_calls,
    })
}

fn pass1_json(p: &Pass1) -> Json {
    let c = &p.counts;
    let mut prim = serde_json::Map::new();
    for ty in BasicType::PRIMITIVES {
        prim.insert(ty.name().to_owned(), json!(c.primitive_elements_of(ty)));
    }
    let mut roots = serde_json::Map::new();
    for kind in GcRootKind::ALL {
        let n = c.gc_roots_of(kind);
        if n > 0 {
            roots.insert(kind.name().to_owned(), json!(n));
        }
    }
    let cl = &p.class_dumps;
    let sum = |f: fn(&verne_index::ClassDumpRecord) -> u64| cl.iter().map(f).sum::<u64>();
    let l = &p.layout;
    let hex = |v: Option<u64>| v.map(|x| format!("0x{x:x}"));
    json!({
        "threads": p.threads,
        "units": p.units.len(),
        "bytes_read": p.bytes_read,
        "read_calls": p.read_calls,
        "sub_records": c.sub_records,
        "instances": c.instances,
        "object_arrays": c.object_arrays,
        "primitive_arrays": c.primitive_arrays,
        "class_dumps": c.class_dumps,
        "objects_total": c.objects(),
        "instance_field_bytes": c.instance_field_bytes,
        "object_array_elements": c.object_array_elements,
        "primitive_array_elements_by_type": prim,
        "gc_roots": roots,
        "gc_roots_total": c.gc_roots_total(),
        "classes": {
            "count": cl.len(),
            "instance_fields": sum(|k| k.fields.len() as u64),
            "reference_fields": sum(|k| k.fields.iter().filter(|f| f.ty == BasicType::Object).count() as u64),
            "static_fields": sum(|k| k.statics.len() as u64),
            "max_instance_size": cl.iter().map(|k| k.instance_size).max(),
            "with_class_loader_0": cl.iter().filter(|k| k.class_loader_id == 0).count(),
            "with_super_0": cl.iter().filter(|k| k.super_class_id == 0).count(),
        },
        "layout": {
            "compressed_refs": l.compressed_refs,
            "ref_size": l.ref_size,
            "pointer_size": l.pointer_size,
            "object_alignment": l.object_alignment,
            "address_gcd": l.address_gcd,
            "min_address_hex": hex(l.min_address),
            "max_address_hex": hex(l.max_address),
            "non_class_ascending": l.non_class_ascending,
            "granule": l.granule,
        },
        "address_bitmap": {
            "objects": p.bitmap.len(),
            "chunks_1mib": p.bitmap.chunks(),
            "heap_bytes": p.bitmap.heap_bytes(),
        },
    })
}

/// `LOAD_CLASS` records against class dumps: which loaded classes have no dump.
fn cross_check_json(s: &Scan, p: &Pass1) -> Json {
    let mut dumped: Vec<u64> = p.class_dumps.iter().map(|k| k.class_id).collect();
    dumped.sort_unstable();
    let missing: Vec<_> = s
        .classes
        .iter()
        .filter(|c| dumped.binary_search(&c.class_id).is_err())
        .collect();
    let array_named = missing
        .iter()
        .filter(|c| {
            s.strings
                .get(c.name_id)
                .is_some_and(|n| n.starts_with(b"["))
        })
        .count();
    let unnamed = missing
        .iter()
        .filter(|c| s.strings.get(c.name_id).is_none())
        .count();
    let mut loaded: Vec<u64> = s.classes.iter().map(|c| c.class_id).collect();
    loaded.sort_unstable();
    loaded.dedup();
    let dumped_not_loaded = dumped
        .iter()
        .filter(|id| loaded.binary_search(id).is_err())
        .count();
    json!({
        "load_class_without_class_dump": missing.len(),
        "of_which_array_class_names": array_named,
        "of_which_name_missing": unnamed,
        "distinct_loaded_class_ids": loaded.len(),
        "class_dump_without_load_class": dumped_not_loaded,
    })
}

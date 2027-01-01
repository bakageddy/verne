//! `verne debug objects`: what single-object reads and the pass over all records cost on a
//! dump's stored index, as one JSON object. Prints counts, ids and timings, never values.
//!
//! - `open`: opening the index, decoding its small tables, taking the view.
//! - `locate`: finding a sample of objects through the checkpoints (and through every 4th and
//!   16th of them, the cost of checkpoints that far apart), and through the old walk of the
//!   object's unit.
//! - `records`: the pass over every record, checked against the stored histogram (objects
//!   and shallow bytes per class, computed from the records); with `--class`, the pass over
//!   that class's instances only; with `--field`, decoding that field of each of them.

use std::path::Path;
use std::time::Instant;

use anyhow::Context as _;
use serde_json::json;
use verne_engine::{Body, DumpReader, Objects};
use verne_hprof::{ObjectHeaderKind, parse_object_header};
use verne_index::disk::StoredIndex;
use verne_index::{HeapView, ObjectRecord};
use verne_store::index::Stage;
use verne_store::{AccessPattern, DumpSource};

use crate::cmd::{Context, Dump};
use crate::{output, rss};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threads: usize,
    pub(crate) class: Option<&'a str>,
    pub(crate) field: Option<&'a str>,
    pub(crate) sample: u32,
    pub(crate) repeat: usize,
    pub(crate) advise: Option<AccessPattern>,
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// `n` object ids spread over the non-class objects (a fixed pseudo-random sequence).
fn sample(view: &HeapView<'_>, n: u32) -> Vec<u32> {
    let lo = view.address_index.class_count();
    let span = u64::from(view.address_index.system_loader() - lo).max(1);
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..n)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            lo + u32::try_from((x >> 33) % span).unwrap_or(0)
        })
        .collect()
}

/// Shallow size of an object from its record, by MAT's rules (as pass 2 computes it, written
/// again here so the pass checks the histogram independently).
fn shallow_of(view: &HeapView<'_>, r: &ObjectRecord<'_>) -> Option<u64> {
    let l = view.layout;
    let align = |n: u64, to: u64| n.div_ceil(to.max(1)) * to.max(1);
    let (pointer, refs, alignment) = (
        u64::from(l.pointer_size),
        u64::from(l.ref_size),
        u64::from(l.object_alignment),
    );
    let class = view.classes.get(r.class)?;
    if r.bytes.first() == Some(&verne_hprof::sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP) {
        return None;
    }
    let header = parse_object_header(r.bytes, l.id_size).ok()??;
    Some(match header.kind {
        ObjectHeaderKind::Instance { .. } => u64::from(class.instance_shallow),
        ObjectHeaderKind::ObjectArray { length, .. } => align(
            pointer + refs + 4 + u64::from(length) * u64::from(class.instance_shallow),
            alignment,
        ),
        ObjectHeaderKind::PrimitiveArray {
            element_type,
            length,
        } => align(
            align(pointer + refs + 4, refs)
                + u64::from(length) * u64::from(element_type.size(l.id_size)),
            alignment,
        ),
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let load_before = rss::load_average();
    let dump = Dump::open(ctx, a.dump, ctx.no_mmap)?;
    let report = dump.ensure(
        Stage::Graph,
        false,
        ctx.threads(Some(a.threads)),
        verne_index::disk::PlacementPolicy::Auto,
    )?;
    let advised = a.advise.map(|p| dump.src.advise(p));

    let t = Instant::now();
    let index = StoredIndex::open(&report.dir)?;
    let open_ms = ms(t);
    let t = Instant::now();
    let tables = index.tables()?;
    let tables_ms = ms(t);
    let t = Instant::now();
    let view = index.view()?;
    let view_ms = ms(t);
    let t = Instant::now();
    let _again = index.view()?;
    let view_again_ms = ms(t);

    // Locating objects.
    let ids = sample(&view, a.sample);
    let mut locate = serde_json::Map::new();
    // Each spacing twice: the first round touches the sample's pages (faults, and reads when
    // the dump is not in the page cache), the second finds them mapped.
    for stride in [1u64, 4, 16] {
        let mut rounds = Vec::new();
        let mut found = 0u64;
        for _ in 0..2 {
            let t = Instant::now();
            found = 0;
            for &id in &ids {
                found += u64::from(view.locate_object_sparse(&dump.src, id, stride)?.is_some());
            }
            rounds.push(t.elapsed().as_secs_f64() * 1e9 / f64::from(a.sample.max(1)));
        }
        let every = stride * verne_index::CHECKPOINT;
        locate.insert(
            format!("every_{every}"),
            json!({ "ns_per_object": rounds, "found": found }),
        );
    }
    let few = &ids[..ids.len().min(300)];
    let t = Instant::now();
    for &id in few {
        view.locate_object_by_unit(&dump.src, id)?;
    }
    let unit_walk_us =
        t.elapsed().as_secs_f64() * 1e6 / f64::from(u32::try_from(few.len().max(1)).unwrap_or(1));

    // The pass over every record, checked against the histogram.
    let reader = DumpReader::new(&view, &dump.src);
    let objects = Objects::new(&view, &reader);
    let classes = view.classes.len();
    let mut all_s = Vec::new();
    let mut mismatches = None;
    let mut visited = 0u64;
    for _ in 0..a.repeat.max(1) {
        let t = Instant::now();
        let parts = objects.for_each_record(
            None,
            a.threads,
            || vec![[0u64; 2]; classes],
            |h, r| {
                if let Some(slot) = h.get_mut(r.class as usize) {
                    slot[0] += 1;
                    slot[1] += shallow_of(&view, &r).unwrap_or(0);
                }
                Ok(())
            },
        )?;
        let mut hist = vec![[0u64; 2]; classes];
        for p in &parts {
            for (a, b) in hist.iter_mut().zip(p) {
                a[0] += b[0];
                a[1] += b[1];
            }
        }
        all_s.push(t.elapsed().as_secs_f64());
        visited = hist.iter().map(|h| h[0]).sum();
        // Class objects and the synthetic loader have no record: add them as pass 2 does.
        let c = &view.classes;
        if let Some(h) = hist.get_mut(c.java_lang_class as usize) {
            h[0] += classes as u64;
            h[1] += c
                .classes
                .iter()
                .map(|x| u64::from(x.class_shallow))
                .sum::<u64>();
        }
        if let Some(h) = hist.get_mut(c.java_lang_class_loader as usize) {
            h[0] += 1;
            h[1] += c
                .get(c.java_lang_class_loader)
                .map_or(0, |x| u64::from(x.instance_shallow));
        }
        let wrong = (0..u32::try_from(classes).unwrap_or(u32::MAX))
            .filter(|&k| {
                let h = hist.get(k as usize).copied().unwrap_or_default();
                h != [view.histogram.instances(k), view.histogram.shallow_bytes(k)]
            })
            .count();
        mismatches = Some(wrong);
    }

    // One class: its instances only, and optionally one field of each, decoded.
    let class = match a.class {
        None => None,
        Some(name) => {
            let found: Vec<u32> = view.classes.by_name(name).collect();
            let &[c] = found.as_slice() else {
                anyhow::bail!("{} classes have that name; give one", found.len());
            };
            let mut flags = vec![false; classes];
            if let Some(f) = flags.get_mut(c as usize) {
                *f = true;
            }
            let mut runs = Vec::new();
            let mut counted = 0u64;
            let mut decoded = 0u64;
            let dec = objects.decoder();
            let mut field_runs = Vec::new();
            let rounds = if a.field.is_some() { 2 } else { 1 };
            for with_field in (0..rounds * a.repeat.max(1)).map(|k| k >= a.repeat.max(1)) {
                let t = Instant::now();
                let parts = objects.for_each_record(
                    Some(&flags),
                    a.threads,
                    || (0u64, 0u64),
                    |(n, d), r| {
                        *n += 1;
                        if let Some(field) = a.field.filter(|_| with_field)
                            && let Ok(o) = dec.decode(r.id, r.bytes, 0)
                            && let Body::Instance(fields) = o.body
                            && fields.into_iter().any(|f| f.name == field.as_bytes())
                        {
                            *d += 1;
                        }
                        Ok(())
                    },
                )?;
                if with_field {
                    field_runs.push(t.elapsed().as_secs_f64());
                    decoded = parts.iter().map(|p| p.1).sum();
                } else {
                    runs.push(t.elapsed().as_secs_f64());
                }
                counted = parts.iter().map(|p| p.0).sum();
            }
            Some(json!({
                "class_id": c,
                "instances": counted,
                "histogram_instances": view.histogram.instances(c),
                "field_decoded": a.field.map(|_| decoded),
                "seconds": runs,
                "seconds_with_field": field_runs,
            }))
        }
    };

    output::serialize(&json!({
        "dump": { "size_bytes": dump.src.len(), "mapped": dump.src.is_mapped(), "advised": advised },
        "index": report.dir.display().to_string(),
        "load_average_before": load_before,
        "load_average_after": rss::load_average(),
        "objects": view.objects,
        "classes": classes,
        "units": view.units.len(),
        "checkpoints": view.checkpoints.len(),
        "open": {
            "index_open_ms": open_ms,
            "tables_decode_ms": tables_ms,
            "tables_bytes": index.files().meta().array("tables").map(|e| e.len),
            "view_ms": view_ms,
            "view_again_ms": view_again_ms,
            "class_table_classes": tables.classes.len(),
        },
        "locate": {
            "sample": a.sample,
            "checkpoints": locate,
            "unit_walk_us_per_object": unit_walk_us,
            "unit_walk_sample": few.len(),
        },
        "records": {
            "threads": a.threads,
            "visited": visited,
            "histogram_mismatches": mismatches,
            "seconds": all_s,
            "class": class,
        },
    }))
    .with_context(|| "printing the result")
}

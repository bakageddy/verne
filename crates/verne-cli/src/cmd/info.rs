//! `verne info`: a dump's header and counts, and the state of its index. Builds nothing.

use std::path::Path;

use serde_json::json;
use verne_engine::{DumpReader, JvmInfo, Objects, jvm_info};
use verne_index::IndexError;
use verne_index::disk::StoredIndex;
use verne_store::DumpSource;
use verne_store::index::IndexError as StoreIndexError;

use super::{Context, Dump};
use crate::output::{self, Format};

/// Bytes read to find the header (format string of at most 32 bytes, then 12 more).
const HEADER_READ: u64 = 64;

pub(crate) fn run(ctx: &Context, path: &Path, no_mmap: bool) -> anyhow::Result<()> {
    let dump = Dump::open(ctx, path, no_mmap)?;
    let mut head = vec![0u8; usize::try_from(HEADER_READ.min(dump.src.len())).unwrap_or(0)];
    dump.src.read_exact_at(0, &mut head)?;
    let (header, _) = verne_hprof::parse_header(&head)?;
    let (state, reason, idx) = match StoredIndex::open(&dump.dir) {
        Ok(idx) => (idx.stage().name(), None, Some(idx)),
        Err(IndexError::Stored(StoreIndexError::Missing { .. })) => ("none", None, None),
        Err(e) => ("unusable", Some(format!("{e:#}")), None),
    };
    let meta = idx.as_ref().map(StoredIndex::meta);
    // What the heap says of the JVM, when the index can be read: a few dozen objects. Left
    // out (null) rather than failing `info`, which reports on a dump whatever its state.
    let jvm = idx.as_ref().and_then(|i| {
        let view = i.view().ok()?;
        let reader = DumpReader::new(&view, &dump.src);
        jvm_info(&Objects::new(&view, &reader)).ok()
    });
    let index_bytes = idx.as_ref().map(|i| i.files().meta().array_bytes());
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-info/1",
            "dump": dump.path.display().to_string(),
            "size_bytes": dump.src.len(),
            "header": {
                "format": header.version.as_str(),
                "id_size": header.id_size.bytes(),
                "timestamp_ms": header.timestamp_ms,
                "written": super::utc_date(header.timestamp_ms),
            },
            "index": {
                "state": state,
                "unusable_because": reason,
                "dir": dump.dir.display().to_string(),
                "bytes": index_bytes,
            },
            "jvm": jvm,
            "counts": meta.map(|m| json!({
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
            })),
        })),
        Format::Table => {
            let mut rows = vec![
                ("dump", dump.path.display().to_string()),
                ("size", output::bytes(dump.src.len())),
                ("format", header.version.as_str().to_owned()),
                ("id size", header.id_size.bytes().to_string()),
                (
                    "written",
                    super::utc_date(header.timestamp_ms)
                        .replace('T', " ")
                        .replace('Z', " UTC"),
                ),
                ("index", format!("{state} ({})", dump.dir.display())),
            ];
            if let Some(r) = reason {
                rows.push(("unusable", r));
            }
            if let Some(b) = index_bytes {
                rows.push(("index size", output::bytes(b)));
            }
            if let Some(m) = meta {
                rows.push(("objects", output::count(m.graph.objects)));
                rows.push(("classes", output::count(m.graph.classes)));
                rows.push(("references", output::count(m.graph.outbound_edges)));
                rows.push(("gc roots", output::count(m.graph.gc_roots)));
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
            } else {
                rows.push(("", "run `verne index` to build the index".to_owned()));
            }
            if let Some(j) = &jvm {
                jvm_rows(j, &mut rows);
            }
            output::text(&output::fields(&rows))
        }
    }
}

fn jvm_rows(j: &JvmInfo, rows: &mut Vec<(&'static str, String)>) {
    let version = [j.java_version.as_deref(), j.vm_name.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
    if !version.is_empty() {
        rows.push(("java", version));
    }
    if let Some(v) = &j.vm_version {
        rows.push(("vm version", v.clone()));
    }
    if let Some(c) = &j.command {
        rows.push(("command", c.clone()));
    }
    rows.push((
        "jvm arguments",
        j.arguments
            .as_ref()
            .map_or_else(|| "not in the heap".to_owned(), |a| a.join(" ")),
    ));
}

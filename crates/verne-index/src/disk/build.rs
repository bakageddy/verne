//! Building what is missing of an index folder: nothing, the full stage on top of a graph
//! stage (from the mapped arrays, without reading the dump), or the stages from the dump.

use std::path::{Path, PathBuf};
use std::time::Instant;

use verne_store::index::{
    DumpInfo, IndexError as StoreIndexError, IndexWriter, Stage, WriterOptions,
};
use verne_store::{DumpSource, Fingerprint, Outputs, Placement, SourceStat};

use super::open::StoredIndex;
use super::write::{save_full, save_graph};
use super::{DumpHeader, FullSummary, GraphSummary, IndexerMeta, stage_seconds};
use crate::error::IndexError;
use crate::index::{
    FullStage, GraphStage, IndexOptions, StageTime, build_full_stage, build_graph_stage, names,
};
use crate::scan::{Scan, scan};

/// Where the stages' large arrays are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlacementPolicy {
    /// The measured best per array (see `docs/index-format.md`).
    #[default]
    Auto,
    /// Every array in RAM, written when its stage is done.
    Ram,
    /// Every output array mapped from its file and written in place.
    File,
}

impl PlacementPolicy {
    /// Placement of the array `name` when the stage `building` is the last one of this run.
    fn place(self, name: &str, last: Stage) -> Placement {
        match self {
            Self::Ram => Placement::Ram,
            Self::File => Placement::File,
            Self::Auto => auto_placement(name, last),
        }
    }
}

/// The measured choice (see `docs/index-format.md`, "Writing").
fn auto_placement(name: &str, last: Stage) -> Placement {
    let graph_array = matches!(name, names::OUT_LOW | names::OUT_TARGETS | names::SHALLOW);
    if graph_array && last == Stage::Graph {
        Placement::File
    } else {
        Placement::Ram
    }
}

/// Options for [`ensure_index`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOptions {
    pub index: IndexOptions,
    pub placement: PlacementPolicy,
    pub writer: WriterOptions,
}

/// What [`ensure_index`] did.
#[derive(Debug, Clone)]
pub struct BuildReport {
    pub dir: PathBuf,
    /// The stages the index has now.
    pub stage: Stage,
    /// The stages built by this call (empty when everything was there).
    pub built: Vec<Stage>,
    /// Why an existing index was thrown away and rebuilt, if it was.
    pub rebuilt: Option<String>,
    /// Wall time per step of this call (`scan`, the pipeline stages, `write`).
    pub times: Vec<StageTime>,
    pub seconds: f64,
    pub meta: IndexerMeta,
}

/// Makes sure the index of the dump `src` in `dir` has at least the stage `want`, building
/// what is missing; with `force`, rebuilds it from the dump. `path` is the dump's path as
/// given (recorded in the metadata) and `fingerprint` the one `dir` is named after.
///
/// If the dump's length or modification time at the end differ from those when it was opened
/// ([`DumpSource::stat_at_open`]), the index folder is deleted and
/// [`IndexError::DumpModified`] returned. `observe` gets each stage's name as it starts.
#[allow(clippy::too_many_arguments)]
pub fn ensure_index<S: DumpSource + ?Sized>(
    src: &S,
    path: &Path,
    fingerprint: &Fingerprint,
    dir: &Path,
    want: Stage,
    force: bool,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
) -> Result<BuildReport, IndexError> {
    let t0 = Instant::now();
    let mut rebuilt = None;
    if force {
        remove_folder(dir)?;
    } else {
        match StoredIndex::open(dir) {
            Ok(idx) if idx.stage() >= want => {
                return Ok(BuildReport {
                    dir: dir.to_path_buf(),
                    stage: idx.stage(),
                    built: Vec::new(),
                    rebuilt: None,
                    times: Vec::new(),
                    seconds: t0.elapsed().as_secs_f64(),
                    meta: idx.meta().clone(),
                });
            }
            Ok(idx) => return upgrade(src, idx, opts, observe, t0),
            Err(IndexError::Stored(StoreIndexError::Missing { .. })) => {}
            Err(e @ IndexError::Stored(StoreIndexError::Locked { .. })) => return Err(e),
            Err(e) => {
                // Another format version, damaged metadata or arrays: rebuild.
                rebuilt = Some(error_chain(&e));
                remove_folder(dir)?;
            }
        }
    }
    let mut report = build_new(src, path, fingerprint, dir, want, opts, observe, t0)?;
    report.rebuilt = rebuilt;
    Ok(report)
}

/// Deletes the index folder `dir`, if there is one.
fn remove_folder(dir: &Path) -> Result<(), IndexError> {
    let (Some(root), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str())) else {
        return Ok(());
    };
    verne_store::index::IndexRoot::new(root).remove(name)?;
    Ok(())
}

fn stat_text(s: Option<SourceStat>) -> String {
    match s {
        None => "unknown".to_owned(),
        Some(s) => {
            let t = s.modified.map_or_else(
                || "unknown".to_owned(),
                |m| format!("{}", verne_store::unix_nanos(m)),
            );
            format!("{} bytes, modified {t} ns after the epoch", s.len)
        }
    }
}

/// `Err(DumpModified)` if the dump's length or modification time changed since it was opened.
fn check_unchanged<S: DumpSource + ?Sized>(src: &S) -> Result<(), IndexError> {
    let before = src.stat_at_open();
    // A dump that is gone or unreadable now has changed too.
    let after = src.stat_now();
    match (before, after) {
        (Some(b), Ok(Some(a))) if a == b => Ok(()),
        (None, Ok(None)) => Ok(()),
        (b, Ok(a)) => Err(IndexError::DumpModified {
            before: stat_text(b),
            after: stat_text(a),
        }),
        (b, Err(e)) => Err(IndexError::DumpModified {
            before: stat_text(b),
            after: format!("unreadable: {e}"),
        }),
    }
}

/// Finishes `writer` unless the dump changed, in which case the folder is deleted.
fn finish<S: DumpSource + ?Sized>(
    src: &S,
    writer: IndexWriter,
    stage: Stage,
    meta: &IndexerMeta,
) -> Result<(), IndexError> {
    if let Err(e) = check_unchanged(src) {
        writer.discard()?;
        return Err(e);
    }
    writer.finish(stage, meta)?;
    Ok(())
}

fn graph_summary(g: &GraphStage<'_>, scan: &Scan, seconds: f64) -> GraphSummary {
    GraphSummary {
        objects: u64::from(g.objects),
        classes: g.classes.len() as u64,
        outbound_edges: g.outbound.edge_count(),
        gc_roots: g.roots.entries.len() as u64,
        thread_local_roots: g.roots.thread_locals.len() as u64,
        strings: scan.strings.len() as u64,
        unresolved_refs: g.pass2.unresolved_refs,
        workers: g.threads as u64,
        max_pending_bytes: g.pass2.max_pending_bytes,
        seconds,
        stages: stage_seconds(&g.times),
    }
}

fn full_summary(f: &FullStage<'_>, seconds: f64) -> FullSummary {
    FullSummary {
        reachable_objects: u64::from(f.reachable),
        reachable_bytes: f.reachable_bytes,
        unreachable_objects: f.unreachable_objects,
        unreachable_bytes: f.unreachable_bytes,
        inbound_edges: f.inbound.edge_count(),
        seconds,
        stages: stage_seconds(&f.times),
    }
}

fn step(times: &mut Vec<StageTime>, stage: &'static str, t: Instant) {
    times.push(StageTime {
        stage,
        seconds: t.elapsed().as_secs_f64(),
    });
}

/// Builds the stages up to `want` from the dump into a new folder.
#[allow(clippy::too_many_arguments)]
fn build_new<S: DumpSource + ?Sized>(
    src: &S,
    path: &Path,
    fingerprint: &Fingerprint,
    dir: &Path,
    want: Stage,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    t0: Instant,
) -> Result<BuildReport, IndexError> {
    let mut times = Vec::new();
    let writer = IndexWriter::create(dir, DumpInfo::new(path, fingerprint), opts.writer)?;
    let result = build_into(src, &writer, want, opts, observe, &mut times);
    let meta = match result {
        Ok(m) => m,
        Err(e) => {
            // Nothing of a failed build is worth keeping.
            let _ = writer.discard();
            return Err(e);
        }
    };
    let t = Instant::now();
    finish(src, writer, want, &meta)?;
    step(&mut times, "finish", t);
    let mut built = vec![Stage::Graph];
    if want == Stage::Full {
        built.push(Stage::Full);
    }
    Ok(BuildReport {
        dir: dir.to_path_buf(),
        stage: want,
        built,
        rebuilt: None,
        times,
        seconds: t0.elapsed().as_secs_f64(),
        meta,
    })
}

/// Scans the dump and builds and saves the stages into `writer`; returns the metadata.
fn build_into<S: DumpSource + ?Sized>(
    src: &S,
    writer: &IndexWriter,
    want: Stage,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    times: &mut Vec<StageTime>,
) -> Result<IndexerMeta, IndexError> {
    let policy = move |name: &str| opts.placement.place(name, want);
    let out = Outputs::to_index(writer, &policy);
    let t = Instant::now();
    observe("scan");
    let s = scan(src)?;
    step(times, "scan", t);
    let t = Instant::now();
    let g = build_graph_stage(src, &s, &opts.index, &out, observe)?;
    let graph_seconds = t.elapsed().as_secs_f64();
    times.extend(g.times.iter().copied());
    let mut meta = IndexerMeta {
        tables_version: super::tables::TABLES_VERSION,
        built_by: env!("CARGO_PKG_VERSION").to_owned(),
        dump: DumpHeader {
            format: s.header.version.as_str().to_owned(),
            id_size: u32::try_from(s.header.id_size.bytes()).unwrap_or(8),
            timestamp_ms: s.header.timestamp_ms,
        },
        graph: graph_summary(&g, &s, graph_seconds),
        full: None,
    };
    if want == Stage::Full {
        let t = Instant::now();
        let root_ids = g.roots.object_ids();
        let f = build_full_stage(&g.input(&root_ids)?, &opts.index, &out, observe)?;
        drop(root_ids);
        times.extend(f.times.iter().copied());
        meta.full = Some(full_summary(&f, t.elapsed().as_secs_f64()));
        // Written after the kernels, so that no array is in RAM and in the page cache at once
        // for longer than its write; each stage's RAM is freed as soon as it is written.
        let t = Instant::now();
        observe("write");
        save_graph(&out, &g, &s)?;
        drop(g);
        save_full(&out, &f)?;
        drop(f);
        step(times, "write", t);
    } else {
        let t = Instant::now();
        observe("write");
        save_graph(&out, &g, &s)?;
        drop(g);
        step(times, "write", t);
    }
    Ok(meta)
}

/// Adds the full stage to the graph-stage index `idx`, from its mapped arrays.
fn upgrade<S: DumpSource + ?Sized>(
    src: &S,
    idx: StoredIndex,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    t0: Instant,
) -> Result<BuildReport, IndexError> {
    let dir = idx.dir().to_path_buf();
    let writer = IndexWriter::extend(&dir, opts.writer)?;
    let mut times = Vec::new();
    let result = (|| -> Result<IndexerMeta, IndexError> {
        let policy = move |name: &str| opts.placement.place(name, Stage::Full);
        let out = Outputs::to_index(&writer, &policy);
        let t = Instant::now();
        let root_ids = idx.tables()?.roots.object_ids();
        let input = idx.graph_input(&root_ids)?;
        step(&mut times, "open", t);
        let t = Instant::now();
        let f = build_full_stage(&input, &opts.index, &out, observe)?;
        times.extend(f.times.iter().copied());
        let mut meta = idx.meta().clone();
        meta.full = Some(full_summary(&f, t.elapsed().as_secs_f64()));
        let t = Instant::now();
        observe("write");
        save_full(&out, &f)?;
        drop(f);
        step(&mut times, "write", t);
        Ok(meta)
    })();
    let meta = match result {
        Ok(m) => m,
        Err(e) => {
            // Unlisted files are removed by the next writer; the graph stage stays usable.
            drop(writer);
            return Err(e);
        }
    };
    // The graph stage's mappings must be gone before the folder may be deleted on Windows.
    drop(idx);
    let t = Instant::now();
    finish(src, writer, Stage::Full, &meta)?;
    step(&mut times, "finish", t);
    Ok(BuildReport {
        dir,
        stage: Stage::Full,
        built: vec![Stage::Full],
        rebuilt: None,
        times,
        seconds: t0.elapsed().as_secs_f64(),
        meta,
    })
}

/// An error and its sources, `: `-separated.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

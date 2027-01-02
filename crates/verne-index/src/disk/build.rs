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
use super::{DumpHeader, FullSummary, GraphSummary, IndexerMeta, stage_seconds, storage_name};
use crate::cancel::Cancel;
use crate::error::IndexError;
use crate::index::{
    FullStage, GraphStage, IndexOptions, StageTime, build_full_stage_in, build_graph_stage_in,
};
use crate::scan::{Scan, scan_cancellable};

/// Where the stages' large arrays are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlacementPolicy {
    /// The measured best: file-backed (see `docs/index-format.md`, "Writing").
    #[default]
    Auto,
    /// Every array in RAM, written when its stage is done.
    Ram,
    /// Every output array mapped from its file and written in place.
    File,
}

impl PlacementPolicy {
    /// Placement of every output array.
    ///
    /// `Auto` is the measured choice (see `docs/index-format.md`, "Writing"): every output
    /// column is mapped from its file, in both stages. On the 2.7 GB dump this took the write
    /// step from 0.6 to 1.2 s (built in RAM, then written) to 0.1 to 0.3 s, with the kernels
    /// that write into the mappings no slower, and no array is ever held twice.
    fn place(self) -> Placement {
        match self {
            Self::Ram => Placement::Ram,
            Self::Auto | Self::File => Placement::File,
        }
    }
}

/// Options for [`ensure_index`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOptions {
    pub index: IndexOptions,
    /// Where the output arrays, those that become the index, are built.
    pub placement: PlacementPolicy,
    /// Where the stages' scratch arrays live, those freed before the stage ends. `File` puts
    /// them in scratch files of the index folder, so that the system can write their pages
    /// back and drop them when RAM runs short; the files are removed as the arrays are freed.
    pub scratch: Placement,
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
    let cancel = Cancel::new();
    ensure_index_cancellable(
        src,
        path,
        fingerprint,
        dir,
        want,
        force,
        opts,
        observe,
        &cancel,
    )
}

/// [`ensure_index`], returning [`IndexError::Cancelled`] soon after `cancel` is set (from any
/// thread; see [`Cancel`] for where it is checked).
///
/// After a cancel nothing partial is left: a new index folder is deleted; when the full stage
/// was being added to an existing graph-stage index, the files written for it are removed and
/// the graph stage stays as it was. Either way the folder lock is released before this
/// returns, so the same dump can be opened again at once. A cancel that comes after the last
/// check (just before the metadata is written) is ignored and the build completes.
#[allow(clippy::too_many_arguments)]
pub fn ensure_index_cancellable<S: DumpSource + ?Sized>(
    src: &S,
    path: &Path,
    fingerprint: &Fingerprint,
    dir: &Path,
    want: Stage,
    force: bool,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
) -> Result<BuildReport, IndexError> {
    let t0 = Instant::now();
    cancel.check()?;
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
            Ok(idx) => return upgrade(src, idx, opts, observe, cancel, t0),
            Err(IndexError::Stored(StoreIndexError::Missing { .. })) => {}
            Err(e @ IndexError::Stored(StoreIndexError::Locked { .. })) => return Err(e),
            Err(e) => {
                // Another format version, damaged metadata or arrays: rebuild.
                rebuilt = Some(error_chain(&e));
                remove_folder(dir)?;
            }
        }
    }
    let mut report = build_new(
        src,
        &NewIndex {
            path,
            fingerprint,
            dir,
            want,
        },
        opts,
        observe,
        cancel,
        t0,
    )?;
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

fn graph_summary(
    g: &GraphStage<'_>,
    scan: &Scan,
    scratch: Placement,
    seconds: f64,
) -> GraphSummary {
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
        storage: storage_name(scratch).to_owned(),
        seconds,
        stages: stage_seconds(&g.times),
    }
}

fn full_summary(f: &FullStage<'_>, scratch: Placement, seconds: f64) -> FullSummary {
    FullSummary {
        reachable_objects: u64::from(f.reachable),
        reachable_bytes: f.reachable_bytes,
        unreachable_objects: f.unreachable_objects,
        unreachable_bytes: f.unreachable_bytes,
        inbound_edges: f.inbound.edge_count(),
        storage: storage_name(scratch).to_owned(),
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

/// What [`build_new`] builds: the dump's path and fingerprint, the folder and the stages.
struct NewIndex<'a> {
    path: &'a Path,
    fingerprint: &'a Fingerprint,
    dir: &'a Path,
    want: Stage,
}

/// Builds the stages up to `want` from the dump into a new folder.
fn build_new<S: DumpSource + ?Sized>(
    src: &S,
    new: &NewIndex<'_>,
    opts: &BuildOptions,
    observe: &mut (dyn FnMut(&'static str) + Send),
    cancel: &Cancel,
    t0: Instant,
) -> Result<BuildReport, IndexError> {
    let NewIndex {
        path,
        fingerprint,
        dir,
        want,
    } = *new;
    let mut times = Vec::new();
    let writer = IndexWriter::create(dir, DumpInfo::new(path, fingerprint), opts.writer)?;
    // The last check: past it the build completes.
    let result = build_into(src, &writer, want, opts, observe, cancel, &mut times)
        .and_then(|m| cancel.check().map(|()| m));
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
    cancel: &Cancel,
    times: &mut Vec<StageTime>,
) -> Result<IndexerMeta, IndexError> {
    let placement = opts.placement.place();
    let policy = move |_: &str| placement;
    let out = Outputs::to_index(writer, &policy).with_scratch(opts.scratch);
    let t = Instant::now();
    observe("scan");
    let s = scan_cancellable(src, cancel)?;
    step(times, "scan", t);
    let t = Instant::now();
    let g = build_graph_stage_in(src, &s, &opts.index, &out, observe, cancel)?;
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
        graph: graph_summary(&g, &s, opts.scratch, graph_seconds),
        full: None,
    };
    if want == Stage::Full {
        let t = Instant::now();
        let root_ids = g.roots.object_ids();
        let f = build_full_stage_in(&g.input(&root_ids)?, &opts.index, &out, observe, cancel)?;
        drop(root_ids);
        times.extend(f.times.iter().copied());
        meta.full = Some(full_summary(&f, opts.scratch, t.elapsed().as_secs_f64()));
        // Written after the kernels, so that no array is in RAM and in the page cache at once
        // for longer than its write; each stage's RAM is freed as soon as it is written.
        let t = Instant::now();
        cancel.check()?;
        observe("write");
        save_graph(&out, &g, &s, cancel)?;
        drop(g);
        save_full(&out, &f, cancel)?;
        drop(f);
        step(times, "write", t);
    } else {
        let t = Instant::now();
        cancel.check()?;
        observe("write");
        save_graph(&out, &g, &s, cancel)?;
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
    cancel: &Cancel,
    t0: Instant,
) -> Result<BuildReport, IndexError> {
    let dir = idx.dir().to_path_buf();
    let writer = IndexWriter::extend(&dir, opts.writer)?;
    let mut times = Vec::new();
    let result = (|| -> Result<IndexerMeta, IndexError> {
        let placement = opts.placement.place();
        let policy = move |_: &str| placement;
        let out = Outputs::to_index(&writer, &policy).with_scratch(opts.scratch);
        let t = Instant::now();
        let root_ids = idx.tables()?.roots.object_ids();
        let input = idx.graph_input(&root_ids)?;
        step(&mut times, "open", t);
        let t = Instant::now();
        let f = build_full_stage_in(&input, &opts.index, &out, observe, cancel)?;
        times.extend(f.times.iter().copied());
        let mut meta = idx.meta().clone();
        meta.full = Some(full_summary(&f, opts.scratch, t.elapsed().as_secs_f64()));
        let t = Instant::now();
        cancel.check()?;
        observe("write");
        save_full(&out, &f, cancel)?;
        drop(f);
        step(&mut times, "write", t);
        // The last check: past it the build completes.
        cancel.check()?;
        Ok(meta)
    })();
    let meta = match result {
        Ok(m) => m,
        Err(e) => {
            // The graph stage stays usable. The files written for the full stage (1.8 GB on a
            // 2.7 GB dump) are not listed in the metadata; reopening the folder for writing
            // removes them now rather than at the next build.
            drop(writer);
            drop(idx);
            if let Ok(w) = IndexWriter::extend(&dir, opts.writer) {
                drop(w);
            }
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

//! Opening a dump in stages, off the UI thread: the graph stage first (built if missing, as
//! `verne index` does), then the full stage in the background. What the window shows while
//! it happens, and for each way it can fail, is [`crate::ui::shell`]'s.
//!
//! The index root is resolved exactly as the CLI resolves it ([`IndexRoot::resolve`] with no
//! flag: `VERNE_INDEX_DIR`, then the config file, then the OS cache folder); new folders are
//! created with mode 0700 by the index writer.

use std::borrow::Cow;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(not(target_family = "wasm"))]
use std::time::{SystemTime, UNIX_EPOCH};
use web_time::Instant;

use verne_engine::Session;
#[cfg(not(target_family = "wasm"))]
use verne_index::disk::{BuildOptions, BuildReport, StoredIndex, ensure_index_cancellable};
use verne_index::{Cancel, FrontOptions, IndexError, IndexOptions};
use verne_store::DumpSource;
#[cfg(not(target_family = "wasm"))]
use verne_store::config::FILE_BACKED_ABOVE;
use verne_store::config::{Config, StorageMode};
#[cfg(not(target_family = "wasm"))]
use verne_store::index::{IndexError as StoreIndexError, IndexRoot, Stage};
#[cfg(not(target_family = "wasm"))]
use verne_store::{Fingerprint, Placement, SourceStat, StoreError};

#[cfg(not(target_family = "wasm"))]
use crate::adapter::StageTimes;
use crate::adapter::{Heap, RunInfo};
use crate::platform;
#[cfg(not(target_family = "wasm"))]
use crate::{format, out};

/// Set by the hidden `--in-memory` flag: dumps are indexed in memory.
pub(crate) static IN_MEMORY: AtomicBool = AtomicBool::new(false);

/// Stage starts reported by the indexing thread (or a server's), with when each started.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub stages: Vec<(Cow<'static, str>, Instant)>,
}

pub(crate) type SharedProgress = Arc<Mutex<Progress>>;

impl Progress {
    pub(crate) fn push(p: &SharedProgress, stage: impl Into<Cow<'static, str>>) {
        if let Ok(mut g) = p.lock() {
            g.stages.push((stage.into(), Instant::now()));
        }
    }

    /// The stage running now and since when.
    pub(crate) fn current(p: &SharedProgress) -> Option<(Cow<'static, str>, Instant)> {
        p.lock().ok().and_then(|g| g.stages.last().cloned())
    }
}

/// Why a dump could not be opened, as the window tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// Another process is writing the index (it may be `verne index`, or another window).
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    Locked {
        dir: PathBuf,
        holder: Option<String>,
    },
    /// The dump changed or was truncated while it was being indexed; the index was thrown away.
    Changed(String),
    /// The file cannot be read or is not a heap dump this build reads.
    Unreadable(String),
}

impl Failure {
    /// Sorts an error into the kinds the window shows (the first known kind in its chain, as
    /// the CLI picks its exit code).
    pub(crate) fn of(e: &anyhow::Error) -> Self {
        for cause in e.chain() {
            match cause.downcast_ref::<IndexError>() {
                Some(IndexError::DumpModified { before, after }) => {
                    return Self::Changed(format!("before: {before}; after: {after}"));
                }
                Some(IndexError::DumpChanged) => {
                    return Self::Changed("its records no longer match the index".into());
                }
                #[cfg(not(target_family = "wasm"))]
                Some(IndexError::Stored(StoreIndexError::Locked { dir, holder })) => {
                    return Self::Locked {
                        dir: dir.clone(),
                        holder: holder.clone(),
                    };
                }
                _ => {}
            }
            #[cfg(not(target_family = "wasm"))]
            if let Some(StoreIndexError::Locked { dir, holder }) =
                cause.downcast_ref::<StoreIndexError>()
            {
                return Self::Locked {
                    dir: dir.clone(),
                    holder: holder.clone(),
                };
            }
        }
        Self::Unreadable(format!("{e:#}"))
    }
}

/// Holds the full stage back until released (the self-check and the screenshot tour use it to
/// look at the app between the stages).
#[derive(Debug, Default)]
pub(crate) struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    pub(crate) fn release(&self) {
        if let Ok(mut g) = self.open.lock() {
            *g = true;
            self.cv.notify_all();
        }
    }

    // The gates hold back index folder builds only.
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    fn wait(&self) {
        let Ok(mut g) = self.open.lock() else { return };
        while !*g {
            match self.cv.wait(g) {
                Ok(next) => g = next,
                Err(_) => return,
            }
        }
    }
}

/// What to open and how.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub path: PathBuf,
    /// Build the whole index in memory instead of using an index folder (the browser build's
    /// way; hidden `--in-memory` flag).
    // Every index is in memory in the browser.
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    pub in_memory: bool,
    /// The index root; `None` resolves it as the CLI does.
    pub root: Option<PathBuf>,
    /// Held until released before the full stage is built.
    pub gate: Option<Arc<Gate>>,
    /// Held until released once the graph stage's first step started (the indexing screen
    /// stays up for the screenshot tour).
    pub hold_graph: Option<Arc<Gate>>,
    /// Pretend the dump changed while it was indexed (self-check of that error).
    pub fake_change: bool,
    pub asked: Instant,
    /// Set to stop the build (both stages share it): it returns `IndexError::Cancelled` and
    /// leaves no partial index.
    pub cancel: Cancel,
}

impl Request {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            in_memory: IN_MEMORY.load(Ordering::Relaxed),
            root: None,
            gate: None,
            hold_graph: None,
            fake_change: false,
            asked: Instant::now(),
            cancel: Cancel::new(),
        }
    }
}

/// The dump opened for reading: the source shared by every stage's session.
#[cfg(not(target_family = "wasm"))]
struct Opened {
    src: Arc<dyn DumpSource>,
    fingerprint: Fingerprint,
    dir: PathBuf,
}

#[cfg(not(target_family = "wasm"))]
fn open_source(req: &Request) -> anyhow::Result<Opened> {
    let config = Config::load()?;
    let src: Arc<dyn DumpSource> = Arc::from(platform::open_dump(&req.path, &config)?);
    let src: Arc<dyn DumpSource> = if req.fake_change {
        Arc::new(Changing(src))
    } else {
        src
    };
    let modified = src
        .stat_at_open()
        .and_then(|s| s.modified)
        .unwrap_or(UNIX_EPOCH);
    let fingerprint = Fingerprint::compute(&*src, modified)?;
    let root = match &req.root {
        Some(r) => IndexRoot::new(r),
        None => IndexRoot::resolve(None, &config)?,
    };
    let dir = root.folder(&fingerprint);
    Ok(Opened {
        src,
        fingerprint,
        dir,
    })
}

/// Worker threads for the engine's queries over the whole heap (collections, strings): the
/// config file's `threads`, else one per physical core. Read once.
pub(crate) fn query_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| Config::load().unwrap_or_default().threads().max(1))
}

/// Worker threads for indexing: `config`'s `threads`, else one per physical core (so the
/// second hardware thread of each core stays free for the UI).
fn index_options(config: &Config) -> IndexOptions {
    let threads = config.threads();
    IndexOptions {
        front: FrontOptions {
            threads,
            ..FrontOptions::default()
        },
        ..IndexOptions::default()
    }
}

/// `--storage`, process-wide: set by `parse_args`; unset, the config file's `storage` counts.
pub(crate) static STORAGE: OnceLock<StorageMode> = OnceLock::new();

/// How an index folder of a dump of `dump_len` bytes is built.
#[cfg(not(target_family = "wasm"))]
struct Build {
    opts: BuildOptions,
    /// Whether it was the `auto` rule that chose file-backed scratch arrays: the build says so
    /// on stderr, with how to build in memory.
    auto_file: bool,
}

/// How an index folder of a dump of `dump_len` bytes is built: [`index_options`], and the
/// scratch arrays placed by `--storage`, else the config file's `storage`.
#[cfg(not(target_family = "wasm"))]
fn build_options(dump_len: u64) -> Build {
    let config = Config::load().unwrap_or_default();
    let mode = STORAGE.get().copied().unwrap_or_else(|| config.storage());
    let scratch = mode.placement(dump_len);
    Build {
        opts: BuildOptions {
            index: index_options(&config),
            scratch,
            ..BuildOptions::default()
        },
        auto_file: mode == StorageMode::Auto && scratch == Placement::File,
    }
}

#[cfg(not(target_family = "wasm"))]
impl Build {
    /// Called as the build starts its first step: the notice of an `auto` file-backed build.
    fn announce(&self) {
        if self.auto_file {
            out::err(&format!(
                "  file-backed, the dump is over {}: needs little memory, slower \
                 (--storage memory to build in memory)",
                format::bytes(FILE_BACKED_ABOVE)
            ));
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn times(stages: &[verne_index::disk::StageSeconds]) -> StageTimes {
    stages
        .iter()
        .map(|s| (s.stage.clone(), s.seconds))
        .collect()
}

/// Bytes of the files in `dir` (apparent sizes; one `stat` per file).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn folder_bytes(dir: &Path) -> Option<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(dir).ok()? {
        n += e.ok()?.metadata().ok()?.len();
    }
    Some(n)
}

#[cfg(not(target_family = "wasm"))]
fn run_info(req: &Request, o: &Opened, report: &BuildReport) -> RunInfo {
    let meta = &report.meta;
    RunInfo {
        path: req.path.clone(),
        file_bytes: o.src.len(),
        fingerprint: Some(o.fingerprint),
        index_dir: Some(report.dir.clone()),
        index_bytes: folder_bytes(&report.dir),
        built_graph: report.built.contains(&Stage::Graph),
        built_full: report.built.contains(&Stage::Full),
        graph_times: times(&meta.graph.stages),
        full_times: meta
            .full
            .as_ref()
            .map_or_else(Vec::new, |f| times(&f.stages)),
        open_seconds: req.asked.elapsed().as_secs_f64(),
    }
}

/// Opens `req`'s dump with at least the graph stage, building it if missing. `progress` gets
/// each stage as it starts (nothing when the index is there already).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn open_graph(req: &Request, progress: &SharedProgress) -> anyhow::Result<Heap> {
    if req.in_memory {
        return open_in_memory(req, progress);
    }
    let o = open_source(req)?;
    let build = build_options(o.src.len());
    let mut first = true;
    let report = ensure_index_cancellable(
        &*o.src,
        &req.path,
        &o.fingerprint,
        &o.dir,
        Stage::Graph,
        false,
        &build.opts,
        &mut |stage| {
            Progress::push(progress, stage);
            if std::mem::take(&mut first) {
                build.announce();
                if let Some(g) = &req.hold_graph {
                    g.wait();
                }
            }
        },
        &req.cancel,
    )?;
    let index = StoredIndex::open(&report.dir)?;
    let session = Session::stored(index, o.src.clone())?;
    Ok(Heap::new(session, run_info(req, &o, &report)))
}

/// Opens `req`'s dump: the browser has no index folders, so it is indexed in memory.
#[cfg(target_family = "wasm")]
pub(crate) fn open_graph(req: &Request, progress: &SharedProgress) -> anyhow::Result<Heap> {
    open_in_memory(req, progress)
}

/// Adds the full stage to `graph`'s index and opens it (seconds of work on a large dump).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn open_full(
    req: &Request,
    graph: &Heap,
    progress: &SharedProgress,
) -> anyhow::Result<Heap> {
    if let Some(g) = &req.gate {
        g.wait();
    }
    let started = Instant::now();
    let src = graph.session.source_arc();
    let (Some(fingerprint), Some(dir)) = (&graph.run.fingerprint, &graph.run.index_dir) else {
        anyhow::bail!("the index is not in a folder");
    };
    let o = Opened {
        src: src.clone(),
        fingerprint: *fingerprint,
        dir: dir.clone(),
    };
    let build = build_options(src.len());
    let mut first = true;
    let report = ensure_index_cancellable(
        &*src,
        &req.path,
        fingerprint,
        dir,
        Stage::Full,
        false,
        &build.opts,
        &mut |stage| {
            Progress::push(progress, stage);
            // The graph stage's build, if there was one, said it too: each build is on its own.
            if std::mem::take(&mut first) {
                build.announce();
            }
        },
        &req.cancel,
    )?;
    let index = StoredIndex::open(&report.dir)?;
    let session = Session::stored(index, src)?;
    let mut run = run_info(req, &o, &report);
    run.built_graph = graph.run.built_graph;
    run.open_seconds = graph.run.open_seconds + started.elapsed().as_secs_f64();
    Ok(Heap::new(session, run))
}

/// In the browser every index is in memory and has both stages already.
#[cfg(target_family = "wasm")]
pub(crate) fn open_full(_: &Request, _: &Heap, _: &SharedProgress) -> anyhow::Result<Heap> {
    anyhow::bail!("the index is not in a folder")
}

/// Opens `req`'s dump with both stages: the full stage is added unless the index has it.
pub(crate) fn open_both(req: &Request, progress: &SharedProgress) -> anyhow::Result<Heap> {
    let graph = open_graph(req, progress)?;
    if graph.has_full() {
        return Ok(graph);
    }
    open_full(req, &graph, progress)
}

/// Scans and indexes the dump in memory, both stages at once (no index folder).
fn open_in_memory(req: &Request, progress: &SharedProgress) -> anyhow::Result<Heap> {
    let config = Config::load()?;
    let src: Arc<dyn DumpSource> = Arc::from(platform::open_dump(&req.path, &config)?);
    index_in_memory(
        src,
        req.path.clone(),
        &req.cancel,
        req.asked,
        None,
        &mut |stage| Progress::push(progress, stage),
    )
}

/// Scans and indexes `src` in memory, both stages at once; `progress` hears each stage as it
/// starts (`scan` first). `path` and `asked` (when the open was asked for) go in the run's info.
/// A dump with more than `max_objects` objects is refused before its graph is built.
pub(crate) fn index_in_memory(
    src: Arc<dyn DumpSource>,
    path: PathBuf,
    cancel: &Cancel,
    asked: Instant,
    max_objects: Option<u64>,
    progress: &mut (dyn FnMut(&'static str) + Send),
) -> anyhow::Result<Heap> {
    progress("scan");
    let t = Instant::now();
    let scan = verne_index::scan_cancellable(&*src, cancel)?;
    let scan_seconds = t.elapsed().as_secs_f64();
    let mut opts = index_options(&Config::load().unwrap_or_default());
    opts.front.max_objects = max_objects;
    let index = verne_index::build_index_cancellable(&*src, &scan, &opts, progress, cancel)?;
    let mut graph_times = vec![("scan".to_owned(), scan_seconds)];
    graph_times.extend(index.times.iter().map(|t| (t.stage.to_owned(), t.seconds)));
    let run = RunInfo {
        path,
        file_bytes: src.len(),
        built_graph: true,
        built_full: true,
        graph_times,
        open_seconds: asked.elapsed().as_secs_f64(),
        ..RunInfo::default()
    };
    Ok(Heap::new(Session::in_memory(index, scan, src)?, run))
}

/// The index of a dump with a header and no records, held in memory: what the browser's main
/// window keeps where the desktop keeps the dump's heap. No view reads it (they read through
/// [`crate::data::Data`]); only the self-check's own checks read the heap, and they do not run
/// in the browser.
#[cfg(target_family = "wasm")]
pub(crate) fn stand_in() -> anyhow::Result<Heap> {
    let mut bytes = b"JAVA PROFILE 1.0.2\0".to_vec();
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(&0u64.to_be_bytes());
    index_in_memory(
        Arc::new(verne_store::MemorySource::new(bytes)),
        PathBuf::new(),
        &Cancel::default(),
        Instant::now(),
        None,
        &mut |_| {},
    )
}

/// A source whose file seems to change while it is read: its modification time now is a
/// second later than when it was opened. Only for the self-check of that error.
#[cfg(not(target_family = "wasm"))]
struct Changing(Arc<dyn DumpSource>);

#[cfg(not(target_family = "wasm"))]
impl DumpSource for Changing {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        self.0.read_exact_at(offset, buf)
    }

    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        Ok(self.0.stat_now()?.map(|s| SourceStat {
            len: s.len,
            modified: Some(
                s.modified.unwrap_or(SystemTime::UNIX_EPOCH) + std::time::Duration::from_secs(1),
            ),
        }))
    }

    fn stat_at_open(&self) -> Option<SourceStat> {
        self.0.stat_at_open()
    }
}

//! [`Sql`]: an opened index with a `DataFusion` session and the Tokio runtime it runs on.
//!
//! Blocking calls ([`Sql::run`], [`Sql::collect`]) run the query on the runtime and hand the
//! batches to the caller on its own thread; [`Sql::stream`] returns a stream any executor can
//! drive, and [`Sql::start`] the result's parts (the schema, then the batches up to a row
//! limit) for a caller that must not block, such as a UI thread. Either way, dropping the call
//! (a timeout, a dropped future, stream or [`Rows`]) stops the query: `DataFusion`'s tasks are
//! aborted and the scans yield at every batch.
//!
//! Natively the runtime has a worker thread per core and sorts spill into a scratch folder
//! when the options name one ([`Options::scratch_dir`]); without one nothing spills and a
//! query over the memory limit fails. On wasm32 it is a current-thread runtime that runs only
//! while the caller drives it ([`Sql::run`], [`Sql::step`]), nothing spills, and a timeout is
//! checked whenever the query hands over a part.

use std::num::NonZeroUsize;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskCx, Poll};
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use std::time::SystemTime;

use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::execution::SendableRecordBatchStream;
use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::{
    FairSpillPool, GreedyMemoryPool, MemoryPool, TrackConsumersPool,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::{SQLOptions, SessionConfig, SessionContext};
use futures::{Stream, StreamExt};
use tokio::runtime::Runtime;
#[cfg(not(target_family = "wasm"))]
use verne_index::disk::StoredIndex;
use verne_store::Stage;

use crate::error::Error;
use crate::heap::Heap;
use crate::memory::{Memory, SessionOwner};

/// Settings of a [`Sql`] session.
#[derive(Clone)]
pub struct Options {
    /// Worker threads and scan partitions; 0 = one per physical core (always one on wasm32).
    pub threads: usize,
    /// Memory `DataFusion` may hold for sorts, joins and aggregations before it spills
    /// (`None`: no limit). Batches that point into the index's mappings count too.
    pub memory_limit: Option<u64>,
    /// Folder for spill files: a folder of this process, readable only by its user, is made
    /// inside it and removed when the session is dropped. `None`: nothing spills, and a query
    /// over [`Options::memory_limit`] fails (always so on wasm32).
    pub scratch_dir: Option<PathBuf>,
    /// Rows per batch.
    pub batch_size: usize,
    /// The dump the index was built from, for what needs object contents: `path_to_root`
    /// leaves out weak references as `verne path` does only when it can read them.
    pub dump: Option<Arc<dyn verne_store::DumpSource>>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("threads", &self.threads)
            .field("memory_limit", &self.memory_limit)
            .field("scratch_dir", &self.scratch_dir)
            .field("batch_size", &self.batch_size)
            .field("dump", &self.dump.is_some())
            .finish()
    }
}

impl Options {
    /// Defaults: one thread per physical core, no memory limit, 8192-row batches, spill files
    /// under `scratch_dir`.
    pub fn new(scratch_dir: PathBuf) -> Self {
        Self {
            scratch_dir: Some(scratch_dir),
            ..Self::without_spilling()
        }
    }

    /// The defaults of [`Options::new`] without a scratch folder: nothing is written to disk.
    pub fn without_spilling() -> Self {
        Self {
            threads: 0,
            memory_limit: None,
            scratch_dir: None,
            batch_size: 8192,
            dump: None,
        }
    }
}

/// Per-query settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct Query {
    /// Stop after this many rows and report the result as truncated.
    pub max_rows: Option<u64>,
    /// Stop the query (and fail) after this long.
    pub timeout: Option<Duration>,
}

/// What a finished query produced.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub schema: SchemaRef,
    pub rows: u64,
    /// More rows existed than [`Query::max_rows`].
    pub truncated: bool,
}

/// Receives a query's result as it is produced.
pub trait Sink {
    /// Called once, before any batch.
    fn schema(&mut self, schema: &SchemaRef) -> Result<(), Error>;
    fn batch(&mut self, batch: &RecordBatch) -> Result<(), Error>;
}

/// A session's own folder under the scratch root, readable only by its user (mode 0700 on
/// Unix), removed on drop. Folders of earlier processes that were killed are removed when they
/// are a day old.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
struct Scratch {
    dir: PathBuf,
}

/// Numbers the scratch folders of this process: two sessions opened at the same instant get
/// folders of their own.
#[cfg(not(target_family = "wasm"))]
static SCRATCH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(target_family = "wasm"))]
const STALE: Duration = Duration::from_hours(24);

#[cfg(not(target_family = "wasm"))]
impl Scratch {
    fn new(root: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(root).map_err(Error::Runtime)?;
        if let Ok(entries) = std::fs::read_dir(root) {
            for e in entries.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > STALE);
                if old {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = SCRATCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = root.join(format!("{}-{stamp}-{seq}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(Error::Runtime)?;
        Ok(Self { dir })
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Partitions that fit a memory limit: each sort partition then holds at least 32 MiB before
/// it spills, which a sort of tens of millions of rows needs to merge its spill files.
fn partitions_for(threads: usize, memory_limit: Option<u64>) -> usize {
    const PER_PARTITION: u64 = 32 << 20;
    match memory_limit {
        Some(m) => threads.min(
            usize::try_from(m / PER_PARTITION)
                .unwrap_or(usize::MAX)
                .max(1),
        ),
        None => threads,
    }
}

/// SQL over one opened index.
pub struct Sql {
    /// Always `Some` until dropped: see the `Drop` impl.
    rt: Option<Runtime>,
    ctx: SessionContext,
    heap: Arc<Heap>,
    /// The dumps attached with [`Sql::attach`], by schema name (as many as the caller
    /// attaches, a handful).
    attached: Vec<(String, Arc<Heap>)>,
    partitions: usize,
    /// Dropped after the session (field order), so no spill file of a finished query outlives
    /// it. `None` when nothing spills.
    #[cfg(not(target_family = "wasm"))]
    scratch: Option<Scratch>,
}

impl std::fmt::Debug for Sql {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("Sql");
        d.field("stage", &self.heap.stage())
            .field("partitions", &self.partitions);
        #[cfg(not(target_family = "wasm"))]
        d.field("scratch", &self.scratch.as_ref().map(|s| &s.dir));
        d.finish_non_exhaustive()
    }
}

impl Sql {
    /// A session over `index`: maps its arrays (nothing is read), registers the tables and
    /// functions, starts the runtime.
    #[cfg(not(target_family = "wasm"))]
    pub fn open(index: Arc<StoredIndex>, opts: &Options) -> Result<Self, Error> {
        let mut heap = Heap::open(index)?;
        heap.dump.clone_from(&opts.dump);
        Self::over(heap, opts)
    }

    /// A session over the in-memory index of `owner`'s [`verne_engine::Session`], with the
    /// same tables and functions as over the stored index of the same dump: shares its arrays
    /// (nothing is copied; `owner` is kept alive), registers the tables and functions, starts
    /// the runtime. Object contents are read from [`Options::dump`], else from the session's
    /// own dump. Fails with [`Error::NotInMemory`] if the session is over a stored index.
    pub fn open_memory(owner: Arc<dyn SessionOwner>, opts: &Options) -> Result<Self, Error> {
        let dump = opts
            .dump
            .clone()
            .unwrap_or_else(|| owner.session().source_arc());
        let mut heap = Heap::open(Arc::new(Memory(owner)))?;
        heap.dump = Some(dump);
        Self::over(heap, opts)
    }

    fn over(heap: Heap, opts: &Options) -> Result<Self, Error> {
        let heap = Arc::new(heap);
        let threads = if cfg!(target_family = "wasm") {
            1
        } else if opts.threads == 0 {
            verne_store::cpu::physical_cores().max(1)
        } else {
            opts.threads
        };
        let partitions = partitions_for(threads, opts.memory_limit);
        #[cfg(not(target_family = "wasm"))]
        let scratch = opts.scratch_dir.as_deref().map(Scratch::new).transpose()?;
        #[cfg(not(target_family = "wasm"))]
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .thread_name("verne-sql")
            .enable_time()
            .build()
            .map_err(Error::Runtime)?;
        // No time driver: its clock is std's, which wasm32 does not have.
        #[cfg(target_family = "wasm")]
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(Error::Runtime)?;
        #[cfg(not(target_family = "wasm"))]
        let spill_dir = scratch.as_ref().map(|s| s.dir.clone());
        #[cfg(target_family = "wasm")]
        let spill_dir: Option<PathBuf> = None;
        let spills = spill_dir.is_some();
        // Without a folder nothing spills: a query over the memory limit fails.
        let mode = spill_dir.map_or(DiskManagerMode::Disabled, |d| {
            DiskManagerMode::Directories(vec![d])
        });
        let mut env = RuntimeEnvBuilder::new()
            .with_disk_manager_builder(DiskManagerBuilder::default().with_mode(mode));
        let mut config = SessionConfig::new()
            .with_target_partitions(partitions)
            .with_batch_size(opts.batch_size.max(1))
            .with_information_schema(true);
        if let Some(limit) = opts.memory_limit {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            let top = NonZeroUsize::new(3).unwrap_or(NonZeroUsize::MIN);
            // Nothing can spill: the whole budget for whoever asks.
            let pool: Arc<dyn MemoryPool> = if spills {
                Arc::new(TrackConsumersPool::new(FairSpillPool::new(limit), top))
            } else {
                Arc::new(TrackConsumersPool::new(GreedyMemoryPool::new(limit), top))
            };
            env = env.with_memory_pool(pool);
            // What a sort holds back for merging its spill files: a share of its part of the
            // pool (DataFusion's default of 10 MiB per partition fails small pools).
            let per = limit / partitions.max(1);
            let exec = &mut config.options_mut().execution;
            exec.sort_spill_reservation_bytes =
                (per / 4).clamp(256 << 10, exec.sort_spill_reservation_bytes);
            exec.sort_in_place_threshold_bytes =
                (per / 8).clamp(64 << 10, exec.sort_in_place_threshold_bytes);
        }
        let env = env
            .build_arc()
            .map_err(|e| Error::from_datafusion(&e, Stage::Graph))?;
        let ctx = SessionContext::new_with_config_rt(config, env);
        crate::register(&ctx, &heap);
        Ok(Self {
            rt: Some(rt),
            ctx,
            heap,
            attached: Vec::new(),
            partitions,
            #[cfg(not(target_family = "wasm"))]
            scratch,
        })
    }

    /// Attaches the index of another dump: its tables become `<name>.objects`,
    /// `<name>.classes` and so on, and its functions `<name>_class_name(id)`,
    /// `<name>_dominated(id)` and so on, next to the main dump's. `name` is a lowercase SQL
    /// identifier (letters, digits, `_`, not starting with a digit) other than `public` and
    /// `information_schema`, used once. `dump` is what that index was built from, for the
    /// functions that read object contents.
    #[cfg(not(target_family = "wasm"))]
    pub fn attach(
        &mut self,
        name: &str,
        index: Arc<StoredIndex>,
        dump: Option<Arc<dyn verne_store::DumpSource>>,
    ) -> Result<(), Error> {
        let valid = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid || name == "public" || name == "information_schema" {
            return Err(Error::Sql {
                message: format!(
                    "cannot attach a dump as {name:?}: the name must be a lowercase SQL \
                     identifier (a-z, 0-9, _), not public or information_schema"
                ),
            });
        }
        let mut heap = Heap::open(index)?;
        heap.dump = dump;
        let heap = Arc::new(heap);
        crate::register_attached(&self.ctx, name, &heap)?;
        self.attached.push((name.to_owned(), heap));
        Ok(())
    }

    /// The attached dumps' names and stages, in the order they were attached.
    pub fn attached(&self) -> impl Iterator<Item = (&str, Stage)> {
        self.attached.iter().map(|(n, h)| (n.as_str(), h.stage()))
    }

    /// The stages the index has.
    pub fn stage(&self) -> Stage {
        self.heap.stage()
    }

    /// Scan partitions (threads, fewer under a small memory limit).
    pub fn partitions(&self) -> usize {
        self.partitions
    }

    /// The folder this session spills into (removed on drop), if it spills.
    #[cfg(not(target_family = "wasm"))]
    pub fn scratch_dir(&self) -> Option<&Path> {
        self.scratch.as_ref().map(|s| s.dir.as_path())
    }

    /// The `DataFusion` session, for callers that want its full API.
    pub fn context(&self) -> &SessionContext {
        &self.ctx
    }

    /// Plans `sql`: one query statement (SELECT, WITH, EXPLAIN, SHOW, DESCRIBE); statements
    /// that change anything or touch files are refused.
    async fn plan(
        ctx: SessionContext,
        sql: String,
        max_rows: Option<u64>,
    ) -> datafusion::error::Result<datafusion::dataframe::DataFrame> {
        let opts = SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        let df = ctx.sql_with_options(&sql, opts).await?;
        // EXPLAIN [ANALYZE] must stay the root of its plan.
        let explain = matches!(
            df.logical_plan(),
            datafusion::logical_expr::LogicalPlan::Explain(_)
                | datafusion::logical_expr::LogicalPlan::Analyze(_)
        );
        match max_rows {
            _ if explain => Ok(df),
            None => Ok(df),
            Some(n) => {
                let fetch = usize::try_from(n.saturating_add(1)).unwrap_or(usize::MAX);
                df.limit(0, Some(fetch))
            }
        }
    }

    /// Runs `sql`, handing the schema and then each batch to `sink` on this thread. With
    /// [`Query::max_rows`], stops after that many rows (the last batch is cut) and reports
    /// whether there were more. With [`Query::timeout`], gives up at the deadline even if an
    /// operator is in the middle of a long batch (the query is aborted and its threads go
    /// back to the pool when that batch ends).
    pub fn run(&self, sql: &str, q: &Query, sink: &mut dyn Sink) -> Result<Outcome, Error> {
        let mut rows = self.start(sql, q.max_rows);
        // Natively the deadline is kept by a thread of its own: Tokio's timers run on the
        // worker threads, which may all be busy in the query's long batches.
        let timer = q.timeout.map(Deadline::start);
        let _enter = self.rt().enter();
        self.rt().block_on(async {
            let schema = match timed(rows.next(), timer.as_ref()).await? {
                Some(Ok(Part::Schema(s))) => s,
                Some(Err(e)) => return Err(e),
                Some(Ok(Part::Batch(_))) | None => {
                    return Err(Error::Sql {
                        message: "the query ended before it started".to_owned(),
                    });
                }
            };
            sink.schema(&schema)?;
            while let Some(part) = timed(rows.next(), timer.as_ref()).await? {
                match part? {
                    Part::Batch(b) => sink.batch(&b)?,
                    Part::Schema(_) => {}
                }
            }
            Ok(Outcome {
                schema,
                rows: rows.rows(),
                truncated: rows.truncated(),
            })
        })
    }

    /// Starts `sql` and returns its result as it comes ([`Rows`]): the schema, then the
    /// batches, at most `max_rows` rows (the last batch cut, [`Rows::truncated`] set when there
    /// were more). Nothing blocks: the query is planned and run on this session's runtime, and
    /// any executor (or none: a thread can poll it with a simple `block_on`) awaits
    /// [`Rows::next`]. Dropping the [`Rows`] stops the query, as a timeout does. On wasm32 the
    /// query runs only while [`Sql::step`] (or [`Sql::run`]) drives the runtime.
    pub fn start(&self, sql: &str, max_rows: Option<u64>) -> Rows {
        Rows {
            query: self.spawn(sql, max_rows),
            max: max_rows,
            count: 0,
            truncated: false,
            done: false,
        }
    }

    /// The next part of `rows` (started with [`Sql::start`] on this session), waiting for it
    /// on this thread: the runtime runs the query until the part is there, which is how a host
    /// without threads (wasm32) runs a query at all. Blocks, so not from async code.
    pub fn step(&self, rows: &mut Rows) -> Option<Result<Part, Error>> {
        self.rt().block_on(rows.next())
    }

    /// Runs `sql` and returns every batch (tests and small results).
    pub fn collect(&self, sql: &str) -> Result<Vec<RecordBatch>, Error> {
        struct Keep(Vec<RecordBatch>);
        impl Sink for Keep {
            fn schema(&mut self, _: &SchemaRef) -> Result<(), Error> {
                Ok(())
            }
            fn batch(&mut self, b: &RecordBatch) -> Result<(), Error> {
                self.0.push(b.clone());
                Ok(())
            }
        }
        let mut keep = Keep(Vec::new());
        self.run(sql, &Query::default(), &mut keep)?;
        Ok(keep.0)
    }

    /// Streams `sql`'s batches; any executor can poll the stream. Dropping it stops the
    /// query.
    pub fn stream(&self, sql: &str) -> QueryStream {
        self.spawn(sql, None)
    }

    /// Plans and runs `sql` on the runtime, sending its schema, batches and error (at most
    /// `max + 1` rows) to the returned stream.
    fn spawn(&self, sql: &str, max: Option<u64>) -> QueryStream {
        let (ctx, sql, stage) = (self.ctx.clone(), sql.to_owned(), self.stage());
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let handle = self.rt().spawn(async move {
            let stream: Result<SendableRecordBatchStream, Error> = async {
                let df = Self::plan(ctx, sql, max)
                    .await
                    .map_err(|e| Error::from_datafusion(&e, stage))?;
                df.execute_stream()
                    .await
                    .map_err(|e| Error::from_datafusion(&e, stage))
            }
            .await;
            let mut stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Msg::Failed(e)).await;
                    return;
                }
            };
            if tx.send(Msg::Schema(stream.schema())).await.is_err() {
                return;
            }
            while let Some(b) = stream.next().await {
                let m = b.map_or_else(
                    |e| Msg::Failed(Error::from_datafusion(&e, stage)),
                    Msg::Batch,
                );
                if tx.send(m).await.is_err() {
                    return;
                }
            }
        });
        QueryStream { rx, handle }
    }
}

impl Sql {
    /// Batches the scans of this session have made so far (tests use it to see a query
    /// stop, or a join's filter skip most of a table).
    #[doc(hidden)]
    pub fn scan_batches(&self) -> u64 {
        self.heap.batches.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Threads still producing rows from the dump (`strings`, `collections`, ...) for this
    /// session's queries, finished or not (tests use it to see a dropped query's passes end).
    #[doc(hidden)]
    pub fn running_producers(&self) -> usize {
        self.heap
            .producers
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Tasks alive on this session's runtime: the queries' and `DataFusion`'s own (tests and
    /// the app's self-check use it to see a dropped query end).
    #[doc(hidden)]
    pub fn running_tasks(&self) -> usize {
        self.rt().metrics().num_alive_tasks()
    }

    #[expect(clippy::expect_used, reason = "only `drop` takes the runtime")]
    fn rt(&self) -> &Runtime {
        self.rt
            .as_ref()
            .expect("the runtime lives as long as the session")
    }
}

impl Drop for Sql {
    /// Does not wait for a query that was given up on (a timeout) in the middle of a long
    /// batch: its thread finishes that batch in the background and exits.
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// A timeout kept by a thread that sleeps until it, or until the query ends (drop).
#[cfg(not(target_family = "wasm"))]
struct Deadline {
    after: Duration,
    fired: Arc<tokio::sync::Notify>,
    _done: std::sync::mpsc::Sender<()>,
}

#[cfg(not(target_family = "wasm"))]
impl Deadline {
    fn start(after: Duration) -> Self {
        let fired = Arc::new(tokio::sync::Notify::new());
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let notify = Arc::clone(&fired);
        std::thread::spawn(move || {
            // Disconnected: the query ended first.
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(after) {
                notify.notify_one();
            }
        });
        Self {
            after,
            fired,
            _done: done,
        }
    }
}

/// `f`'s output, or a timeout when `timer` fires first.
#[cfg(not(target_family = "wasm"))]
async fn timed<F: std::future::Future>(f: F, timer: Option<&Deadline>) -> Result<F::Output, Error> {
    let Some(t) = timer else {
        return Ok(f.await);
    };
    let f = std::pin::pin!(f);
    let fired = std::pin::pin!(t.fired.notified());
    match futures::future::select(f, fired).await {
        futures::future::Either::Left((m, _)) => Ok(m),
        futures::future::Either::Right(_) => Err(Error::Timeout(t.after)),
    }
}

/// A timeout checked whenever the query is polled (wasm32: no thread can keep it).
#[cfg(target_family = "wasm")]
struct Deadline {
    after: Duration,
    at: web_time::Instant,
}

#[cfg(target_family = "wasm")]
impl Deadline {
    fn start(after: Duration) -> Self {
        Self {
            after,
            at: web_time::Instant::now() + after,
        }
    }
}

/// `f`'s output, or a timeout when `f` is still pending past `timer`'s deadline.
#[cfg(target_family = "wasm")]
async fn timed<F: std::future::Future>(f: F, timer: Option<&Deadline>) -> Result<F::Output, Error> {
    let Some(t) = timer else {
        return Ok(f.await);
    };
    let mut f = std::pin::pin!(f);
    std::future::poll_fn(|cx| match f.as_mut().poll(cx) {
        Poll::Ready(m) => Poll::Ready(Ok(m)),
        Poll::Pending if web_time::Instant::now() >= t.at => {
            Poll::Ready(Err(Error::Timeout(t.after)))
        }
        Poll::Pending => Poll::Pending,
    })
    .await
}

/// What a running query sends to its caller.
enum Msg {
    Schema(SchemaRef),
    Batch(RecordBatch),
    Failed(Error),
}

/// The batches of a query ([`Sql::stream`]); dropping it aborts the query.
#[derive(Debug)]
pub struct QueryStream {
    rx: tokio::sync::mpsc::Receiver<Msg>,
    handle: tokio::task::JoinHandle<()>,
}

impl Stream for QueryStream {
    type Item = Result<RecordBatch, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<Option<Self::Item>> {
        loop {
            return match self.rx.poll_recv(cx) {
                Poll::Ready(Some(Msg::Schema(_))) => continue,
                Poll::Ready(Some(Msg::Batch(b))) => Poll::Ready(Some(Ok(b))),
                Poll::Ready(Some(Msg::Failed(e))) => Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            };
        }
    }
}

impl Drop for QueryStream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// One part of a query's result, as [`Rows::next`] hands it out.
#[derive(Debug)]
pub enum Part {
    /// The result's columns: always the first part.
    Schema(SchemaRef),
    /// Rows, never none (the last batch is cut at the row limit).
    Batch(RecordBatch),
}

/// A query started with [`Sql::start`]: its schema, then its batches, as they are made.
/// Dropping it stops the query (its tasks are aborted, the scans and the passes over the dump
/// stop at their next batch); so does reaching the row limit.
#[derive(Debug)]
pub struct Rows {
    query: QueryStream,
    max: Option<u64>,
    count: u64,
    truncated: bool,
    done: bool,
}

impl Rows {
    /// The next part of the result: [`Part::Schema`] first, then the batches; an error ends
    /// the result, and so does `None`. Waits for the query without blocking the thread.
    pub async fn next(&mut self) -> Option<Result<Part, Error>> {
        if self.done {
            return None;
        }
        loop {
            let Some(m) = self.query.rx.recv().await else {
                self.done = true;
                return None;
            };
            let batch = match m {
                Msg::Schema(s) => return Some(Ok(Part::Schema(s))),
                Msg::Failed(e) => {
                    self.stop();
                    return Some(Err(e));
                }
                Msg::Batch(b) => b,
            };
            let n = batch.num_rows() as u64;
            if n == 0 {
                continue;
            }
            let room = self.max.map_or(u64::MAX, |m| m - self.count);
            if n > room {
                // More rows than wanted: the result is cut here and the query stopped.
                self.truncated = true;
                self.stop();
                if room == 0 {
                    return None;
                }
                self.count += room;
                let keep = usize::try_from(room).unwrap_or(usize::MAX);
                return Some(Ok(Part::Batch(batch.slice(0, keep))));
            }
            self.count += n;
            return Some(Ok(Part::Batch(batch)));
        }
    }

    /// Rows handed out so far.
    pub fn rows(&self) -> u64 {
        self.count
    }

    /// The result had more rows than the limit (known once the limit is reached).
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Ends the result and aborts the query (what dropping does, without the drop).
    pub fn stop(&mut self) {
        self.done = true;
        self.query.handle.abort();
    }
}

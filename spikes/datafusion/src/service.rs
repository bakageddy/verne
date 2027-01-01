//! `SqlService`: owns a tokio runtime; futures and streams it returns can be
//! driven by any executor (GPUI's, `pollster`, `futures::executor`).
//!
//! Cancellation: each query runs as one tokio task. The returned future or
//! stream aborts that task when dropped; DataFusion's own spawned tasks
//! (repartition, spill merge) are `SpawnedTask`s that abort when their owner
//! is dropped, so the whole query tree stops at its next await point.

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use datafusion::arrow::array::RecordBatch;
use datafusion::common::{DataFusionError, Result};
use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::{FairSpillPool, TrackConsumersPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::{SessionConfig, SessionContext};
use futures::{Stream, StreamExt};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::heap::Heap;

#[derive(Debug, Clone)]
pub struct Config {
    /// Tokio worker threads (also the default partition count).
    pub threads: usize,
    pub partitions: usize,
    pub batch_size: usize,
    pub buffers: crate::scan::BufferMode,
    /// DataFusion memory pool size; `None` = unbounded.
    pub memory_limit: Option<usize>,
    /// Where spill files go; `None` = OS temp dir.
    pub spill_dir: Option<PathBuf>,
    /// Memory each sort reserves up front for its merge phase (DataFusion default 10 MB).
    pub sort_spill_reservation: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        Config { threads, partitions: threads, batch_size: 8192, buffers: crate::scan::BufferMode::ZeroCopy, memory_limit: None, spill_dir: None, sort_spill_reservation: None }
    }
}

pub struct SqlService {
    rt: Runtime,
    ctx: SessionContext,
}

impl SqlService {
    pub fn new(heap: Arc<Heap>, cfg: &Config) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(cfg.threads)
            .thread_name("verne-sql")
            .enable_all()
            .build()?;
        let mut env = RuntimeEnvBuilder::new();
        if let Some(limit) = cfg.memory_limit {
            let pool = TrackConsumersPool::new(FairSpillPool::new(limit), NonZeroUsize::new(5).unwrap());
            env = env.with_memory_pool(Arc::new(pool));
        }
        if let Some(dir) = &cfg.spill_dir {
            std::fs::create_dir_all(dir)?;
            env = env
                .with_disk_manager_builder(DiskManagerBuilder::default().with_mode(DiskManagerMode::Directories(vec![dir.clone()])));
        }
        let mut config = SessionConfig::new();
        if let Some(r) = cfg.sort_spill_reservation {
            config.options_mut().execution.sort_spill_reservation_bytes = r;
        }
        let config = config
            .with_target_partitions(cfg.partitions)
            .with_batch_size(cfg.batch_size)
            .with_information_schema(true);
        let ctx = SessionContext::new_with_config_rt(config, env.build_arc()?);
        crate::register(&ctx, heap, cfg.buffers)?;
        Ok(SqlService { rt, ctx })
    }

    pub fn ctx(&self) -> &SessionContext {
        &self.ctx
    }

    /// Run a query to completion. Await from any executor; drop to cancel.
    pub fn query(&self, sql: impl Into<String>) -> QueryFuture {
        let (ctx, sql) = (self.ctx.clone(), sql.into());
        QueryFuture { handle: self.rt.spawn(async move { ctx.sql(&sql).await?.collect().await }) }
    }

    /// Stream a query's batches (bounded channel = backpressure). Drop to cancel.
    pub fn query_stream(&self, sql: impl Into<String>) -> QueryStream {
        let (ctx, sql) = (self.ctx.clone(), sql.into());
        let (tx, rx) = mpsc::channel(2);
        let handle = self.rt.spawn(async move {
            let mut stream = match ctx.sql(&sql).await {
                Ok(df) => match df.execute_stream().await {
                    Ok(s) => s,
                    Err(e) => return drop(tx.send(Err(e)).await),
                },
                Err(e) => return drop(tx.send(Err(e)).await),
            };
            while let Some(batch) = stream.next().await {
                if tx.send(batch).await.is_err() {
                    return; // receiver dropped
                }
            }
        });
        QueryStream { rx, handle }
    }
}

pub struct QueryFuture {
    handle: JoinHandle<Result<Vec<RecordBatch>>>,
}

impl Future for QueryFuture {
    type Output = Result<Vec<RecordBatch>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.handle).poll(cx) {
            Poll::Ready(Ok(r)) => Poll::Ready(r),
            Poll::Ready(Err(e)) => Poll::Ready(Err(DataFusionError::External(Box::new(e)))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for QueryFuture {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub struct QueryStream {
    rx: mpsc::Receiver<Result<RecordBatch>>,
    handle: JoinHandle<()>,
}

impl Stream for QueryStream {
    type Item = Result<RecordBatch>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for QueryStream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

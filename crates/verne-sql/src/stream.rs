//! Rows made by the engine's passes and walks ([`ProducerExec`]): the engine calls back with
//! each string, collection or member, from its own worker threads; a thread of the query
//! (not a Tokio worker: the passes block) runs it and hands batches to the query through a
//! bounded channel ([`spawn_producer`]).
//!
//! Memory stays flat: the channel holds [`CHANNEL`] batches, and each engine worker fills at
//! most one batch before it waits for room. Dropping the query's stream (a timeout, a dropped
//! query, a `LIMIT` met) sets the producer's stop flag, which the engine's passes check at every
//! record, and closes the channel, which ends the next send.
//!
//! On wasm32 (no threads) the producer runs inside the stream when it is first polled and its
//! batches are kept until the stream hands them out: memory grows with the rows (at most the
//! pushed-down limit), and the stop flag still ends the passes once the limit is met.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::heap::Heap;
use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::common::{Result, Statistics};
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType, SchedulingType};
use datafusion::physical_plan::statistics::StatisticsArgs;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    ReplaceChildrenOptions, SendableRecordBatchStream,
};

#[cfg(not(target_family = "wasm"))]
/// Batches waiting in a producer's channel, at most.
const CHANNEL: usize = 2;

/// Makes a producer's stream, given the row limit pushed into the scan.
pub(crate) type Make =
    Arc<dyn Fn(Option<usize>) -> Result<SendableRecordBatchStream> + Send + Sync>;

/// A leaf plan of one partition whose batches come from [`Make`].
#[derive(Clone)]
pub(crate) struct ProducerExec {
    /// What it reads (for `EXPLAIN`).
    name: &'static str,
    schema: SchemaRef,
    props: Arc<PlanProperties>,
    limit: Option<usize>,
    make: Make,
}

impl fmt::Debug for ProducerExec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProducerExec")
            .field("name", &self.name)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl ProducerExec {
    pub(crate) fn new(
        name: &'static str,
        schema: SchemaRef,
        limit: Option<usize>,
        make: Make,
    ) -> Self {
        let props = Arc::new(
            PlanProperties::new(
                EquivalenceProperties::new(Arc::clone(&schema)),
                Partitioning::UnknownPartitioning(1),
                EmissionType::Incremental,
                Boundedness::Bounded,
            )
            .with_scheduling_type(SchedulingType::Cooperative),
        );
        Self {
            name,
            schema,
            props,
            limit,
            make,
        }
    }
}

impl DisplayAs for ProducerExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ProducerScan: {}, cols={:?}, limit={:?}",
            self.name,
            self.schema
                .fields()
                .iter()
                .map(|c| c.name().as_str())
                .collect::<Vec<_>>(),
            self.limit
        )
    }
}

impl ExecutionPlan for ProducerExec {
    fn name(&self) -> &'static str {
        "ProducerExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.props
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn replace_children(
        self: Arc<Self>,
        _: Vec<Arc<dyn ExecutionPlan>>,
        _: ReplaceChildrenOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    #[allow(deprecated)]
    fn with_new_children(
        self: Arc<Self>,
        _: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn with_fetch(&self, limit: Option<usize>) -> Option<Arc<dyn ExecutionPlan>> {
        let mut s = self.clone();
        s.limit = limit;
        Some(Arc::new(s))
    }

    fn fetch(&self) -> Option<usize> {
        self.limit
    }

    fn statistics_from_inputs(
        &self,
        _: &[Arc<Statistics>],
        _: &StatisticsArgs,
    ) -> Result<Arc<Statistics>> {
        Ok(Arc::new(Statistics::new_unknown(&self.schema)))
    }

    fn execute(
        &self,
        partition: usize,
        _ctx: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        if partition != 0 {
            return Err(DataFusionError::Internal(format!(
                "{} has one partition, not {partition}",
                self.name
            )));
        }
        (self.make)(self.limit)
    }
}

/// Where a producer sends its batches.
#[derive(Clone)]
pub(crate) struct Sender {
    #[cfg(not(target_family = "wasm"))]
    tx: tokio::sync::mpsc::Sender<Result<RecordBatch>>,
    /// The batches made so far, handed out when the producer returns.
    #[cfg(target_family = "wasm")]
    out: Arc<std::sync::Mutex<Vec<RecordBatch>>>,
    stop: Arc<AtomicBool>,
    /// Rows still wanted (the pushed-down limit), shared by the engine's workers.
    left: Arc<std::sync::atomic::AtomicUsize>,
    /// Counts the batches sent ([`Heap::batches`]).
    heap: Arc<Heap>,
}

impl Sender {
    /// Whether the query gave up on the rows (dropped, or has all it wants): the engine's
    /// passes stop when this flag is set.
    pub(crate) fn stop_flag(&self) -> &AtomicBool {
        &self.stop
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Sends `batch` (cut to the rows still wanted), waiting for room; `false` when no more
    /// rows are wanted, after which the producer should end.
    pub(crate) fn send(&self, batch: RecordBatch) -> bool {
        if self.stopped() {
            return false;
        }
        let n = batch.num_rows();
        let mut take = n;
        let mut last = false;
        let _ = self
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                take = n.min(left);
                last = take == left;
                Some(left - take)
            });
        if take == 0 {
            self.stop.store(true, Ordering::Relaxed);
            return false;
        }
        let batch = if take < n {
            batch.slice(0, take)
        } else {
            batch
        };
        self.heap.batches.fetch_add(1, Ordering::Relaxed);
        if !self.deliver(batch) || last {
            self.stop.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }
}

impl Sender {
    /// Hands `batch` to the query, waiting for room; `false` when the query is gone.
    #[cfg(not(target_family = "wasm"))]
    fn deliver(&self, batch: RecordBatch) -> bool {
        self.tx.blocking_send(Ok(batch)).is_ok()
    }

    /// Keeps `batch` for the stream.
    #[cfg(target_family = "wasm")]
    fn deliver(&self, batch: RecordBatch) -> bool {
        self.out.lock().map(|mut v| v.push(batch)).is_ok()
    }
}

/// The receiving end: a stream that sets the stop flag when dropped.
#[cfg(not(target_family = "wasm"))]
struct Receiver {
    rx: tokio::sync::mpsc::Receiver<Result<RecordBatch>>,
    stop: Arc<AtomicBool>,
}

#[cfg(not(target_family = "wasm"))]
impl futures::Stream for Receiver {
    type Item = Result<RecordBatch>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Runs `run` on a thread of its own and streams what it sends. An error it returns ends the
/// stream with that error (unless the query stopped first, when nobody reads it). At most
/// `limit` rows are sent.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn spawn_producer(
    name: &'static str,
    heap: &Arc<Heap>,
    schema: SchemaRef,
    limit: Option<usize>,
    run: impl FnOnce(&Sender) -> Result<()> + Send + 'static,
) -> Result<SendableRecordBatchStream> {
    let (tx, rx) = tokio::sync::mpsc::channel(CHANNEL);
    let stop = Arc::new(AtomicBool::new(false));
    let sender = Sender {
        tx,
        stop: Arc::clone(&stop),
        left: Arc::new(std::sync::atomic::AtomicUsize::new(
            limit.unwrap_or(usize::MAX),
        )),
        heap: Arc::clone(heap),
    };
    heap.producers.fetch_add(1, Ordering::Relaxed);
    std::thread::Builder::new()
        .name(format!("verne-sql-{name}"))
        .spawn(move || {
            if let Err(e) = run(&sender)
                && !sender.stopped()
            {
                let _ = sender.tx.blocking_send(Err(e));
            }
            sender.heap.producers.fetch_sub(1, Ordering::Relaxed);
        })
        .map_err(|e| {
            heap.producers.fetch_sub(1, Ordering::Relaxed);
            DataFusionError::External(Box::new(crate::Error::Runtime(e)))
        })?;
    Ok(Box::pin(RecordBatchStreamAdapter::new(
        schema,
        Receiver { rx, stop },
    )))
}

/// Runs `run` inside the stream, when it is first polled, and streams what it sent, then the
/// error it returned (unless the query stopped first). At most `limit` rows are sent.
#[cfg(target_family = "wasm")]
#[expect(clippy::unnecessary_wraps, reason = "the native one's signature")]
pub(crate) fn spawn_producer(
    _name: &'static str,
    heap: &Arc<Heap>,
    schema: SchemaRef,
    limit: Option<usize>,
    run: impl FnOnce(&Sender) -> Result<()> + Send + 'static,
) -> Result<SendableRecordBatchStream> {
    use futures::StreamExt as _;
    let sender = Sender {
        out: Arc::default(),
        stop: Arc::new(AtomicBool::new(false)),
        left: Arc::new(std::sync::atomic::AtomicUsize::new(
            limit.unwrap_or(usize::MAX),
        )),
        heap: Arc::clone(heap),
    };
    let batches = futures::stream::once(async move {
        sender.heap.producers.fetch_add(1, Ordering::Relaxed);
        let result = run(&sender);
        sender.heap.producers.fetch_sub(1, Ordering::Relaxed);
        let made = sender
            .out
            .lock()
            .map_or_else(|_| Vec::new(), |mut v| std::mem::take(&mut *v));
        let mut items: Vec<Result<RecordBatch>> = made.into_iter().map(Ok).collect();
        if let Err(e) = result
            && !sender.stopped()
        {
            items.push(Err(e));
        }
        futures::stream::iter(items)
    })
    .flatten();
    Ok(Box::pin(RecordBatchStreamAdapter::new(schema, batches)))
}

//! The scans: [`ObjectsExec`] (rows are objects) and [`RefsExec`] (rows are references), leaf
//! `ExecutionPlan`s over the mapped arrays.
//!
//! Partitions are contiguous id (or edge, or list position) ranges, one per physical core, so
//! each partition streams in ascending order. A batch is built in one go: stored columns are
//! Arrow buffers pointing into the mapping ([`Column::buffer`]) when the batch's rows are a
//! contiguous id range; computed columns (class, address, shallow size, counts, flags) and the
//! rows of filtered or listed batches are gathered into new buffers, one batch at a time.
//!
//! The streams consume Tokio's cooperative budget for every batch, so a dropped query stops at
//! the next batch instead of when a CPU-bound operator finishes.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use datafusion::arrow::array::{
    ArrayRef, BooleanArray, PrimitiveArray, RecordBatch, RecordBatchOptions, UInt32Array,
    UInt64Array,
};
use datafusion::arrow::buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use datafusion::arrow::datatypes::{SchemaRef, UInt32Type, UInt64Type};
use datafusion::common::stats::Precision;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::common::{Result, ScalarValue, Statistics};
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;
use datafusion::physical_expr::expressions::{
    BinaryExpr, Column as ColumnExpr, InListExpr, Literal,
};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr, PhysicalSortExpr};
use datafusion::physical_expr_common::physical_expr::snapshot_physical_expr;
use datafusion::physical_plan::coop::cooperative;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType, SchedulingType};
use datafusion::physical_plan::filter_pushdown::{
    ChildPushdownResult, FilterPushdownPhase, FilterPushdownPropagation, PushedDown,
};
use datafusion::physical_plan::statistics::StatisticsArgs;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    ReplaceChildrenOptions, SendableRecordBatchStream,
};
use verne_graph::{NONE, VIRTUAL_ROOT};

use crate::heap::Heap;

/// Batches of an iterator as a stream that gives its thread back every few milliseconds.
///
/// DataFusion's cooperative scheduling yields after 128 batches, which is seconds when the
/// operators above do much per batch; a query is only aborted (a timeout, a dropped stream)
/// when its task yields. So the scans yield themselves: at a poll that comes more than
/// [`Yielding::SLICE`] after the last yield, they return `Pending` once (waking the task
/// right away), which makes every operator above them return too.
struct Yielding<I> {
    it: I,
    since: std::time::Instant,
}

impl<I> Yielding<I> {
    const SLICE: std::time::Duration = std::time::Duration::from_millis(5);

    fn new(it: I) -> Self {
        Self {
            it,
            since: std::time::Instant::now(),
        }
    }
}

impl<I: Iterator + Unpin> futures::Stream for Yielding<I> {
    type Item = I::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<I::Item>> {
        let now = std::time::Instant::now();
        if now.duration_since(self.since) > Self::SLICE {
            self.since = now;
            cx.waker().wake_by_ref();
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(self.it.next())
    }
}

/// Lists longer than this are not taken from a join's dynamic filter (the id range is).
const MAX_RUNTIME_LIST: usize = 1 << 16;

/// A column of the object tables, in schema order after `Ord`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjCol {
    Ord,
    Id,
    Address,
    ClassId,
    Shallow,
    OutboundRefs,
    Reachable,
    Retained,
    RetainedObjects,
    Dominator,
    DomPos,
    InboundRefs,
}

/// `OBJECT_COLUMNS` in order.
pub(crate) const OBJ_COLS: [ObjCol; 11] = [
    ObjCol::Id,
    ObjCol::Address,
    ObjCol::ClassId,
    ObjCol::Shallow,
    ObjCol::OutboundRefs,
    ObjCol::Reachable,
    ObjCol::Retained,
    ObjCol::RetainedObjects,
    ObjCol::Dominator,
    ObjCol::DomPos,
    ObjCol::InboundRefs,
];

impl ObjCol {
    pub(crate) fn needs_full(self) -> bool {
        matches!(
            self,
            Self::Reachable
                | Self::Retained
                | Self::RetainedObjects
                | Self::Dominator
                | Self::DomPos
                | Self::InboundRefs
        )
    }
}

/// Which classes an object scan keeps.
#[derive(Debug, Clone)]
pub(crate) enum ClassFilter {
    All,
    One(u32),
    /// Indexed by class id.
    Set(Arc<Vec<bool>>),
}

impl ClassFilter {
    fn keeps(&self, class: u32) -> bool {
        match self {
            Self::All => true,
            Self::One(c) => *c == class,
            Self::Set(s) => s.get(class as usize).copied().unwrap_or(false),
        }
    }
}

/// The ids an object scan visits.
#[derive(Debug, Clone)]
pub(crate) enum IdSource {
    /// Ids `[lo, hi)`.
    Range { lo: u32, hi: u32 },
    /// Positions `[a, b)` of `dom.order` (a retained set): ids stay in the mapping.
    DomOrder { a: usize, b: usize },
    /// An explicit list, in the order given (the `ord` column numbers it).
    List(Arc<[u32]>),
}

impl IdSource {
    fn len(&self) -> usize {
        match self {
            Self::Range { lo, hi } => (hi - lo) as usize,
            Self::DomOrder { a, b } => b - a,
            Self::List(l) => l.len(),
        }
    }
}

/// Scan settings from the session.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScanOptions {
    pub(crate) batch_size: usize,
    pub(crate) partitions: usize,
}

/// A scan over objects.
#[derive(Debug, Clone)]
pub(crate) struct ObjectsExec {
    heap: Arc<Heap>,
    /// The table name (for `EXPLAIN`).
    table: &'static str,
    cols: Vec<ObjCol>,
    source: IdSource,
    classes: ClassFilter,
    reachable_only: bool,
    limit: Option<usize>,
    opts: ScanOptions,
    schema: SchemaRef,
    props: Arc<PlanProperties>,
    /// Filters pushed into the physical plan (a hash join's dynamic filter on `id`): used to
    /// narrow the ids at the first poll; the parent still applies them.
    runtime_filters: Vec<Arc<dyn PhysicalExpr>>,
}

fn props(schema: &SchemaRef, partitions: usize, sorted_col: Option<usize>) -> Arc<PlanProperties> {
    let eq = match sorted_col {
        Some(i) => EquivalenceProperties::new_with_orderings(
            Arc::clone(schema),
            [[PhysicalSortExpr::new_default(Arc::new(ColumnExpr::new(
                schema.field(i).name(),
                i,
            )))]],
        ),
        None => EquivalenceProperties::new(Arc::clone(schema)),
    };
    Arc::new(
        PlanProperties::new(
            eq,
            Partitioning::UnknownPartitioning(partitions),
            EmissionType::Incremental,
            Boundedness::Bounded,
        )
        .with_scheduling_type(SchedulingType::Cooperative),
    )
}

/// `n` split into at most `parts` near-equal chunks: chunk `p` of them.
fn chunk(n: usize, parts: usize, p: usize) -> (usize, usize) {
    let per = n.div_ceil(parts.max(1)).max(1);
    let a = (p * per).min(n);
    (a, (a + per).min(n))
}

impl ObjectsExec {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        heap: Arc<Heap>,
        table: &'static str,
        cols: Vec<ObjCol>,
        source: IdSource,
        classes: ClassFilter,
        reachable_only: bool,
        limit: Option<usize>,
        mut opts: ScanOptions,
        schema: SchemaRef,
    ) -> Self {
        let rows = source.len();
        let filtered = reachable_only || !matches!(classes, ClassFilter::All);
        opts.partitions = opts
            .partitions
            .clamp(1, rows.div_ceil(opts.batch_size.max(1)).max(1));
        if limit.is_some_and(|l| l <= opts.batch_size) && !filtered {
            opts.partitions = 1;
        }
        // Ids ascend within each partition of a range: say so when `id` is projected.
        let sorted = match source {
            IdSource::Range { .. } => cols.iter().position(|c| *c == ObjCol::Id),
            _ => cols.iter().position(|c| *c == ObjCol::Ord),
        };
        let props = props(&schema, opts.partitions, sorted);
        Self {
            heap,
            table,
            cols,
            source,
            classes,
            reachable_only,
            limit,
            opts,
            schema,
            props,
            runtime_filters: Vec::new(),
        }
    }

    fn estimated_rows(&self) -> Precision<usize> {
        let h = &self.heap;
        let n = self.source.len();
        let rows = match (&self.source, &self.classes) {
            (IdSource::Range { lo, hi }, filter) => {
                let whole = *lo == 0 && *hi == h.objects;
                let frac = |part: u64| {
                    #[allow(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss
                    )]
                    let r = (n as f64 * part as f64 / f64::from(h.objects.max(1))).ceil() as usize;
                    r
                };
                let count = |class: u32| -> u64 {
                    if self.reachable_only {
                        h.class_histogram_reachable(class).map_or(0, |c| c[0])
                    } else {
                        h.class_histogram(class)[0]
                    }
                };
                let total = match filter {
                    ClassFilter::All if self.reachable_only => {
                        h.reachable.unwrap_or(u64::from(h.objects))
                    }
                    ClassFilter::All => u64::from(h.objects),
                    ClassFilter::One(c) => count(*c),
                    ClassFilter::Set(s) => (0u32..)
                        .zip(s.iter())
                        .filter(|(_, k)| **k)
                        .map(|(c, _)| count(c))
                        .sum(),
                };
                if whole {
                    Precision::Exact(usize::try_from(total).unwrap_or(usize::MAX))
                } else if matches!(filter, ClassFilter::All) && !self.reachable_only {
                    Precision::Exact(n)
                } else {
                    Precision::Inexact(frac(total))
                }
            }
            (_, ClassFilter::All) => Precision::Exact(n),
            _ => Precision::Inexact(n),
        };
        match self.limit {
            Some(l) => rows.min(&Precision::Exact(l)),
            None => rows,
        }
    }
}

impl DisplayAs for ObjectsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectsScan: table={}, cols={:?}", self.table, self.cols)?;
        match &self.source {
            IdSource::Range { lo, hi } => write!(f, ", id=[{lo}, {hi})")?,
            IdSource::DomOrder { a, b } => write!(f, ", dom_order=[{a}, {b})")?,
            IdSource::List(l) => write!(f, ", ids={} listed", l.len())?,
        }
        match &self.classes {
            ClassFilter::All => {}
            ClassFilter::One(c) => write!(f, ", class_id={c}")?,
            ClassFilter::Set(s) => write!(f, ", classes={}", s.iter().filter(|k| **k).count())?,
        }
        if self.reachable_only {
            f.write_str(", reachable only")?;
        }
        write!(
            f,
            ", limit={:?}, partitions={}",
            self.limit, self.opts.partitions
        )?;
        if !self.runtime_filters.is_empty() {
            write!(f, ", runtime_filters={}", self.runtime_filters.len())?;
        }
        Ok(())
    }
}

impl ExecutionPlan for ObjectsExec {
    fn name(&self) -> &'static str {
        "ObjectsExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.props
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }

    /// Must visit `runtime_filters`: a hash join only fills its dynamic filter if a consumer
    /// in the probe subtree holds it.
    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        for e in &self.runtime_filters {
            if f(e)? == TreeNodeRecursion::Stop {
                return Ok(TreeNodeRecursion::Stop);
            }
        }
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

    fn handle_child_pushdown_result(
        &self,
        _phase: FilterPushdownPhase,
        child: ChildPushdownResult,
        _config: &ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        let filters: Vec<_> = child.parent_filters.into_iter().map(|f| f.filter).collect();
        let pushed = vec![PushedDown::No; filters.len()];
        let id_col = self.cols.iter().position(|c| *c == ObjCol::Id);
        if filters.is_empty() || id_col.is_none() || !matches!(self.source, IdSource::Range { .. })
        {
            return Ok(FilterPushdownPropagation {
                filters: pushed,
                updated_node: None,
            });
        }
        let mut s = self.clone();
        s.runtime_filters.extend(filters);
        Ok(FilterPushdownPropagation {
            filters: pushed,
            updated_node: Some(Arc::new(s)),
        })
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
        args: &StatisticsArgs,
    ) -> Result<Arc<Statistics>> {
        let mut s = Statistics::new_unknown(&self.schema);
        s.num_rows = self.estimated_rows();
        if args.partition().is_some() {
            s.num_rows = s.num_rows.to_inexact();
        }
        Ok(Arc::new(s))
    }

    fn execute(
        &self,
        partition: usize,
        _ctx: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let (a, b) = chunk(self.source.len(), self.opts.partitions, partition);
        let it = ObjectBatches {
            exec: self.clone(),
            cursor: a,
            end: b,
            left: self.limit.unwrap_or(usize::MAX),
            source: self.source.clone(),
            narrowed: self.runtime_filters.is_empty(),
        };
        let stream = RecordBatchStreamAdapter::new(Arc::clone(&self.schema), Yielding::new(it));
        Ok(Box::pin(cooperative(stream)))
    }
}

/// One partition of an [`ObjectsExec`]: positions `[cursor, end)` of its source.
struct ObjectBatches {
    exec: ObjectsExec,
    cursor: usize,
    end: usize,
    left: usize,
    /// The source, narrowed by the runtime filters once they are final.
    source: IdSource,
    narrowed: bool,
}

/// Ids of one batch.
#[derive(Clone, Copy)]
enum Ids<'a> {
    /// `[a, b)`, every id kept.
    Range(u32, u32),
    /// Positions `[a, b)` of `dom.order`, every one kept.
    Dom(usize, usize),
    /// Gathered ids, with their list positions.
    Picked(&'a [u32], &'a [u64]),
}

impl ObjectBatches {
    /// Applies the (final) runtime filters to the ids this partition has left.
    fn narrow(&mut self) {
        self.narrowed = true;
        let Some(id_col) = self.exec.cols.iter().position(|c| *c == ObjCol::Id) else {
            return;
        };
        let IdSource::Range { lo, hi } = self.source else {
            return;
        };
        let (mut lo, mut hi) = (i128::from(lo), i128::from(hi));
        let mut list: Option<Vec<u32>> = None;
        for f in &self.exec.runtime_filters {
            if let Ok(snap) = snapshot_physical_expr(Arc::clone(f)) {
                narrow(&snap, id_col, &mut lo, &mut hi, &mut list);
            }
        }
        let c = |v: i128| u32::try_from(v.clamp(0, i128::from(u32::MAX))).unwrap_or(0);
        let (lo, hi) = (c(lo), c(hi).max(c(lo)));
        // Positions of this partition, as ids.
        let (pa, pb) = match self.source {
            IdSource::Range { lo: base, .. } => (
                base + u32::try_from(self.cursor).unwrap_or(u32::MAX),
                base + u32::try_from(self.end).unwrap_or(u32::MAX),
            ),
            _ => return,
        };
        let (a, b) = (pa.max(lo), pb.min(hi).max(pa.max(lo)));
        match list {
            Some(mut l) => {
                l.retain(|&x| x >= a && x < b);
                l.sort_unstable();
                l.dedup();
                self.cursor = 0;
                self.end = l.len();
                self.source = IdSource::List(l.into());
            }
            None => {
                self.source = IdSource::Range { lo: a, hi: b };
                self.cursor = 0;
                self.end = (b - a) as usize;
            }
        }
    }

    /// Whether every runtime filter has its final value. A join's build side need not be
    /// done when the probe side's scan starts: a repartition above the scan pulls batches
    /// right away. So the scan checks before every batch, and narrows what is left once the
    /// filters are final.
    fn filters_final(&self) -> bool {
        self.exec.runtime_filters.iter().all(|f| {
            f.downcast_ref::<DynamicFilterPhysicalExpr>()
                .is_none_or(DynamicFilterPhysicalExpr::is_complete)
        })
    }

    fn next_batch(&mut self) -> Option<Result<RecordBatch>> {
        if !self.narrowed && self.filters_final() {
            self.narrow();
        }
        let exec = &self.exec;
        let h = &*exec.heap;
        let want = exec.opts.batch_size.min(self.left).max(1);
        let filtered = exec.reachable_only || !matches!(exec.classes, ClassFilter::All);
        let dom_pos = h.full.as_ref().map(|f| f.dom_pos.as_slice());
        let keep = |id: u32| -> bool {
            if exec.reachable_only
                && !dom_pos.is_some_and(|p| p.get(id as usize).is_some_and(|&x| x != NONE))
            {
                return false;
            }
            match exec.classes {
                ClassFilter::All => true,
                ref c => c.keeps(h.class_of(id)),
            }
        };
        let mut picked: Vec<u32> = Vec::new();
        let mut ords: Vec<u64> = Vec::new();
        loop {
            if self.cursor >= self.end || self.left == 0 {
                return None;
            }
            let a = self.cursor;
            match &self.source {
                IdSource::Range { lo, .. } if !filtered => {
                    let b = (a + want).min(self.end);
                    self.cursor = b;
                    let (x, y) = (*lo + a as u32, *lo + b as u32);
                    return Some(exec.batch(Ids::Range(x, y), &mut self.left));
                }
                IdSource::Range { lo, .. } => {
                    // Scan until a batch worth of matches, or at most 8 batches of ids.
                    let b = (a + want * 8).min(self.end);
                    let mut i = a;
                    while i < b && picked.len() < want {
                        let id = *lo + i as u32;
                        if keep(id) {
                            picked.push(id);
                            ords.push(i as u64);
                        }
                        i += 1;
                    }
                    self.cursor = i;
                    // A run with every id kept stays zero-copy.
                    if picked.len() == i - a {
                        let (x, y) = (*lo + a as u32, *lo + i as u32);
                        return Some(exec.batch(Ids::Range(x, y), &mut self.left));
                    }
                    if !picked.is_empty() {
                        return Some(exec.batch(Ids::Picked(&picked, &ords), &mut self.left));
                    }
                }
                IdSource::DomOrder { a: base, .. } if !filtered => {
                    let b = (a + want).min(self.end);
                    self.cursor = b;
                    return Some(exec.batch(Ids::Dom(base + a, base + b), &mut self.left));
                }
                IdSource::DomOrder { a: base, .. } => {
                    let order = h
                        .full
                        .as_ref()
                        .map(|f| f.dom_order.as_slice())
                        .unwrap_or_default();
                    let b = (a + want).min(self.end);
                    for i in a..b {
                        if let Some(&id) = order.get(base + i) {
                            if keep(id) {
                                picked.push(id);
                                ords.push(i as u64);
                            }
                        }
                    }
                    self.cursor = b;
                    if !picked.is_empty() {
                        return Some(exec.batch(Ids::Picked(&picked, &ords), &mut self.left));
                    }
                }
                IdSource::List(list) => {
                    let b = (a + want).min(self.end);
                    for (i, &id) in list.iter().enumerate().take(b).skip(a) {
                        if id < h.objects && keep(id) {
                            picked.push(id);
                            ords.push(i as u64);
                        }
                    }
                    self.cursor = b;
                    if !picked.is_empty() {
                        return Some(exec.batch(Ids::Picked(&picked, &ords), &mut self.left));
                    }
                }
            }
        }
    }
}

impl Iterator for ObjectBatches {
    type Item = Result<RecordBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch()
    }
}

/// Narrows `[lo, hi)` with the conjuncts `col >= x`, `col <= x`, `col > x`, `col < x`,
/// `col = x`, and takes `col IN (literals)` as a list.
fn narrow(
    e: &Arc<dyn PhysicalExpr>,
    col: usize,
    lo: &mut i128,
    hi: &mut i128,
    list: &mut Option<Vec<u32>>,
) {
    let is_col = |x: &Arc<dyn PhysicalExpr>| {
        x.downcast_ref::<ColumnExpr>()
            .is_some_and(|c| c.index() == col)
    };
    if let Some(l) = e.downcast_ref::<InListExpr>() {
        if !l.negated() && is_col(l.expr()) && l.len() <= MAX_RUNTIME_LIST {
            let values: Option<Vec<u32>> = l
                .list()
                .iter()
                .map(|v| lit_u64(v).and_then(|x| u32::try_from(x).ok()))
                .collect();
            if let Some(v) = values {
                *list = Some(match list.take() {
                    None => v,
                    Some(prev) => prev.into_iter().filter(|x| v.contains(x)).collect(),
                });
            }
        }
        return;
    }
    let Some(b) = e.downcast_ref::<BinaryExpr>() else {
        return;
    };
    if *b.op() == Operator::And {
        narrow(b.left(), col, lo, hi, list);
        narrow(b.right(), col, lo, hi, list);
        return;
    }
    let (op, v) = if is_col(b.left()) {
        (*b.op(), lit_u64(b.right()))
    } else if is_col(b.right()) {
        (b.op().swap().unwrap_or(Operator::Or), lit_u64(b.left()))
    } else {
        return;
    };
    let Some(v) = v.map(i128::from) else {
        return;
    };
    match op {
        Operator::GtEq => *lo = (*lo).max(v),
        Operator::Gt => *lo = (*lo).max(v + 1),
        Operator::LtEq => *hi = (*hi).min(v + 1),
        Operator::Lt => *hi = (*hi).min(v),
        Operator::Eq => {
            *lo = (*lo).max(v);
            *hi = (*hi).min(v + 1);
        }
        _ => {}
    }
}

fn lit_u64(e: &Arc<dyn PhysicalExpr>) -> Option<u64> {
    let v = e
        .downcast_ref::<Literal>()?
        .value()
        .cast_to(&datafusion::arrow::datatypes::DataType::UInt64)
        .ok()?;
    match v {
        ScalarValue::UInt64(Some(x)) => Some(x),
        _ => None,
    }
}

fn u32_array(values: Vec<u32>) -> ArrayRef {
    Arc::new(UInt32Array::from(values))
}

fn u64_array(values: Vec<u64>) -> ArrayRef {
    Arc::new(UInt64Array::from(values))
}

/// A `UInt32` column with nulls where the stored value is a sentinel (`>= VIRTUAL_ROOT`).
fn nullable_u32(values: ScalarBuffer<u32>) -> ArrayRef {
    let valid: BooleanBuffer = values.iter().map(|&v| v < VIRTUAL_ROOT).collect();
    let nulls = NullBuffer::new(valid);
    let nulls = (nulls.null_count() > 0).then_some(nulls);
    Arc::new(PrimitiveArray::<UInt32Type>::new(values, nulls))
}

impl ObjectsExec {
    /// One batch of `ids`; counts its rows against `left`.
    fn batch(&self, ids: Ids<'_>, left: &mut usize) -> Result<RecordBatch> {
        let h = &*self.heap;
        let ai = h.address_index().ok();
        let tables = h.tables().ok();
        let overflow: &[(u32, u64)] = tables.map_or(&[], |t| &t.shallow_overflow);
        let order = h.full.as_ref().map(|f| &f.dom_order);
        // The ids of a listed batch, borrowed (from the mapping or the picked list).
        let id_slice: &[u32] = match ids {
            Ids::Range(..) => &[],
            Ids::Dom(a, b) => order.map_or(&[][..], |o| o.as_slice().get(a..b).unwrap_or_default()),
            Ids::Picked(p, _) => p,
        };
        let rows = match ids {
            Ids::Range(a, b) => (b - a) as usize,
            Ids::Dom(a, b) => b - a,
            Ids::Picked(p, _) => p.len(),
        };
        let each = |f: &dyn Fn(u32) -> u64| -> Vec<u64> {
            match ids {
                Ids::Range(a, b) => (a..b).map(f).collect(),
                _ => id_slice.iter().map(|&i| f(i)).collect(),
            }
        };
        let each32 = |f: &dyn Fn(u32) -> u32| -> Vec<u32> {
            match ids {
                Ids::Range(a, b) => (a..b).map(f).collect(),
                _ => id_slice.iter().map(|&i| f(i)).collect(),
            }
        };
        let out = h.outbound_offsets();
        let inb = h.inbound_offsets();
        let full = h.full.as_ref();
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.cols.len());
        for c in &self.cols {
            let a: ArrayRef = match c {
                ObjCol::Ord => match ids {
                    Ids::Picked(_, ords) => u64_array(ords.to_vec()),
                    Ids::Dom(a, b) => {
                        let base = match self.source {
                            IdSource::DomOrder { a, .. } => a,
                            _ => 0,
                        };
                        Arc::new(UInt64Array::from_iter_values(
                            (a - base) as u64..(b - base) as u64,
                        ))
                    }
                    Ids::Range(a, b) => {
                        Arc::new(UInt64Array::from_iter_values(u64::from(a)..u64::from(b)))
                    }
                },
                ObjCol::Id => match ids {
                    Ids::Range(a, b) => Arc::new(UInt32Array::from_iter_values(a..b)),
                    Ids::Dom(a, b) => match order {
                        Some(o) => {
                            Arc::new(PrimitiveArray::<UInt32Type>::new(o.buffer(a, b), None))
                        }
                        None => u32_array(Vec::new()),
                    },
                    Ids::Picked(p, _) => u32_array(p.to_vec()),
                },
                ObjCol::Address => u64_array(each(&|i| {
                    ai.as_ref().and_then(|x| x.address(i)).unwrap_or(0)
                })),
                ObjCol::ClassId => u32_array(each32(&|i| h.class_of(i))),
                ObjCol::Shallow => u64_array(each(&|i| h.shallow_of(i, overflow))),
                ObjCol::OutboundRefs => u64_array(each(&|i| {
                    let i = (i as usize).min(out.num_nodes());
                    out.start((i + 1).min(out.num_nodes())) - out.start(i)
                })),
                ObjCol::InboundRefs => match inb {
                    Some(inb) => u64_array(each(&|i| {
                        let i = (i as usize).min(inb.num_nodes());
                        inb.start((i + 1).min(inb.num_nodes())) - inb.start(i)
                    })),
                    None => u64_array(vec![0; rows]),
                },
                ObjCol::Reachable => {
                    let pos = full.map(|f| f.dom_pos.as_slice()).unwrap_or_default();
                    let v: BooleanArray = match ids {
                        Ids::Range(a, b) => pos
                            .get(a as usize..b as usize)
                            .unwrap_or_default()
                            .iter()
                            .map(|&p| Some(p != NONE))
                            .collect(),
                        _ => id_slice
                            .iter()
                            .map(|&i| Some(pos.get(i as usize).is_some_and(|&p| p != NONE)))
                            .collect(),
                    };
                    Arc::new(v)
                }
                ObjCol::Retained => match (ids, full) {
                    (Ids::Range(a, b), Some(f)) => Arc::new(PrimitiveArray::<UInt64Type>::new(
                        f.retained.buffer(a as usize, b as usize),
                        None,
                    )),
                    (_, Some(f)) => {
                        let r = f.retained.as_slice();
                        u64_array(each(&|i| r.get(i as usize).copied().unwrap_or(0)))
                    }
                    (_, None) => u64_array(vec![0; rows]),
                },
                ObjCol::RetainedObjects | ObjCol::Dominator | ObjCol::DomPos => {
                    let Some(f) = full else {
                        arrays.push(u32_array(vec![0; rows]));
                        continue;
                    };
                    let column = match c {
                        ObjCol::RetainedObjects => &f.subtree,
                        ObjCol::Dominator => &f.idom,
                        _ => &f.dom_pos,
                    };
                    let values = match ids {
                        Ids::Range(a, b) => column.buffer(a as usize, b as usize),
                        _ => {
                            let s = column.as_slice();
                            ScalarBuffer::from(each32(&|i| {
                                s.get(i as usize).copied().unwrap_or(NONE)
                            }))
                        }
                    };
                    if *c == ObjCol::RetainedObjects {
                        Arc::new(PrimitiveArray::<UInt32Type>::new(values, None))
                    } else {
                        nullable_u32(values)
                    }
                }
            };
            arrays.push(a);
        }
        *left = left.saturating_sub(rows);
        h.batches.fetch_add(1, Ordering::Relaxed);
        let opts = RecordBatchOptions::new().with_row_count(Some(rows));
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            arrays,
            &opts,
        )?)
    }
}

/// How a refs scan finds its rows.
#[derive(Debug, Clone)]
pub(crate) enum RefSource {
    /// Outbound references of sources `[lo, hi)`.
    Sources { lo: u32, hi: u32 },
    /// Outbound references of these sources (ascending).
    SourceList(Arc<[u32]>),
    /// Inbound references of these targets (ascending; full stage): reachable sources only.
    Targets(Arc<[u32]>),
}

/// A scan over references.
#[derive(Debug, Clone)]
pub(crate) struct RefsExec {
    heap: Arc<Heap>,
    table: &'static str,
    /// 0 = `src_id`, 1 = `dst_id`.
    cols: Vec<usize>,
    source: RefSource,
    reachable_only: bool,
    limit: Option<usize>,
    opts: ScanOptions,
    schema: SchemaRef,
    props: Arc<PlanProperties>,
}

impl RefsExec {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        heap: Arc<Heap>,
        table: &'static str,
        cols: Vec<usize>,
        source: RefSource,
        reachable_only: bool,
        limit: Option<usize>,
        mut opts: ScanOptions,
        schema: SchemaRef,
    ) -> Self {
        let units = match &source {
            RefSource::Sources { lo, hi } => {
                let (a, b) = heap.out_edge_range(*lo, *hi);
                usize::try_from(b - a).unwrap_or(usize::MAX)
            }
            RefSource::SourceList(l) | RefSource::Targets(l) => l.len(),
        };
        opts.partitions = opts
            .partitions
            .clamp(1, units.div_ceil(opts.batch_size.max(1)).max(1));
        if limit.is_some_and(|l| l <= opts.batch_size) && !reachable_only {
            opts.partitions = 1;
        }
        let sorted = match source {
            RefSource::Targets(_) => cols.iter().position(|c| *c == 1),
            _ => cols.iter().position(|c| *c == 0),
        };
        let props = props(&schema, opts.partitions, sorted);
        Self {
            heap,
            table,
            cols,
            source,
            reachable_only,
            limit,
            opts,
            schema,
            props,
        }
    }

    /// Partition `p`'s share of the source: an edge range for `Sources`, list positions for
    /// the lists.
    fn share(&self, p: usize) -> (u64, u64) {
        match &self.source {
            RefSource::Sources { lo, hi } => {
                let (a, b) = self.heap.out_edge_range(*lo, *hi);
                let n = usize::try_from(b - a).unwrap_or(usize::MAX);
                let (x, y) = chunk(n, self.opts.partitions, p);
                (a + x as u64, a + y as u64)
            }
            RefSource::SourceList(l) | RefSource::Targets(l) => {
                let (x, y) = chunk(l.len(), self.opts.partitions, p);
                (x as u64, y as u64)
            }
        }
    }

    fn estimated_rows(&self) -> Precision<usize> {
        let h = &self.heap;
        let rows: u64 = match &self.source {
            RefSource::Sources { lo, hi } => {
                let (a, b) = h.out_edge_range(*lo, *hi);
                b - a
            }
            RefSource::SourceList(l) => l.iter().map(|&s| h.outbound_of(s).len() as u64).sum(),
            RefSource::Targets(l) => l.iter().map(|&t| h.inbound_of(t).len() as u64).sum(),
        };
        let rows = usize::try_from(rows).unwrap_or(usize::MAX);
        let rows = if self.reachable_only && !matches!(self.source, RefSource::Targets(_)) {
            Precision::Inexact(rows)
        } else {
            Precision::Exact(rows)
        };
        match self.limit {
            Some(l) => rows.min(&Precision::Exact(l)),
            None => rows,
        }
    }
}

impl DisplayAs for RefsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self
            .cols
            .iter()
            .map(|&c| if c == 0 { "src_id" } else { "dst_id" })
            .collect();
        write!(f, "RefsScan: table={}, cols={names:?}", self.table)?;
        match &self.source {
            RefSource::Sources { lo, hi } => write!(f, ", src_id=[{lo}, {hi})")?,
            RefSource::SourceList(l) => write!(f, ", src_ids={} listed", l.len())?,
            RefSource::Targets(l) => write!(f, ", dst_ids={} listed (inbound)", l.len())?,
        }
        if self.reachable_only {
            f.write_str(", reachable sources only")?;
        }
        write!(
            f,
            ", limit={:?}, partitions={}",
            self.limit, self.opts.partitions
        )
    }
}

impl ExecutionPlan for RefsExec {
    fn name(&self) -> &'static str {
        "RefsExec"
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
        args: &StatisticsArgs,
    ) -> Result<Arc<Statistics>> {
        let mut s = Statistics::new_unknown(&self.schema);
        s.num_rows = self.estimated_rows();
        if args.partition().is_some() {
            s.num_rows = s.num_rows.to_inexact();
        }
        Ok(Arc::new(s))
    }

    fn execute(
        &self,
        partition: usize,
        _ctx: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let (a, b) = self.share(partition);
        let src_cursor = match &self.source {
            RefSource::Sources { lo, hi } => {
                // The first source whose edges include `a`.
                let out = self.heap.outbound_offsets();
                let (mut l, mut r) = (*lo as usize, *hi as usize);
                while l < r {
                    let m = l + (r - l) / 2;
                    if out.start(m + 1) <= a {
                        l = m + 1;
                    } else {
                        r = m;
                    }
                }
                l
            }
            _ => 0,
        };
        let it = RefBatches {
            exec: self.clone(),
            cursor: a,
            end: b,
            src: src_cursor,
            left: self.limit.unwrap_or(usize::MAX),
        };
        let stream = RecordBatchStreamAdapter::new(Arc::clone(&self.schema), Yielding::new(it));
        Ok(Box::pin(cooperative(stream)))
    }
}

/// One partition of a [`RefsExec`].
struct RefBatches {
    exec: RefsExec,
    /// Edge index (`Sources`) or list position.
    cursor: u64,
    end: u64,
    /// `Sources`: the source owning edge `cursor`.
    src: usize,
    left: usize,
}

impl RefBatches {
    fn finish(&mut self, src: ArrayRef, dst: ArrayRef, rows: usize) -> Result<RecordBatch> {
        let arrays: Vec<ArrayRef> = self
            .exec
            .cols
            .iter()
            .map(|&c| {
                if c == 0 {
                    Arc::clone(&src)
                } else {
                    Arc::clone(&dst)
                }
            })
            .collect();
        self.left = self.left.saturating_sub(rows);
        self.exec.heap.batches.fetch_add(1, Ordering::Relaxed);
        let opts = RecordBatchOptions::new().with_row_count(Some(rows));
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.exec.schema),
            arrays,
            &opts,
        )?)
    }

    fn next_batch(&mut self) -> Option<Result<RecordBatch>> {
        let exec = self.exec.clone();
        let h = &*exec.heap;
        let want = exec.opts.batch_size.min(self.left).max(1);
        let dom_pos = h.full.as_ref().map(|f| f.dom_pos.as_slice());
        let reachable =
            |id: u32| dom_pos.is_none_or(|p| p.get(id as usize).is_some_and(|&x| x != NONE));
        loop {
            if self.cursor >= self.end || self.left == 0 {
                return None;
            }
            match &exec.source {
                RefSource::Sources { hi, .. } => {
                    let out = h.outbound_offsets();
                    let a = self.cursor;
                    let b = (a + want as u64).min(self.end);
                    self.cursor = b;
                    let mut srcs: Vec<u32> = Vec::with_capacity((b - a) as usize);
                    let mut u = self.src;
                    let mut all_kept = true;
                    for e in a..b {
                        while u < *hi as usize && out.start(u + 1) <= e {
                            u += 1;
                        }
                        let s = u32::try_from(u).unwrap_or(NONE);
                        all_kept &= !exec.reachable_only || reachable(s);
                        srcs.push(s);
                    }
                    self.src = u;
                    let (ea, eb) = (
                        usize::try_from(a).unwrap_or(usize::MAX),
                        usize::try_from(b).unwrap_or(usize::MAX),
                    );
                    if all_kept {
                        let dst = Arc::new(PrimitiveArray::<UInt32Type>::new(
                            h.graph.out_targets.buffer(ea, eb),
                            None,
                        ));
                        let rows = srcs.len();
                        return Some(self.finish(u32_array(srcs), dst, rows));
                    }
                    // Some sources are unreachable: keep the others' edges (a copy).
                    let targets = h.graph.out_targets.as_slice();
                    let (mut s2, mut d2) = (Vec::new(), Vec::new());
                    for (e, &s) in (ea..eb).zip(&srcs) {
                        if reachable(s) {
                            s2.push(s);
                            d2.push(targets.get(e).copied().unwrap_or(NONE));
                        }
                    }
                    if !s2.is_empty() {
                        let rows = s2.len();
                        return Some(self.finish(u32_array(s2), u32_array(d2), rows));
                    }
                }
                RefSource::SourceList(list) | RefSource::Targets(list) => {
                    let inbound = matches!(exec.source, RefSource::Targets(_));
                    // Whole adjacency lists, up to a batch of rows.
                    let (mut s2, mut d2) = (Vec::new(), Vec::new());
                    while self.cursor < self.end && s2.len() < want {
                        let Some(&x) = usize::try_from(self.cursor).ok().and_then(|i| list.get(i))
                        else {
                            break;
                        };
                        self.cursor += 1;
                        if inbound {
                            for &s in h.inbound_of(x) {
                                s2.push(s);
                                d2.push(x);
                            }
                        } else if !exec.reachable_only || reachable(x) {
                            for &d in h.outbound_of(x) {
                                s2.push(x);
                                d2.push(d);
                            }
                        }
                    }
                    if !s2.is_empty() {
                        let rows = s2.len();
                        return Some(self.finish(u32_array(s2), u32_array(d2), rows));
                    }
                }
            }
        }
    }
}

impl Iterator for RefBatches {
    type Item = Result<RecordBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch()
    }
}

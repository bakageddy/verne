//! `HeapScanExec`: one leaf `ExecutionPlan` for both `objects` and `refs`.
//!
//! Partitions are contiguous id ranges (objects) or contiguous edge ranges
//! (refs), so every core gets an equal share and each partition streams in id
//! order. Each `next()` produces one batch. The stream never returns Pending,
//! so cancellation lands only where a parent operator yields (see the spike
//! report: wrapping it in `coop::make_cooperative` is the recommended fix,
//! not built or measured here).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use datafusion::arrow::array::{ArrayRef, PrimitiveArray, RecordBatch, RecordBatchOptions};
use datafusion::arrow::buffer::{Buffer, ScalarBuffer};
use datafusion::arrow::datatypes::{ArrowPrimitiveType, SchemaRef, UInt32Type, UInt64Type};
use datafusion::common::stats::Precision;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::common::{Result, Statistics};
use datafusion::execution::TaskContext;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
use datafusion::physical_expr_common::physical_expr::snapshot_physical_expr;
use datafusion::physical_plan::filter_pushdown::{
    ChildPushdownResult, FilterPushdownPhase, FilterPushdownPropagation, PushedDown,
};
use datafusion::config::ConfigOptions;
use datafusion::scalar::ScalarValue;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr, PhysicalSortExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::statistics::StatisticsArgs;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties, ReplaceChildrenOptions,
    SendableRecordBatchStream,
};

use crate::heap::Heap;

/// Batches produced by all scans in this process (used to prove cancellation).
pub static BATCHES: AtomicU64 = AtomicU64::new(0);

/// Columns of `objects`, in schema order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjCol {
    Id,
    ClassId,
    Shallow,
    Retained,
    Dominator,
    Subtree,
}
pub const OBJ_COLS: [ObjCol; 6] =
    [ObjCol::Id, ObjCol::ClassId, ObjCol::Shallow, ObjCol::Retained, ObjCol::Dominator, ObjCol::Subtree];

#[derive(Debug, Clone)]
pub enum Kind {
    /// Rows are object ids in `[lo, hi)`, optionally only those with this class.
    Objects { cols: Vec<ObjCol>, class: Option<u32> },
    /// Rows are edges of sources in `[lo, hi)`; `cols` indexes (0 = src_id, 1 = dst_id).
    Refs { cols: Vec<usize> },
}

#[derive(Debug, Clone)]
pub struct Options {
    pub batch_size: usize,
    pub partitions: usize,
    pub buffers: BufferMode,
}

/// How a scan turns `[a, b)` of a column into an Arrow buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferMode {
    /// Copy into a fresh `Vec` (memory accounting is exact, costs a memcpy).
    Copy,
    /// `Buffer::slice` of the whole-column buffer. Zero-copy, but every batch
    /// then *reports* the whole column file as its memory size, which breaks
    /// DataFusion's memory accounting (sorts fail under a memory limit).
    Slice,
    /// Zero-copy: a new `Buffer` per batch pointing into the mapping, owning an
    /// `Arc` of the column. Reports exactly the batch's bytes. The default.
    ZeroCopy,
}

#[derive(Debug, Clone)]
pub struct HeapScanExec {
    heap: Arc<Heap>,
    kind: Kind,
    lo: usize,
    hi: usize,
    limit: Option<usize>,
    opts: Options,
    schema: SchemaRef,
    props: Arc<PlanProperties>,
    /// Filters pushed into the physical plan (e.g. a hash join's dynamic filter
    /// on `id`). Used only to narrow the id range at the first poll; the parent
    /// still applies them (we report `PushedDown::No`).
    runtime_filters: Vec<Arc<dyn PhysicalExpr>>,
}

impl HeapScanExec {
    pub fn new(
        heap: Arc<Heap>,
        kind: Kind,
        (lo, hi): (usize, usize),
        limit: Option<usize>,
        mut opts: Options,
        schema: SchemaRef,
    ) -> Self {
        // Tiny scans do not need many partitions.
        let rows = hi - lo;
        opts.partitions = opts.partitions.clamp(1, rows.div_ceil(opts.batch_size).max(1));
        if limit.is_some_and(|l| l <= opts.batch_size) && !matches!(kind, Kind::Objects { class: Some(_), .. }) {
            opts.partitions = 1;
        }
        // Each partition is in ascending id order: advertise it when `id` / `src_id` is projected.
        let sort_col = match &kind {
            Kind::Objects { cols, .. } => cols.iter().position(|c| *c == ObjCol::Id),
            Kind::Refs { cols } => cols.iter().position(|c| *c == 0),
        };
        let eq = match sort_col {
            Some(i) => EquivalenceProperties::new_with_orderings(
                schema.clone(),
                [[PhysicalSortExpr::new_default(Arc::new(Column::new(schema.field(i).name(), i)))]],
            ),
            None => EquivalenceProperties::new(schema.clone()),
        };
        let props = PlanProperties::new(
            eq,
            Partitioning::UnknownPartitioning(opts.partitions),
            EmissionType::Incremental,
            Boundedness::Bounded,
        );
        HeapScanExec { heap, kind, lo, hi, limit, opts, schema, props: Arc::new(props), runtime_filters: vec![] }
    }

    /// Row-unit range `[a, b)` of partition `p`: ids for objects, edge indexes for refs.
    fn partition_range(&self, p: usize) -> (usize, usize) {
        let (lo, hi) = match self.kind {
            Kind::Objects { .. } => (self.lo, self.hi),
            Kind::Refs { .. } => {
                let off = Heap::u64s(&self.heap.out_off);
                (off[self.lo] as usize, off[self.hi] as usize)
            }
        };
        let per = (hi - lo).div_ceil(self.opts.partitions).max(1);
        let a = (lo + p * per).min(hi);
        (a, (a + per).min(hi))
    }

    fn estimated_rows(&self) -> Precision<usize> {
        let rows = match &self.kind {
            Kind::Objects { class: None, .. } => Precision::Exact(self.hi - self.lo),
            Kind::Objects { class: Some(c), .. } => {
                let frac = self.heap.class_count(*c) as f64 / self.heap.n.max(1) as f64;
                Precision::Inexact(((self.hi - self.lo) as f64 * frac).ceil() as usize)
            }
            Kind::Refs { .. } => {
                let off = Heap::u64s(&self.heap.out_off);
                Precision::Exact((off[self.hi] - off[self.lo]) as usize)
            }
        };
        match self.limit {
            Some(l) => rows.min(&Precision::Exact(l)),
            None => rows,
        }
    }
}

impl DisplayAs for HeapScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.kind {
            Kind::Objects { cols, class } => write!(f, "ObjectsScan: cols={cols:?}, id=[{}, {}), class={class:?}", self.lo, self.hi)?,
            Kind::Refs { cols } => write!(f, "RefsScan: cols={cols:?}, src_id=[{}, {})", self.lo, self.hi)?,
        }
        write!(
            f,
            ", limit={:?}, partitions={}, batch={}, buffers={:?}",
            self.limit, self.opts.partitions, self.opts.batch_size, self.opts.buffers
        )?;
        if !self.runtime_filters.is_empty() {
            write!(f, ", runtime_filters={}", self.runtime_filters.len())?;
        }
        Ok(())
    }
}

impl ExecutionPlan for HeapScanExec {
    fn name(&self) -> &str {
        "HeapScanExec"
    }
    fn properties(&self) -> &Arc<PlanProperties> {
        &self.props
    }
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }
    /// Must visit `runtime_filters`: a hash join only populates its dynamic
    /// filter if it finds a consumer holding it in the probe subtree.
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
    fn with_new_children(self: Arc<Self>, _: Vec<Arc<dyn ExecutionPlan>>) -> Result<Arc<dyn ExecutionPlan>> {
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
        if filters.is_empty() || !matches!(self.kind, Kind::Objects { .. }) {
            return Ok(FilterPushdownPropagation { filters: pushed, updated_node: None });
        }
        let mut s = self.clone();
        s.runtime_filters.extend(filters);
        Ok(FilterPushdownPropagation { filters: pushed, updated_node: Some(Arc::new(s)) })
    }
    fn with_fetch(&self, limit: Option<usize>) -> Option<Arc<dyn ExecutionPlan>> {
        let mut s = self.clone();
        s.limit = limit;
        Some(Arc::new(s))
    }
    fn fetch(&self) -> Option<usize> {
        self.limit
    }
    fn statistics_from_inputs(&self, _: &[Arc<Statistics>], args: &StatisticsArgs) -> Result<Arc<Statistics>> {
        let mut s = Statistics::new_unknown(&self.schema);
        s.num_rows = self.estimated_rows();
        if args.partition().is_some() {
            s.num_rows = s.num_rows.to_inexact();
        }
        Ok(Arc::new(s))
    }
    fn execute(&self, partition: usize, _ctx: Arc<TaskContext>) -> Result<SendableRecordBatchStream> {
        let (a, b) = self.partition_range(partition);
        let it = BatchIter {
            heap: self.heap.clone(),
            kind: self.kind.clone(),
            cursor: a,
            end: b,
            src_cursor: 0,
            left: self.limit.unwrap_or(usize::MAX),
            opts: self.opts.clone(),
            schema: self.schema.clone(),
            runtime_filters: self.runtime_filters.clone(),
            id_col: match &self.kind {
                Kind::Objects { cols, .. } => cols.iter().position(|c| *c == ObjCol::Id),
                Kind::Refs { .. } => None,
            },
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(self.schema.clone(), futures::stream::iter(it))))
    }
}

struct BatchIter {
    heap: Arc<Heap>,
    kind: Kind,
    cursor: usize,
    end: usize,
    /// refs: source id owning edge `cursor` (found lazily by binary search).
    src_cursor: usize,
    left: usize,
    opts: Options,
    schema: SchemaRef,
    /// Taken (and cleared) at the first `next()`, after a join's build side is done.
    runtime_filters: Vec<Arc<dyn PhysicalExpr>>,
    id_col: Option<usize>,
}

fn lit_u64(e: &Arc<dyn PhysicalExpr>) -> Option<u64> {
    let v = e.downcast_ref::<Literal>()?.value().cast_to(&datafusion::arrow::datatypes::DataType::UInt64).ok()?;
    match v {
        ScalarValue::UInt64(Some(x)) => Some(x),
        _ => None,
    }
}

/// Narrow `[lo, hi)` using conjuncts `col >= x`, `col <= x`, `col > x`, `col < x`, `col = x`.
fn narrow(e: &Arc<dyn PhysicalExpr>, col: usize, lo: &mut usize, hi: &mut usize) {
    let Some(b) = e.downcast_ref::<BinaryExpr>() else { return };
    if *b.op() == Operator::And {
        narrow(b.left(), col, lo, hi);
        narrow(b.right(), col, lo, hi);
        return;
    }
    let is_col = |x: &Arc<dyn PhysicalExpr>| x.downcast_ref::<Column>().is_some_and(|c| c.index() == col);
    let (op, v) = if is_col(b.left()) {
        (*b.op(), lit_u64(b.right()))
    } else if is_col(b.right()) {
        (b.op().swap().unwrap_or(Operator::Or), lit_u64(b.left()))
    } else {
        return;
    };
    let Some(v) = v.map(|v| v.min(usize::MAX as u64 / 2) as usize) else { return };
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

/// Elements `[a, b)` of a u32/u64 column as an Arrow array (see [`BufferMode`]).
fn slice<T: ArrowPrimitiveType>(buf: &Buffer, a: usize, b: usize, mode: BufferMode) -> ArrayRef {
    let sb = match mode {
        BufferMode::Slice => ScalarBuffer::<T::Native>::new(buf.clone(), a, b - a),
        BufferMode::Copy => ScalarBuffer::from(ScalarBuffer::<T::Native>::new(buf.clone(), a, b - a).to_vec()),
        BufferMode::ZeroCopy => {
            let size = std::mem::size_of::<T::Native>();
            assert!(b * size <= buf.len());
            // SAFETY: the range is inside `buf` (checked above); `owner` keeps
            // `buf`'s allocation (the mapping or Vec) alive as long as this buffer.
            let sub = unsafe {
                let ptr = std::ptr::NonNull::new_unchecked(buf.as_ptr().add(a * size) as *mut u8);
                Buffer::from_custom_allocation(ptr, (b - a) * size, Arc::new(buf.clone()))
            };
            ScalarBuffer::new(sub, 0, b - a)
        }
    };
    Arc::new(PrimitiveArray::<T>::new(sb, None))
}

fn gather<T: ArrowPrimitiveType>(col: &[T::Native], idx: &[u32]) -> ArrayRef {
    let v: Vec<T::Native> = idx.iter().map(|&i| col[i as usize]).collect();
    Arc::new(PrimitiveArray::<T>::new(ScalarBuffer::from(v), None))
}

impl BatchIter {
    fn objects(&mut self, cols: &[ObjCol], class: Option<u32>) -> Option<RecordBatch> {
        let h = &*self.heap;
        let (col32, col64) = (Heap::u32s, Heap::u64s);
        let (arrays, rows): (Vec<ArrayRef>, usize) = match class {
            None => {
                let a = self.cursor;
                let b = (a + self.opts.batch_size.min(self.left)).min(self.end);
                if a >= b {
                    return None;
                }
                self.cursor = b;
                let copy = self.opts.buffers;
                let arrays = cols.iter()
                    .map(|c| match c {
                        ObjCol::Id => {
                            Arc::new(PrimitiveArray::<UInt32Type>::from_iter_values(a as u32..b as u32)) as ArrayRef
                        }
                        ObjCol::ClassId => slice::<UInt32Type>(&h.class_id, a, b, copy),
                        ObjCol::Shallow => slice::<UInt32Type>(&h.shallow, a, b, copy),
                        ObjCol::Retained => slice::<UInt64Type>(&h.retained, a, b, copy),
                        ObjCol::Dominator => slice::<UInt32Type>(&h.idom, a, b, copy),
                        ObjCol::Subtree => slice::<UInt32Type>(&h.subtree, a, b, copy),
                    })
                    .collect();
                (arrays, b - a)
            }
            Some(cls) => {
                // Scan class ids until a batch worth of matches (or the end).
                let classes = col32(&h.class_id);
                let want = self.opts.batch_size.min(self.left);
                let mut idx = Vec::with_capacity(want.min(4096));
                while self.cursor < self.end && idx.len() < want {
                    if classes[self.cursor] == cls {
                        idx.push(self.cursor as u32);
                    }
                    self.cursor += 1;
                }
                if idx.is_empty() {
                    return None;
                }
                let arrays = cols.iter()
                    .map(|c| match c {
                        ObjCol::Id => Arc::new(PrimitiveArray::<UInt32Type>::from(idx.clone())) as ArrayRef,
                        ObjCol::ClassId => gather::<UInt32Type>(classes, &idx),
                        ObjCol::Shallow => gather::<UInt32Type>(col32(&h.shallow), &idx),
                        ObjCol::Retained => gather::<UInt64Type>(col64(&h.retained), &idx),
                        ObjCol::Dominator => gather::<UInt32Type>(col32(&h.idom), &idx),
                        ObjCol::Subtree => gather::<UInt32Type>(col32(&h.subtree), &idx),
                    })
                    .collect();
                (arrays, idx.len())
            }
        };
        Some(self.finish(arrays, rows))
    }

    fn refs(&mut self, cols: &[usize]) -> Option<RecordBatch> {
        let a = self.cursor;
        let b = (a + self.opts.batch_size.min(self.left)).min(self.end);
        if a >= b {
            return None;
        }
        self.cursor = b;
        let off = Heap::u64s(&self.heap.out_off);
        if self.src_cursor == 0 || off[self.src_cursor + 1] as usize <= a {
            // first source whose edge range contains `a`
            self.src_cursor = off.partition_point(|&o| o as usize <= a) - 1;
        }
        let arrays = cols
            .iter()
            .map(|&c| {
                if c == 1 {
                    return slice::<UInt32Type>(&self.heap.out_edges, a, b, self.opts.buffers);
                }
                let mut src = Vec::with_capacity(b - a);
                let mut u = self.src_cursor;
                for e in a..b {
                    while off[u + 1] as usize <= e {
                        u += 1;
                    }
                    src.push(u as u32);
                }
                Arc::new(PrimitiveArray::<UInt32Type>::from(src)) as ArrayRef
            })
            .collect();
        Some(self.finish(arrays, b - a))
    }

    fn finish(&mut self, arrays: Vec<ArrayRef>, rows: usize) -> RecordBatch {
        self.left -= rows;
        BATCHES.fetch_add(1, Ordering::Relaxed);
        let opts = RecordBatchOptions::new().with_row_count(Some(rows));
        RecordBatch::try_new_with_options(self.schema.clone(), arrays, &opts).expect("schema matches")
    }
}

impl Iterator for BatchIter {
    type Item = Result<RecordBatch>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        if let (Some(col), false) = (self.id_col, self.runtime_filters.is_empty()) {
            for f in std::mem::take(&mut self.runtime_filters) {
                if let Ok(snap) = snapshot_physical_expr(f) {
                    let before = (self.cursor, self.end);
                    narrow(&snap, col, &mut self.cursor, &mut self.end);
                    if std::env::var_os("VERNE_DEBUG").is_some() {
                        eprintln!("runtime filter {snap} : {before:?} -> {:?}", (self.cursor, self.end));
                    }
                }
            }
        }
        let kind = self.kind.clone();
        match &kind {
            Kind::Objects { cols, class } => self.objects(cols, *class),
            Kind::Refs { cols } => self.refs(cols),
        }
        .map(Ok)
    }
}


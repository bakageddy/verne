//! The table providers: `objects` and `all_objects`, `refs` and `all_refs` (scans over the
//! mapped arrays), and the small tables built once per process from the decoded tables.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::Result;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown, TableType};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::empty::EmptyExec;

use crate::error::Error;
use crate::heap::Heap;
use crate::pushdown;
use crate::scan::{
    ClassFilter, IdSource, OBJ_COLS, ObjCol, ObjectsExec, RefSource, RefsExec, ScanOptions,
};
use crate::schema::{self, ColumnDoc};

/// The Arrow schema of `columns` at the heap's stage (full-stage columns only with it).
pub(crate) fn stage_schema(heap: &Heap, columns: &[ColumnDoc], ord: bool) -> SchemaRef {
    let full = heap.full.is_some();
    let kept: Vec<&ColumnDoc> = columns.iter().filter(|c| full || !c.full).collect();
    let fields: Vec<_> = ord
        .then_some(&schema::ORD_COLUMN)
        .into_iter()
        .chain(kept)
        .map(|c| datafusion::arrow::datatypes::Field::new(c.name, c.ty.clone(), c.nullable))
        .collect();
    Arc::new(datafusion::arrow::datatypes::Schema::new(fields))
}

/// The object columns at the heap's stage, in schema order.
pub(crate) fn object_cols(heap: &Heap, ord: bool) -> Vec<ObjCol> {
    let full = heap.full.is_some();
    ord.then_some(ObjCol::Ord)
        .into_iter()
        .chain(OBJ_COLS.iter().copied().filter(|c| full || !c.needs_full()))
        .collect()
}

pub(crate) fn scan_options(state: &dyn Session) -> ScanOptions {
    let cfg = state.config().options();
    ScanOptions {
        batch_size: cfg.execution.batch_size.into(),
        partitions: cfg.execution.target_partitions.into(),
    }
}

fn projected(schema: &SchemaRef, projection: Option<&[usize]>) -> Result<(Vec<usize>, SchemaRef)> {
    let idx: Vec<usize> =
        projection.map_or_else(|| (0..schema.fields().len()).collect(), <[usize]>::to_vec);
    Ok((idx.clone(), Arc::new(schema.project(&idx)?)))
}

/// `objects`, `all_objects`, and the object lists the table functions return.
#[derive(Debug)]
pub(crate) struct ObjectsTable {
    heap: Arc<Heap>,
    name: &'static str,
    /// The ids to visit; `None` is every object (filters on `id` narrow it).
    source: Option<IdSource>,
    classes: ClassFilter,
    reachable_only: bool,
    schema: SchemaRef,
    cols: Vec<ObjCol>,
}

impl ObjectsTable {
    /// `objects` (`all = false`) or `all_objects`.
    pub(crate) fn table(heap: Arc<Heap>, all: bool) -> Self {
        let reachable_only = !all && heap.full.is_some();
        let name = if all { "all_objects" } else { "objects" };
        Self::new(heap, name, None, ClassFilter::All, reachable_only, false)
    }

    /// A function's object list: `ord` first, then the object columns.
    pub(crate) fn list(heap: Arc<Heap>, name: &'static str, source: IdSource) -> Self {
        Self::new(heap, name, Some(source), ClassFilter::All, false, true)
    }

    /// The objects of some classes (`instances_of`), reachable ones with the full stage.
    pub(crate) fn of_classes(heap: Arc<Heap>, classes: ClassFilter) -> Self {
        let reachable_only = heap.full.is_some();
        Self::new(heap, "instances_of", None, classes, reachable_only, false)
    }

    fn new(
        heap: Arc<Heap>,
        name: &'static str,
        source: Option<IdSource>,
        classes: ClassFilter,
        reachable_only: bool,
        ord: bool,
    ) -> Self {
        let schema = stage_schema(&heap, schema::OBJECT_COLUMNS, ord);
        let cols = object_cols(&heap, ord);
        Self {
            heap,
            name,
            source,
            classes,
            reachable_only,
            schema,
            cols,
        }
    }
}

#[async_trait]
impl TableProvider for ObjectsTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> Result<Vec<TableProviderFilterPushDown>> {
        let whole = self.source.is_none();
        Ok(filters
            .iter()
            .map(|f| {
                if whole && pushdown::supported(f, "id", Some("class_id")) {
                    TableProviderFilterPushDown::Exact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (idx, schema) = projected(&self.schema, projection)?;
        let cols: Vec<ObjCol> = idx
            .iter()
            .filter_map(|&i| self.cols.get(i).copied())
            .collect();
        let n = self.heap.objects;
        let (source, classes) = match &self.source {
            Some(s) => (s.clone(), self.classes.clone()),
            None => {
                let p = pushdown::collect(filters, "id", Some("class_id"));
                if p.is_empty() {
                    return Ok(Arc::new(EmptyExec::new(schema)));
                }
                let classes = match (p.eq, &self.classes) {
                    (Some(Some(c)), ClassFilter::All) => ClassFilter::One(c),
                    (Some(Some(c)), ClassFilter::One(x)) if *x != c => {
                        return Ok(Arc::new(EmptyExec::new(schema)));
                    }
                    (Some(Some(c)), ClassFilter::Set(s)) => {
                        if s.get(c as usize).copied().unwrap_or(false) {
                            ClassFilter::One(c)
                        } else {
                            return Ok(Arc::new(EmptyExec::new(schema)));
                        }
                    }
                    (_, other) => other.clone(),
                };
                let source = match p.list {
                    Some(l) => IdSource::List(l.into_iter().filter(|&x| x < n).collect()),
                    None => {
                        let (lo, hi) = p.range.clamp(n);
                        IdSource::Range { lo, hi }
                    }
                };
                (source, classes)
            }
        };
        Ok(Arc::new(ObjectsExec::new(
            Arc::clone(&self.heap),
            self.name,
            cols,
            source,
            classes,
            self.reachable_only,
            limit,
            scan_options(state),
            schema,
        )))
    }
}

/// `refs` and `all_refs`.
#[derive(Debug)]
pub(crate) struct RefsTable {
    heap: Arc<Heap>,
    name: &'static str,
    reachable_only: bool,
    schema: SchemaRef,
}

impl RefsTable {
    pub(crate) fn new(heap: Arc<Heap>, all: bool) -> Self {
        let schema = stage_schema(
            &heap,
            crate::schema::table("refs").map_or(&[], |t| t.columns),
            false,
        );
        Self {
            reachable_only: !all && heap.full.is_some(),
            name: if all { "all_refs" } else { "refs" },
            heap,
            schema,
        }
    }

    /// `dst_id` filters read the inbound graph: only with the full stage, and only in `refs`
    /// (the inbound graph leaves out unreachable sources).
    fn inbound(&self) -> bool {
        self.reachable_only
    }
}

#[async_trait]
impl TableProvider for RefsTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> Result<Vec<TableProviderFilterPushDown>> {
        let by_src = filters
            .iter()
            .any(|f| pushdown::supported(f, "src_id", None));
        Ok(filters
            .iter()
            .map(|f| {
                if pushdown::supported(f, "src_id", None)
                    || !by_src && self.inbound() && pushdown::supported_points(f, "dst_id")
                {
                    TableProviderFilterPushDown::Exact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (cols, schema) = projected(&self.schema, projection)?;
        let n = self.heap.objects;
        let by_src = filters
            .iter()
            .any(|f| pushdown::supported(f, "src_id", None));
        let by_dst = filters
            .iter()
            .any(|f| pushdown::supported_points(f, "dst_id"));
        let source = if by_src || !by_dst || !self.inbound() {
            let p = pushdown::collect(filters, "src_id", None);
            if p.is_empty() {
                return Ok(Arc::new(EmptyExec::new(schema)));
            }
            match p.list {
                Some(l) => RefSource::SourceList(l.into_iter().filter(|&x| x < n).collect()),
                None => {
                    let (lo, hi) = p.range.clamp(n);
                    RefSource::Sources { lo, hi }
                }
            }
        } else {
            let p = pushdown::collect(filters, "dst_id", None);
            if p.is_empty() {
                return Ok(Arc::new(EmptyExec::new(schema)));
            }
            match p.list {
                Some(l) => RefSource::Targets(l.into_iter().filter(|&x| x < n).collect()),
                None => {
                    let (lo, hi) = p.range.clamp(n);
                    RefSource::Targets((lo..hi).collect())
                }
            }
        };
        Ok(Arc::new(RefsExec::new(
            Arc::clone(&self.heap),
            self.name,
            cols,
            source,
            self.reachable_only,
            limit,
            scan_options(state),
            schema,
        )))
    }
}

/// Builds a small table's one batch.
pub(crate) type Builder = fn(&Heap, &SchemaRef) -> std::result::Result<RecordBatch, Error>;

/// A small table, built on first scan and kept (class names, roots, frames: megabytes at
/// most).
pub(crate) struct SmallTable {
    heap: Arc<Heap>,
    name: &'static str,
    schema: SchemaRef,
    build: Builder,
    /// The whole table needs the full stage.
    full: bool,
    batch: OnceLock<RecordBatch>,
}

impl std::fmt::Debug for SmallTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmallTable")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl SmallTable {
    pub(crate) fn new(heap: Arc<Heap>, name: &'static str, build: Builder) -> Self {
        let doc = crate::schema::table(name);
        let full = doc.is_some_and(|t| t.full);
        let schema = stage_schema(&heap, doc.map_or(&[], |t| t.columns), false);
        Self {
            heap,
            name,
            schema,
            build,
            full,
            batch: OnceLock::new(),
        }
    }

    fn batch(&self) -> std::result::Result<&RecordBatch, Error> {
        if let Some(b) = self.batch.get() {
            return Ok(b);
        }
        if self.full && self.heap.full.is_none() {
            return Err(Error::NeedsFull {
                what: format!("table {}", self.name),
            });
        }
        let b = (self.build)(&self.heap, &self.schema)?;
        let _ = self.batch.set(b);
        self.batch.get().ok_or(Error::BadIndex("small table"))
    }
}

#[async_trait]
impl TableProvider for SmallTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let batch = self.batch().map_err(Error::into_datafusion)?.clone();
        let src = MemorySourceConfig::try_new(
            &[vec![batch]],
            Arc::clone(&self.schema),
            projection.map(<[usize]>::to_vec),
        )?
        .with_limit(limit);
        Ok(DataSourceExec::from_data_source(src))
    }
}

//! `objects`, `refs`, `dominated(id)` and `class_name(class_id)`.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::array::{Array, StringBuilder, UInt32Array};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::{Result, ScalarValue, plan_err};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDFImpl, Signature, TableProviderFilterPushDown, TableType,
    Volatility,
};
use datafusion::physical_plan::ExecutionPlan;

use crate::heap::Heap;
use crate::pushdown::{self, Range};
use crate::scan::{BufferMode, HeapScanExec, Kind, OBJ_COLS, Options};

fn objects_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::UInt32, false),
        Field::new("class_id", DataType::UInt32, false),
        Field::new("shallow_size", DataType::UInt32, false),
        Field::new("retained_size", DataType::UInt64, false),
        Field::new("dominator_id", DataType::UInt32, false),
        Field::new("subtree_size", DataType::UInt32, false),
    ]))
}

fn refs_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("src_id", DataType::UInt32, false),
        Field::new("dst_id", DataType::UInt32, false),
    ]))
}

fn projected(schema: &SchemaRef, projection: Option<&[usize]>) -> (Vec<usize>, SchemaRef) {
    let idx: Vec<usize> = projection.map_or_else(|| (0..schema.fields().len()).collect(), <[usize]>::to_vec);
    let s = Arc::new(schema.project(&idx).expect("valid projection"));
    (idx, s)
}

fn scan_options(state: &dyn Session, buffers: BufferMode) -> Options {
    let cfg = state.config().options();
    Options { batch_size: cfg.execution.batch_size.into(), partitions: cfg.execution.target_partitions.into(), buffers }
}

/// `objects`, optionally restricted to a base id range (used by `dominated(id)`).
#[derive(Debug)]
pub struct ObjectsTable {
    heap: Arc<Heap>,
    base: (usize, usize),
    copy: BufferMode,
}

impl ObjectsTable {
    pub fn new(heap: Arc<Heap>, copy: BufferMode) -> Self {
        let n = heap.n;
        ObjectsTable { heap, base: (0, n), copy }
    }
}

#[async_trait]
impl TableProvider for ObjectsTable {
    fn schema(&self) -> SchemaRef {
        objects_schema()
    }
    fn table_type(&self) -> TableType {
        TableType::Base
    }
    fn supports_filters_pushdown(&self, filters: &[&Expr]) -> Result<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|f| {
                if pushdown::supported(f, "id", Some("class_id")) {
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
        let (idx, schema) = projected(&objects_schema(), projection);
        let p = pushdown::collect(filters, "id", Some("class_id"));
        let base = Range { lo: self.base.0 as i128, hi: self.base.1 as i128 };
        let (mut lo, mut hi) = Range { lo: p.range.lo.max(base.lo), hi: p.range.hi.min(base.hi) }.clamp(self.heap.n);
        let class = match p.class {
            None => None,
            Some(Some(c)) => Some(c),
            Some(None) => {
                hi = lo; // impossible class filter: empty scan
                None
            }
        };
        if lo > hi {
            lo = hi;
        }
        let kind = Kind::Objects { cols: idx.iter().map(|&i| OBJ_COLS[i]).collect(), class };
        Ok(Arc::new(HeapScanExec::new(
            self.heap.clone(),
            kind,
            (lo, hi),
            limit,
            scan_options(state, self.copy),
            schema,
        )))
    }
}

/// `refs(src_id, dst_id)` over the outbound CSR. `src_id` filters become a CSR slice.
#[derive(Debug)]
pub struct RefsTable {
    heap: Arc<Heap>,
    copy: BufferMode,
}

impl RefsTable {
    pub fn new(heap: Arc<Heap>, copy: BufferMode) -> Self {
        RefsTable { heap, copy }
    }
}

#[async_trait]
impl TableProvider for RefsTable {
    fn schema(&self) -> SchemaRef {
        refs_schema()
    }
    fn table_type(&self) -> TableType {
        TableType::Base
    }
    fn supports_filters_pushdown(&self, filters: &[&Expr]) -> Result<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|f| {
                if pushdown::supported(f, "src_id", None) {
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
        let (idx, schema) = projected(&refs_schema(), projection);
        let p = pushdown::collect(filters, "src_id", None);
        let range = p.range.clamp(self.heap.n);
        Ok(Arc::new(HeapScanExec::new(
            self.heap.clone(),
            Kind::Refs { cols: idx },
            range,
            limit,
            scan_options(state, self.copy),
            schema,
        )))
    }
}

/// `dominated(id)`: the objects `id` retains, i.e. ids `[id, id + subtree_size(id))`.
#[derive(Debug)]
pub struct Dominated {
    pub heap: Arc<Heap>,
    pub copy: BufferMode,
}

impl TableFunctionImpl for Dominated {
    fn call_with_args(&self, args: TableFunctionArgs) -> Result<Arc<dyn TableProvider>> {
        let id = match args.exprs() {
            [Expr::Literal(v, _)] => match v.cast_to(&DataType::UInt32)? {
                ScalarValue::UInt32(Some(id)) => id,
                _ => return plan_err!("dominated(id): id must be a non-null integer"),
            },
            _ => return plan_err!("dominated(id) takes one integer literal"),
        };
        if id as usize >= self.heap.n {
            return plan_err!("dominated({id}): no such object");
        }
        let lo = id as usize;
        let hi = lo + self.heap.subtree_of(id) as usize;
        Ok(Arc::new(ObjectsTable { heap: self.heap.clone(), base: (lo, hi), copy: self.copy }))
    }
}

/// `class_name(class_id) -> Utf8`, from the in-memory class name table.
#[derive(Debug)]
pub struct ClassName {
    names: Arc<Vec<String>>,
    signature: Signature,
}

impl ClassName {
    pub fn new(names: Arc<Vec<String>>) -> Self {
        ClassName { names, signature: Signature::exact(vec![DataType::UInt32], Volatility::Immutable) }
    }
}
impl PartialEq for ClassName {
    fn eq(&self, o: &Self) -> bool {
        Arc::ptr_eq(&self.names, &o.names)
    }
}
impl Eq for ClassName {}
impl Hash for ClassName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.names) as usize).hash(state)
    }
}

impl ScalarUDFImpl for ClassName {
    fn name(&self) -> &str {
        "class_name"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arr = args.args[0].to_array(args.number_rows)?;
        let ids = arr.as_any().downcast_ref::<UInt32Array>().expect("signature guarantees UInt32");
        let mut b = StringBuilder::with_capacity(ids.len(), ids.len() * 24);
        for i in 0..ids.len() {
            match (ids.is_valid(i)).then(|| self.names.get(ids.value(i) as usize)).flatten() {
                Some(name) => b.append_value(name),
                None => b.append_null(),
            }
        }
        Ok(ColumnarValue::Array(Arc::new(b.finish())))
    }
}

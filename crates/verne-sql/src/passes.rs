//! `strings` and `collections`: the rows of the engine's passes over the dump's records
//! ([`verne_engine::visit_strings`], [`verne_engine::visit_collections`]), streamed.
//!
//! Each engine worker fills a batch of its own (only the columns the query selects: a text is
//! decoded only when `value` is selected) and sends it through the producer's bounded channel
//! ([`crate::stream`]) when it is full; the workers' last, partial batches are sent when the
//! passes end. Arrow buffers are built once: ids and numbers are pushed into `Vec`s that become
//! the buffers, texts are decoded from the dump's bytes straight into the string builder.
//!
//! Memory while a scan runs: what the engine's passes keep (`strings`: 12 bytes per string;
//! `collections`: 40 bytes per collection and 36 per object array they refer to), one batch
//! being filled per engine worker, and the channel's two batches.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use datafusion::arrow::array::{
    ArrayRef, Float64Array, Int64Array, RecordBatch, RecordBatchOptions, StringBuilder,
    UInt32Array, UInt64Array,
};
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::Result;
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{Expr, TableType};
use datafusion::physical_plan::ExecutionPlan;
use verne_engine::{CollectionRow, CollectionScope, StringVisit, StringsIn};

use crate::error::Error;
use crate::heap::Heap;
use crate::inside::with_objects;
use crate::schema::{COLLECTION_COLUMNS, STRING_COLUMNS};
use crate::stream::{Make, ProducerExec, Sender, spawn_producer};
use crate::tables::{projected, scan_options, stage_schema};

/// Characters of `strings.value` (MAT's label cut, what `verne strings find` matches).
pub(crate) const STRING_CHARS: usize = verne_engine::FIND_CHARS;

fn query_err(e: &verne_engine::QueryError) -> DataFusionError {
    Error::Sql {
        message: e.to_string(),
    }
    .into_datafusion()
}

/// The first error a worker met while building a batch (none is expected: the columns are
/// made for the schema), reported when the pass ends.
#[derive(Default)]
struct FirstError(Mutex<Option<DataFusionError>>);

impl FirstError {
    fn keep(&self, e: DataFusionError) {
        if let Ok(mut g) = self.0.lock()
            && g.is_none()
        {
            *g = Some(e);
        }
    }

    fn take(&self) -> Result<()> {
        match self.0.lock().ok().and_then(|mut g| g.take()) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

fn batch(schema: &SchemaRef, arrays: Vec<ArrayRef>, rows: usize) -> Result<RecordBatch> {
    let opts = RecordBatchOptions::new().with_row_count(Some(rows));
    Ok(RecordBatch::try_new_with_options(
        Arc::clone(schema),
        arrays,
        &opts,
    )?)
}

/// `strings` (texts cut at [`STRING_CHARS`]) and `strings(max_chars)`.
#[derive(Debug)]
pub(crate) struct StringsTable {
    heap: Arc<Heap>,
    /// `usize::MAX`: whole texts.
    max_chars: usize,
    schema: SchemaRef,
}

impl StringsTable {
    pub(crate) fn new(heap: Arc<Heap>, max_chars: usize) -> Self {
        let schema = stage_schema(&heap, STRING_COLUMNS, false);
        Self {
            heap,
            max_chars,
            schema,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrCol {
    Id,
    Array,
    Length,
    Value,
}

/// One worker's batch of strings being filled.
struct StrBatch {
    ids: Vec<u32>,
    arrays: Vec<u32>,
    lengths: Vec<u64>,
    values: Option<StringBuilder>,
    rows: usize,
}

impl StrBatch {
    fn new(cols: &[StrCol], size: usize) -> Self {
        Self {
            ids: Vec::new(),
            arrays: Vec::new(),
            lengths: Vec::new(),
            values: cols
                .contains(&StrCol::Value)
                .then(|| StringBuilder::with_capacity(size, size * 24)),
            rows: 0,
        }
    }

    fn push(&mut self, cols: &[StrCol], v: &StringVisit<'_>, max: usize) {
        for c in cols {
            match c {
                StrCol::Id => self.ids.push(v.string),
                StrCol::Array => self.arrays.push(v.array),
                StrCol::Length => self.lengths.push(v.text.units()),
                StrCol::Value => {
                    if let Some(b) = &mut self.values {
                        // The builder's writer cannot fail.
                        let _ = v.text.write_to(b, max);
                        b.append_value("");
                    }
                }
            }
        }
        self.rows += 1;
    }

    /// The batch so far (its `Vec`s become the Arrow buffers), leaving this one empty.
    fn take(&mut self, cols: &[StrCol], schema: &SchemaRef) -> Result<RecordBatch> {
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(cols.len());
        for c in cols {
            arrays.push(match c {
                StrCol::Id => Arc::new(UInt32Array::from(std::mem::take(&mut self.ids))),
                StrCol::Array => Arc::new(UInt32Array::from(std::mem::take(&mut self.arrays))),
                StrCol::Length => Arc::new(UInt64Array::from(std::mem::take(&mut self.lengths))),
                StrCol::Value => match &mut self.values {
                    Some(b) => Arc::new(b.finish()),
                    None => Arc::new(StringBuilder::new().finish()),
                },
            });
        }
        let rows = std::mem::take(&mut self.rows);
        batch(schema, arrays, rows)
    }
}

#[async_trait]
impl TableProvider for StringsTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (idx, schema) = projected(&self.schema, projection)?;
        let all = [StrCol::Id, StrCol::Array, StrCol::Length, StrCol::Value];
        let cols: Arc<[StrCol]> = idx.iter().filter_map(|&i| all.get(i).copied()).collect();
        let opts = scan_options(state);
        let (heap, max) = (Arc::clone(&self.heap), self.max_chars);
        let out = Arc::clone(&schema);
        let make: Make = Arc::new(move |limit| {
            let (heap, cols, out) = (Arc::clone(&heap), Arc::clone(&cols), Arc::clone(&out));
            spawn_producer(
                "strings",
                &Arc::clone(&heap),
                Arc::clone(&out),
                limit,
                move |tx| run_strings(&heap, &cols, max, opts, &out, tx),
            )
        });
        Ok(Arc::new(ProducerExec::new("strings", schema, limit, make)))
    }
}

fn run_strings(
    h: &Heap,
    cols: &[StrCol],
    max: usize,
    opts: crate::scan::ScanOptions,
    schema: &SchemaRef,
    tx: &Sender,
) -> Result<()> {
    let size = opts.batch_size.max(1);
    let failed = FirstError::default();
    with_objects(h, "strings", |objects| {
        if verne_engine::StringReader::new(objects).is_none() {
            // No java.lang.String of a layout verne reads: no rows.
            return Ok(());
        }
        let done = verne_engine::visit_strings(
            objects,
            StringsIn::Heap,
            opts.partitions,
            tx.stop_flag(),
            || StrBatch::new(cols, size),
            |b, v| {
                if tx.stopped() {
                    return;
                }
                b.push(cols, &v, max);
                if b.rows >= size {
                    match b.take(cols, schema) {
                        Ok(rb) => {
                            tx.send(rb);
                        }
                        Err(e) => {
                            failed.keep(e);
                            tx.stop_flag()
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            },
        )
        .map_err(|e| query_err(&e))?;
        failed.take()?;
        let Some(done) = done else {
            return Ok(());
        };
        for mut b in done.states {
            if b.rows > 0 && !tx.send(b.take(cols, schema)?) {
                break;
            }
        }
        Ok(())
    })
}

/// `collections`.
#[derive(Debug)]
pub(crate) struct CollectionsTable {
    heap: Arc<Heap>,
    schema: SchemaRef,
}

impl CollectionsTable {
    pub(crate) fn new(heap: Arc<Heap>) -> Self {
        let schema = stage_schema(&heap, COLLECTION_COLUMNS, false);
        Self { heap, schema }
    }
}

/// One worker's batch of collections being filled: the pass's rows when a column of them
/// is selected (a copy of numbers the pass has at hand; the projection picks from them), the
/// shallow sizes when selected, else only the count.
struct CollBatch {
    rows: Vec<CollectionRow>,
    shallow: Vec<u64>,
    n: usize,
}

impl CollBatch {
    fn take(&mut self, cols: &[usize], schema: &SchemaRef) -> Result<RecordBatch> {
        let rows = std::mem::take(&mut self.rows);
        // Moved into its Arrow buffer (the column appears once in a projection).
        let mut shallow = Some(std::mem::take(&mut self.shallow));
        let n = std::mem::take(&mut self.n);
        let text = |f: &dyn Fn(&CollectionRow) -> &'static str| -> ArrayRef {
            let mut b = StringBuilder::with_capacity(n, n * 16);
            for r in &rows {
                b.append_value(f(r));
            }
            Arc::new(b.finish())
        };
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(cols.len());
        for &c in cols {
            arrays.push(match c {
                0 => Arc::new(rows.iter().map(|r| r.id).collect::<UInt32Array>()),
                1 => Arc::new(rows.iter().map(|r| r.class).collect::<UInt32Array>()),
                2 => text(&|r| r.layout),
                3 => text(&|r| match r.kind {
                    verne_engine::CollectionKind::List => "list",
                    verne_engine::CollectionKind::Set => "set",
                    verne_engine::CollectionKind::Map => "map",
                }),
                4 => Arc::new(rows.iter().map(|r| r.size).collect::<Int64Array>()),
                5 => Arc::new(rows.iter().map(|r| r.capacity).collect::<Int64Array>()),
                6 => Arc::new(rows.iter().map(|r| r.fill_ratio).collect::<Float64Array>()),
                7 => Arc::new(
                    rows.iter()
                        .map(|r| r.collision_ratio)
                        .collect::<Float64Array>(),
                ),
                _ => Arc::new(UInt64Array::from(shallow.take().unwrap_or_default())),
            });
        }
        batch(schema, arrays, n)
    }
}

#[async_trait]
impl TableProvider for CollectionsTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (idx, schema) = projected(&self.schema, projection)?;
        let cols: Arc<[usize]> = idx.into();
        let opts = scan_options(state);
        let heap = Arc::clone(&self.heap);
        let out = Arc::clone(&schema);
        let make: Make = Arc::new(move |limit| {
            let (heap, cols, out) = (Arc::clone(&heap), Arc::clone(&cols), Arc::clone(&out));
            spawn_producer(
                "collections",
                &Arc::clone(&heap),
                Arc::clone(&out),
                limit,
                move |tx| run_collections(&heap, &cols, opts, &out, tx),
            )
        });
        Ok(Arc::new(ProducerExec::new(
            "collections",
            schema,
            limit,
            make,
        )))
    }
}

fn run_collections(
    h: &Heap,
    cols: &[usize],
    opts: crate::scan::ScanOptions,
    schema: &SchemaRef,
    tx: &Sender,
) -> Result<()> {
    let size = opts.batch_size.max(1);
    let failed = FirstError::default();
    let (want_rows, want_shallow) = (cols.iter().any(|&c| c < 8), cols.contains(&8));
    with_objects(h, "collections", |objects| {
        let view = objects.view;
        let done = verne_engine::visit_collections(
            objects,
            CollectionScope::Heap,
            opts.partitions,
            tx.stop_flag(),
            || CollBatch {
                rows: Vec::new(),
                shallow: Vec::new(),
                n: 0,
            },
            |b, r| {
                if tx.stopped() {
                    return;
                }
                if want_rows {
                    b.rows.push(*r);
                }
                if want_shallow {
                    b.shallow.push(view.shallow_of(r.id).unwrap_or(0));
                }
                b.n += 1;
                if b.n >= size {
                    match b.take(cols, schema) {
                        Ok(rb) => {
                            tx.send(rb);
                        }
                        Err(e) => {
                            failed.keep(e);
                            tx.stop_flag()
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            },
        )
        .map_err(|e| query_err(&e))?;
        failed.take()?;
        let Some((states, _)) = done else {
            return Ok(());
        };
        for mut b in states {
            if b.n > 0 && !tx.send(b.take(cols, schema)?) {
                break;
            }
        }
        Ok(())
    })
}

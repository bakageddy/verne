//! Table functions over what objects hold: `fields(id)`, `array_elements(id)`,
//! `collection_entries(id)`, `duplicate_strings([min_count [, max_chars]])` and
//! `strings(max_chars)`.
//!
//! `fields` is one object's few fields, built in one batch. The others stream through a
//! producer ([`crate::stream`]): an array a batch of elements at a time, a collection one
//! member at a time, the duplicate groups a batch at a time with texts read for that batch
//! only; so a `LIMIT` reads about as much as it returns.
//!
//! Memory: `array_elements` and `collection_entries` one batch; `duplicate_strings` the
//! engine's 16 bytes per string while it groups, then about 48 bytes per group.

use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::array::{
    ArrayRef, RecordBatch, RecordBatchOptions, StringBuilder, UInt32Array, UInt64Array,
};
use datafusion::arrow::datatypes::{DataType, SchemaRef};
use datafusion::catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::{Result, ScalarValue};
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::logical_expr::{Expr, TableType};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::SessionContext;
use verne_engine::{Body, NotACollection, StringReader, StringsIn, static_value};
use verne_hprof::{BasicType, Value};

use crate::error::Error;
use crate::functions::{id_arg, literal, plan_error};
use crate::heap::Heap;
use crate::inside::{soft, with_objects, write_value};
use crate::passes::StringsTable;
use crate::schema::{DUPLICATE_COLUMNS, ELEMENT_COLUMNS, ENTRY_COLUMNS, FIELD_VALUE_COLUMNS};
use crate::stream::{Make, ProducerExec, Sender, spawn_producer};
use crate::tables::{projected, scan_options, stage_schema};

/// Characters of `duplicate_strings().value` when no cut is given.
const DUPLICATE_CHARS: usize = verne_engine::FIND_CHARS;

/// Registers the table functions on `ctx`.
pub(crate) fn register(ctx: &SessionContext, heap: &Arc<Heap>) {
    for (name, kind) in [
        ("fields", Kind::Fields),
        ("array_elements", Kind::Elements),
        ("collection_entries", Kind::Entries),
        ("duplicate_strings", Kind::Duplicates),
        ("strings", Kind::Strings),
    ] {
        ctx.register_udtf(
            name,
            Arc::new(MemberFunction {
                heap: Arc::clone(heap),
                name,
                kind,
            }),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fields,
    Elements,
    Entries,
    Duplicates,
    Strings,
}

#[derive(Debug)]
struct MemberFunction {
    heap: Arc<Heap>,
    name: &'static str,
    kind: Kind,
}

/// Optional constant integer arguments: `Some(n)` for each given, in order.
fn int_args(name: &str, usage: &str, args: &[Expr], most: usize) -> Result<Vec<u64>> {
    let bad = || plan_error(format!("{name}{usage}"));
    if args.len() > most {
        return Err(bad());
    }
    args.iter()
        .map(|a| {
            let v = literal(a).ok_or_else(bad)?;
            match v.cast_to(&DataType::Int64) {
                Ok(ScalarValue::Int64(Some(n))) => u64::try_from(n).map_err(|_| bad()),
                _ => Err(bad()),
            }
        })
        .collect()
}

/// A limit in characters: 0 is everything.
fn chars(n: u64) -> usize {
    if n == 0 {
        usize::MAX
    } else {
        usize::try_from(n).unwrap_or(usize::MAX)
    }
}

impl TableFunctionImpl for MemberFunction {
    fn call_with_args(&self, args: TableFunctionArgs<'_, '_>) -> Result<Arc<dyn TableProvider>> {
        let h = &self.heap;
        let name = self.name;
        let exprs = args.exprs();
        let provider = |columns, target: Target| -> Arc<dyn TableProvider> {
            Arc::new(MemberTable {
                heap: Arc::clone(h),
                name,
                schema: stage_schema(h, columns, false),
                target,
            })
        };
        Ok(match self.kind {
            Kind::Fields => provider(FIELD_VALUE_COLUMNS, Target::Fields(id_arg(h, name, exprs)?)),
            Kind::Elements => {
                let id = id_arg(h, name, exprs)?;
                let is_array = with_objects(h, name, |objects| {
                    let view = objects.view;
                    Ok(id >= view.address_index.class_count()
                        && view
                            .class_of(id)
                            .and_then(|c| view.classes.get(c))
                            .is_some_and(|c| c.is_array))
                })?;
                if !is_array {
                    return Err(plan_error(format!(
                        "array_elements({id}): object {id} is not an array; fields({id}) lists \
                         an instance's fields"
                    )));
                }
                provider(ELEMENT_COLUMNS, Target::Elements(id))
            }
            Kind::Entries => {
                let id = id_arg(h, name, exprs)?;
                // What the walk is, checked by starting it.
                let read = with_objects(h, name, |objects| {
                    soft(verne_engine::collection_members(objects, id, &mut |_, _| false).map(Some))
                })?;
                match read {
                    Some(Ok(_)) => {}
                    Some(Err(NotACollection::UnknownLayout(c))) => {
                        return Err(plan_error(format!(
                            "collection_entries({id}): object {id} is a {c}, but its fields \
                             match no layout of that class verne knows"
                        )));
                    }
                    Some(Err(NotACollection::NoContent(c))) => {
                        return Err(plan_error(format!(
                            "collection_entries({id}): object {id} is read as a {c}, which has \
                             no contents to read (as in MAT)"
                        )));
                    }
                    Some(Err(NotACollection::Unknown)) | None => {
                        return Err(plan_error(format!(
                            "collection_entries({id}): object {id} is not a collection verne \
                             knows (find them in the collections table)"
                        )));
                    }
                }
                provider(ENTRY_COLUMNS, Target::Entries(id))
            }
            Kind::Duplicates => {
                let usage = "([min_count [, max_chars]]) takes constant numbers, as in \
                             duplicate_strings(), duplicate_strings(10) or \
                             duplicate_strings(2, 0) for whole texts";
                let a = int_args(name, usage, exprs, 2)?;
                let min_count = a.first().copied().unwrap_or(2);
                let max = a.get(1).map_or(DUPLICATE_CHARS, |&n| chars(n));
                provider(DUPLICATE_COLUMNS, Target::Duplicates { min_count, max })
            }
            Kind::Strings => {
                let usage = "(max_chars) takes one constant number: the characters of each \
                             text, 0 for whole texts (the strings table cuts them at 1024)";
                let a = int_args(name, usage, exprs, 1)?;
                let [n] = a.as_slice() else {
                    return Err(plan_error(format!("{name}{usage}")));
                };
                Arc::new(StringsTable::new(Arc::clone(h), chars(*n)))
            }
        })
    }
}

/// What a [`MemberTable`] lists.
#[derive(Debug, Clone, Copy)]
enum Target {
    Fields(u32),
    Elements(u32),
    Entries(u32),
    Duplicates { min_count: u64, max: usize },
}

#[derive(Debug)]
struct MemberTable {
    heap: Arc<Heap>,
    name: &'static str,
    schema: SchemaRef,
    target: Target,
}

#[async_trait]
impl TableProvider for MemberTable {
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
        let h = Arc::clone(&self.heap);
        if let Target::Fields(id) = self.target {
            let b = fields_batch(&h, id, &self.schema)?;
            let src = MemorySourceConfig::try_new(
                &[vec![b]],
                Arc::clone(&self.schema),
                projection.map(<[usize]>::to_vec),
            )?
            .with_limit(limit);
            return Ok(DataSourceExec::from_data_source(src));
        }
        let (cols, schema) = projected(&self.schema, projection)?;
        let cols: Arc<[usize]> = cols.into();
        let opts = scan_options(state);
        let (size, threads) = (opts.batch_size.max(1), opts.partitions);
        let (target, name, out) = (self.target, self.name, Arc::clone(&schema));
        let make: Make = Arc::new(move |limit| {
            let (h, cols, out) = (Arc::clone(&h), Arc::clone(&cols), Arc::clone(&out));
            spawn_producer(name, &Arc::clone(&h), Arc::clone(&out), limit, move |tx| {
                let p = Produce {
                    h: &h,
                    cols: &cols,
                    schema: &out,
                    size,
                    threads,
                    tx,
                };
                match target {
                    Target::Elements(id) => p.elements(id),
                    Target::Entries(id) => p.entries(id),
                    Target::Duplicates { min_count, max } => p.duplicates(min_count, max),
                    Target::Fields(_) => Ok(()),
                }
            })
        });
        Ok(Arc::new(ProducerExec::new(self.name, schema, limit, make)))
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

/// One object's fields, all columns.
fn fields_batch(h: &Heap, id: u32, schema: &SchemaRef) -> Result<RecordBatch> {
    with_objects(h, "fields", |objects| {
        let mut buf = Vec::new();
        let (mut class, mut names, mut types, mut refs) = (
            Vec::new(),
            StringBuilder::new(),
            StringBuilder::new(),
            Vec::new(),
        );
        let mut values = StringBuilder::new();
        let mut add = |declared: u32, name: &[u8], v: Value| {
            class.push(declared);
            names.append_value(String::from_utf8_lossy(name));
            types.append_value(v.basic_type().name());
            refs.push(match v {
                Value::Object(a) if a != 0 => objects.id_at(a),
                _ => None,
            });
            if write_value(&mut values, v) {
                values.append_value("");
            } else {
                values.append_null();
            }
        };
        if let Some(o) = soft(objects.read(id, 0, &mut buf).map(Some))? {
            match o.body {
                Body::Instance(fields) => {
                    for f in fields {
                        add(f.declared_in, f.name, f.value);
                    }
                }
                Body::Class(info) => {
                    for s in &info.statics {
                        let name = objects.view.strings.get(s.name_id).unwrap_or_default();
                        add(id, name, static_value(s.ty, s.value));
                    }
                }
                _ => {}
            }
        }
        let n = class.len();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(UInt64Array::from_iter_values(0..n as u64)),
            Arc::new(UInt32Array::from(class)),
            Arc::new(names.finish()),
            Arc::new(types.finish()),
            Arc::new(UInt32Array::from(refs)),
            Arc::new(values.finish()),
        ];
        batch(schema, arrays, n)
    })
}

/// A producer's run: where it sends what.
struct Produce<'a> {
    h: &'a Heap,
    /// Projected columns, as positions in the function's columns.
    cols: &'a [usize],
    schema: &'a SchemaRef,
    size: usize,
    /// Workers of the engine's passes.
    threads: usize,
    tx: &'a Sender,
}

impl Produce<'_> {
    /// Sends the columns `all` (in the function's order) projected; `false` to stop.
    fn send(&self, mut all: Vec<Option<ArrayRef>>, rows: usize) -> Result<bool> {
        let arrays = self
            .cols
            .iter()
            .map(|&c| {
                all.get_mut(c)
                    .and_then(Option::take)
                    .ok_or_else(|| plan_error("a column of the function is missing".to_owned()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(self.tx.send(batch(self.schema, arrays, rows)?))
    }

    fn wants(&self, c: usize) -> bool {
        self.cols.contains(&c)
    }

    fn elements(&self, id: u32) -> Result<()> {
        with_objects(self.h, "array_elements", |objects| {
            let id_size = objects.view.layout.id_size;
            let mut buf = Vec::new();
            let mut from = 0u64;
            loop {
                let Some(r) = soft(objects.array_range(id, from, self.size as u64, &mut buf))?
                else {
                    return Ok(());
                };
                let ty = r.element;
                let width = usize::from(ty.size(id_size)).max(1);
                let n = r.data.len() / width;
                if n == 0 {
                    return Ok(());
                }
                let index = UInt64Array::from_iter_values(from..from + n as u64);
                let (refs, values): (ArrayRef, ArrayRef) = if ty == BasicType::Object {
                    let ids = verne_hprof::IdSlice::new(r.data, id_size);
                    let refs: UInt32Array = ids
                        .iter()
                        .map(|a| if a == 0 { None } else { objects.id_at(a) })
                        .collect();
                    (
                        Arc::new(refs),
                        Arc::new(datafusion::arrow::array::StringArray::new_null(n)),
                    )
                } else {
                    let mut values = StringBuilder::with_capacity(n, n * 4);
                    if self.wants(2) {
                        for k in 0..n {
                            match verne_engine::primitive_element(ty, r.data, k) {
                                Some(v) if write_value(&mut values, v) => values.append_value(""),
                                _ => values.append_null(),
                            }
                        }
                    } else {
                        values.append_nulls(n);
                    }
                    (
                        Arc::new(UInt32Array::new_null(n)),
                        Arc::new(values.finish()),
                    )
                };
                if !self.send(vec![Some(Arc::new(index)), Some(refs), Some(values)], n)? {
                    return Ok(());
                }
                from += n as u64;
                if from >= r.length {
                    return Ok(());
                }
            }
        })
    }

    fn entries(&self, id: u32) -> Result<()> {
        with_objects(self.h, "collection_entries", |objects| {
            let (mut keys, mut values): (Vec<Option<u32>>, Vec<Option<u32>>) =
                (Vec::new(), Vec::new());
            let mut ord = 0u64;
            let mut failed = None;
            let id_of = |a: u64| if a == 0 { None } else { objects.id_at(a) };
            let flush = |keys: &mut Vec<Option<u32>>,
                         values: &mut Vec<Option<u32>>,
                         ord: &mut u64|
             -> Result<bool> {
                let n = values.len();
                let first = *ord;
                *ord += n as u64;
                self.send(
                    vec![
                        Some(Arc::new(UInt64Array::from_iter_values(
                            first..first + n as u64,
                        ))),
                        Some(Arc::new(UInt32Array::from(std::mem::take(keys)))),
                        Some(Arc::new(UInt32Array::from(std::mem::take(values)))),
                    ],
                    n,
                )
            };
            let walked = verne_engine::collection_members(objects, id, &mut |k, v| {
                keys.push(k.and_then(id_of));
                values.push(id_of(v));
                if values.len() >= self.size {
                    match flush(&mut keys, &mut values, &mut ord) {
                        Ok(more) => return more,
                        Err(e) => {
                            failed = Some(e);
                            return false;
                        }
                    }
                }
                true
            });
            soft(walked.map(Some))?;
            if let Some(e) = failed {
                return Err(e);
            }
            if !values.is_empty() && !self.tx.stopped() {
                flush(&mut keys, &mut values, &mut ord)?;
            }
            Ok(())
        })
    }

    fn duplicates(&self, min_count: u64, max: usize) -> Result<()> {
        with_objects(self.h, "duplicate_strings", |objects| {
            let Some(reader) = StringReader::new(objects) else {
                // No java.lang.String of a layout verne reads: no rows.
                return Ok(());
            };
            let groups = verne_engine::duplicate_string_groups(
                objects,
                StringsIn::Heap,
                min_count,
                self.threads,
                self.tx.stop_flag(),
            )
            .map_err(|e| {
                Error::Sql {
                    message: e.to_string(),
                }
                .into_datafusion()
            })?;
            let Some(groups) = groups else {
                return Ok(());
            };
            let text = self.wants(0) || self.wants(1);
            for rows in groups.rows.chunks(self.size) {
                let n = rows.len();
                let mut values = StringBuilder::with_capacity(n, n * 32);
                let mut lengths = Vec::with_capacity(n);
                for g in rows {
                    let got = if text {
                        soft(reader.write_text(objects, g.example, max, &mut values))?
                    } else {
                        None
                    };
                    if let Some((length, _)) = got {
                        values.append_value("");
                        lengths.push(Some(length));
                    } else {
                        values.append_null();
                        lengths.push(None);
                    }
                }
                let u64s = |f: fn(&verne_engine::DuplicateRow) -> u64| -> Option<ArrayRef> {
                    Some(Arc::new(rows.iter().map(f).collect::<UInt64Array>()))
                };
                let all = vec![
                    Some(Arc::new(values.finish()) as ArrayRef),
                    Some(Arc::new(UInt64Array::from(lengths)) as ArrayRef),
                    u64s(|g| g.strings),
                    u64s(|g| g.value_arrays),
                    u64s(|g| g.shallow_bytes),
                    u64s(|g| g.wasted_bytes),
                    Some(Arc::new(
                        rows.iter().map(|g| g.example).collect::<UInt32Array>(),
                    )),
                ];
                if !self.send(all, n)? {
                    break;
                }
            }
            Ok(())
        })
    }
}

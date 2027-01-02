//! A SQL query's result without UI types: its Arrow batches, how each column is formatted,
//! the order a sort asked for and the `id` column that makes rows stand for objects. The SQL
//! view's table wraps it; the protocol's server serves it as a [`RowSource`].
//!
//! Also the session a heap's queries run in ([`open_session`]) and a query's error as the app
//! says it ([`error_text`]).

use std::ops::Range;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::SharedString;
use verne_sql::arrow::array::{Array, ArrayRef, AsArray as _, RecordBatch};
use verne_sql::arrow::compute::{SortOptions, concat, concat_batches, sort_to_indices};
use verne_sql::arrow::datatypes::{DataType, SchemaRef};
use verne_sql::arrow::util::display::{ArrayFormatter, FormatOptions};
use verne_sql::{Error as SqlError, Options, SessionOwner, Sql};

use crate::adapter::Heap;
use crate::format::group_digits;
use crate::objects::target_in;
#[cfg(not(target_family = "wasm"))]
use crate::open::query_threads;
use crate::ui::paged::RowSource;
use crate::ui::vtable::{ColKind, ColumnSpec, Row, SortKey, Target};

/// The most rows a result keeps, whatever the query asks: memory stays bounded.
pub(crate) const MAX_LIMIT: u64 = 100_000;

/// How a column's cells are formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fmt {
    /// Integers: digits grouped.
    Integer,
    /// Other numbers: the integer part grouped.
    Decimal,
    Text,
}

fn fmt_of(t: &DataType) -> Fmt {
    if t.is_integer() {
        Fmt::Integer
    } else if t.is_numeric() {
        Fmt::Decimal
    } else {
        Fmt::Text
    }
}

/// `-1234567.5` as `-1,234,567.5`; anything that is not a plain number as it is.
fn group_number(s: &str) -> String {
    let (sign, rest) = s.strip_prefix('-').map_or(("", s), |r| ("-", r));
    let (int, frac) = rest
        .split_once('.')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    match int.parse::<u64>() {
        Ok(n) => {
            let mut out = format!("{sign}{}", group_digits(n));
            if let Some(f) = frac {
                out.push('.');
                out.push_str(f);
            }
            out
        }
        Err(_) => s.to_owned(),
    }
}

/// Formatted rows, with which of their cells are null.
pub(crate) struct Formatted {
    pub cells: Vec<Row>,
    pub nulls: Vec<Box<[bool]>>,
}

/// A query's result: its batches as they came, in the order a sort asked for.
pub(crate) struct SqlResult {
    heap: Arc<Heap>,
    schema: SchemaRef,
    fmts: Vec<Fmt>,
    batches: Vec<RecordBatch>,
    /// The first row of each batch.
    starts: Vec<u64>,
    pub total: u64,
    /// The `id` column: its rows stand for objects.
    id_col: Option<usize>,
    /// Rows in display order (indexes into all rows), once sorted.
    order: Option<Vec<u32>>,
    /// The order the rows are in: (column, descending).
    pub sorted: Option<(usize, bool)>,
    /// Whether the rows come in a defined order (the query orders them, or there is at most
    /// one): another run of the query has them row for row (`RowSource::ordered`).
    #[cfg(not(target_family = "wasm"))]
    pub ordered: bool,
}

impl SqlResult {
    /// An empty result with `schema`; rows of an `id` column stand for objects of `heap`.
    pub(crate) fn new(heap: Arc<Heap>, schema: SchemaRef) -> Self {
        let fmts = schema
            .fields()
            .iter()
            .map(|f| fmt_of(f.data_type()))
            .collect();
        let id_col = schema
            .fields()
            .iter()
            .position(|f| f.name() == "id" && f.data_type().is_integer());
        Self {
            heap,
            schema,
            fmts,
            batches: Vec::new(),
            starts: Vec::new(),
            total: 0,
            id_col,
            order: None,
            sorted: None,
            #[cfg(not(target_family = "wasm"))]
            ordered: true,
        }
    }

    pub(crate) fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// How column `col` is formatted.
    pub(crate) fn fmt(&self, col: usize) -> Option<Fmt> {
        self.fmts.get(col).copied()
    }

    /// Adds a batch; a sorted result is sorted again with it.
    pub(crate) fn push(&mut self, batch: RecordBatch) {
        let n = batch.num_rows() as u64;
        self.starts.push(self.total);
        self.total += n;
        self.batches.push(compact(batch));
        if let Some((col, desc)) = self.sorted
            && !self.sort(col, desc)
        {
            self.sorted = None;
            self.order = None;
        }
    }

    /// The batch and its row that display row `row` is.
    fn locate(&self, row: u64) -> Option<(&RecordBatch, usize)> {
        let i = match &self.order {
            Some(o) => u64::from(*o.get(usize::try_from(row).ok()?)?),
            None => row,
        };
        if i >= self.total {
            return None;
        }
        let b = self.starts.partition_point(|&s| s <= i).checked_sub(1)?;
        let batch = self.batches.get(b)?;
        let r = usize::try_from(i - self.starts.get(b)?).ok()?;
        Some((batch, r))
    }

    /// Sorts all rows by `col`, nulls first when ascending and last when descending (as
    /// [`SortKey::Missing`] orders); `false` when the column's type does not sort.
    pub(crate) fn sort(&mut self, col: usize, descending: bool) -> bool {
        // The column's values in one array: sorting needs them together (a copy of one
        // column, dropped when the order is made).
        let parts: Vec<&dyn Array> = self
            .batches
            .iter()
            .filter_map(|b| b.columns().get(col).map(AsRef::as_ref))
            .collect();
        let all: ArrayRef = match concat(&parts) {
            Ok(a) => a,
            Err(_) => return false,
        };
        let opts = SortOptions {
            descending,
            nulls_first: !descending,
        };
        match sort_to_indices(&all, Some(opts), None) {
            Ok(idx) => {
                self.order = Some(idx.values().to_vec());
                self.sorted = Some((col, descending));
                true
            }
            Err(_) => false,
        }
    }

    /// Formats the rows `rows`: cells as the SQL view shows them, a null as `NULL`.
    pub(crate) fn format(&self, rows: Range<u64>) -> Formatted {
        let opts = FormatOptions::default();
        let mut cells = Vec::new();
        let mut nulls = Vec::new();
        for r in rows {
            let Some((batch, i)) = self.locate(r) else {
                break;
            };
            let mut row = Vec::with_capacity(batch.num_columns());
            let mut null = Vec::with_capacity(batch.num_columns());
            for (c, a) in batch.columns().iter().enumerate() {
                if a.is_null(i) {
                    row.push(SharedString::new_static("NULL"));
                    null.push(true);
                    continue;
                }
                null.push(false);
                let text = ArrayFormatter::try_new(a.as_ref(), &opts)
                    .map_or_else(|e| format!("({e})"), |f| f.value(i).to_string());
                let text = match self.fmts.get(c) {
                    Some(Fmt::Integer | Fmt::Decimal) => group_number(&text),
                    _ => text,
                };
                row.push(text.into());
            }
            cells.push(Row::from(row));
            nulls.push(null.into_boxed_slice());
        }
        Formatted { cells, nulls }
    }

    /// The object id of display row `row`, when the result has an `id` column.
    pub(crate) fn id_at(&self, row: u64) -> Option<u32> {
        let (batch, i) = self.locate(row)?;
        let a = batch.column(self.id_col?);
        if a.is_null(i) {
            return None;
        }
        let v = verne_sql::arrow::compute::cast(&a.slice(i, 1), &DataType::UInt64).ok()?;
        u32::try_from(
            v.as_primitive::<verne_sql::arrow::datatypes::UInt64Type>()
                .value(0),
        )
        .ok()
    }

    /// The value of column `col` at display row `row` as a number (the self-check's view of
    /// the order), `None` for a null or a column that is not numeric.
    pub(crate) fn number_at(&self, row: u64, col: usize) -> Option<f64> {
        let (batch, i) = self.locate(row)?;
        let a = batch.columns().get(col)?;
        if a.is_null(i) {
            return None;
        }
        let v = verne_sql::arrow::compute::cast(&a.slice(i, 1), &DataType::Float64).ok()?;
        Some(
            v.as_primitive::<verne_sql::arrow::datatypes::Float64Type>()
                .value(0),
        )
    }

    /// The text of column `col` at display row `row` (the self-check's view of the order).
    pub(crate) fn text_at(&self, row: u64, col: usize) -> Option<String> {
        let (batch, i) = self.locate(row)?;
        let a = batch.columns().get(col)?;
        if a.is_null(i) {
            return None;
        }
        ArrayFormatter::try_new(a.as_ref(), &FormatOptions::default())
            .ok()
            .map(|f| f.value(i).to_string())
    }

    /// Bytes of the batches held (what Arrow reports for their buffers).
    pub(crate) fn held_bytes(&self) -> usize {
        self.batches
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum()
    }
}

/// `batch`, or a copy of it when it is a small window on much larger buffers (a slice of an
/// aggregate's output, say), so that holding it does not hold them. Batches that point into
/// the index's mappings report their own size and are kept as they are.
fn compact(batch: RecordBatch) -> RecordBatch {
    let held = batch.get_array_memory_size();
    let own: usize = batch
        .columns()
        .iter()
        .map(|a| a.to_data().get_slice_memory_size().unwrap_or(held))
        .sum();
    if held > 2 * own + (64 << 10)
        && let Ok(c) = concat_batches(&batch.schema(), [&batch])
    {
        return c;
    }
    batch
}

/// Whether `sort_to_indices` orders an array of type `t` (lists, structs, maps and unions do
/// not sort here).
fn sorts(t: &DataType) -> bool {
    match t {
        DataType::Dictionary(_, v) => {
            matches!(
                **v,
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Binary | DataType::LargeBinary
            ) || v.is_primitive()
        }
        DataType::Null
        | DataType::Boolean
        | DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => true,
        t => t.is_primitive(),
    }
}

/// The raw value of `a` at `i` as the self-check compares it: exact numbers (and dates,
/// times, durations, booleans) as integers, floats through [`SortKey::float`], strings as
/// text, a null as [`SortKey::Missing`]; `None` for the types not mapped (binary, intervals
/// of several fields, dictionaries, nested types).
fn key_at(a: &dyn Array, i: usize) -> Option<SortKey> {
    use verne_sql::arrow::datatypes::{
        Date32Type, Date64Type, Decimal128Type, Decimal256Type, DurationMicrosecondType,
        DurationMillisecondType, DurationNanosecondType, DurationSecondType, Float16Type,
        Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, IntervalYearMonthType,
        Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType,
        TimeUnit, TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
        TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
    };
    if a.is_null(i) {
        return Some(SortKey::Missing);
    }
    let num = |v: i128| Some(SortKey::Num(v));
    match a.data_type() {
        DataType::Boolean => num(i128::from(a.as_boolean().value(i))),
        DataType::Int8 => num(a.as_primitive::<Int8Type>().value(i).into()),
        DataType::Int16 => num(a.as_primitive::<Int16Type>().value(i).into()),
        DataType::Int32 => num(a.as_primitive::<Int32Type>().value(i).into()),
        DataType::Int64 => num(a.as_primitive::<Int64Type>().value(i).into()),
        DataType::UInt8 => num(a.as_primitive::<UInt8Type>().value(i).into()),
        DataType::UInt16 => num(a.as_primitive::<UInt16Type>().value(i).into()),
        DataType::UInt32 => num(a.as_primitive::<UInt32Type>().value(i).into()),
        DataType::UInt64 => num(a.as_primitive::<UInt64Type>().value(i).into()),
        DataType::Decimal128(..) => num(a.as_primitive::<Decimal128Type>().value(i)),
        DataType::Decimal256(..) => a
            .as_primitive::<Decimal256Type>()
            .value(i)
            .to_i128()
            .map(SortKey::Num),
        DataType::Date32 => num(a.as_primitive::<Date32Type>().value(i).into()),
        DataType::Date64 => num(a.as_primitive::<Date64Type>().value(i).into()),
        DataType::Time32(TimeUnit::Second) => {
            num(a.as_primitive::<Time32SecondType>().value(i).into())
        }
        DataType::Time32(TimeUnit::Millisecond) => {
            num(a.as_primitive::<Time32MillisecondType>().value(i).into())
        }
        DataType::Time64(TimeUnit::Microsecond) => {
            num(a.as_primitive::<Time64MicrosecondType>().value(i).into())
        }
        DataType::Time64(TimeUnit::Nanosecond) => {
            num(a.as_primitive::<Time64NanosecondType>().value(i).into())
        }
        DataType::Timestamp(u, _) => num(match u {
            TimeUnit::Second => a.as_primitive::<TimestampSecondType>().value(i),
            TimeUnit::Millisecond => a.as_primitive::<TimestampMillisecondType>().value(i),
            TimeUnit::Microsecond => a.as_primitive::<TimestampMicrosecondType>().value(i),
            TimeUnit::Nanosecond => a.as_primitive::<TimestampNanosecondType>().value(i),
        }
        .into()),
        DataType::Duration(u) => num(match u {
            TimeUnit::Second => a.as_primitive::<DurationSecondType>().value(i),
            TimeUnit::Millisecond => a.as_primitive::<DurationMillisecondType>().value(i),
            TimeUnit::Microsecond => a.as_primitive::<DurationMicrosecondType>().value(i),
            TimeUnit::Nanosecond => a.as_primitive::<DurationNanosecondType>().value(i),
        }
        .into()),
        DataType::Interval(verne_sql::arrow::datatypes::IntervalUnit::YearMonth) => {
            num(a.as_primitive::<IntervalYearMonthType>().value(i).into())
        }
        DataType::Float16 => Some(SortKey::float(
            a.as_primitive::<Float16Type>().value(i).to_f64(),
        )),
        DataType::Float32 => Some(SortKey::float(
            a.as_primitive::<Float32Type>().value(i).into(),
        )),
        DataType::Float64 => Some(SortKey::float(a.as_primitive::<Float64Type>().value(i))),
        DataType::Utf8 => Some(SortKey::Text(a.as_string::<i32>().value(i).to_owned())),
        DataType::LargeUtf8 => Some(SortKey::Text(a.as_string::<i64>().value(i).to_owned())),
        DataType::Utf8View => Some(SortKey::Text(a.as_string_view().value(i).to_owned())),
        _ => None,
    }
}

/// Cells come as the SQL view shows them; a null cell is the text `NULL`, and one of the row's
/// [`RowSource::faint`] columns.
impl RowSource for SqlResult {
    fn columns(&self) -> Vec<ColumnSpec> {
        // The first text column takes the width the others leave.
        let flex = self.fmts.iter().position(|f| *f == Fmt::Text);
        self.schema
            .fields()
            .iter()
            .zip(&self.fmts)
            .enumerate()
            .map(|(i, (f, fmt))| {
                let text = *fmt == Fmt::Text;
                ColumnSpec {
                    name: f.name().clone().into(),
                    width: if text { 200. } else { 120. },
                    kind: if text { ColKind::Text } else { ColKind::Number },
                    flex: flex == Some(i),
                }
            })
            .collect()
    }

    fn row_count(&self) -> u64 {
        self.total
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        self.format(rows).cells
    }

    fn faint(&self, row: u64) -> Vec<u32> {
        let Some((batch, i)) = self.locate(row) else {
            return Vec::new();
        };
        (0..)
            .zip(batch.columns())
            .filter(|(_, a)| a.is_null(i))
            .map(|(c, _)| c)
            .collect()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        match &self.order {
            Some(o) => o.get(usize::try_from(row).ok()?).copied(),
            None => u32::try_from(row).ok(),
        }
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        match &self.order {
            Some(o) => o.iter().position(|&i| i == key).map(|p| p as u64),
            None => (u64::from(key) < self.total).then_some(u64::from(key)),
        }
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = self.id_at(row)?;
        self.heap
            .with(|q| (id < q.index.objects).then(|| target_in(q, id)))
            .ok()
            .flatten()
    }

    fn sortable(&self, col: usize) -> bool {
        self.schema
            .fields()
            .get(col)
            .is_some_and(|f| sorts(f.data_type()))
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.sorted
    }

    #[cfg(not(target_family = "wasm"))]
    fn ordered(&self) -> bool {
        self.ordered
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        let (batch, i) = self.locate(row)?;
        key_at(batch.columns().get(col)?.as_ref(), i)
    }

    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        // The batches are shared; only the order is new.
        let mut sorted = Self {
            heap: Arc::clone(&self.heap),
            schema: Arc::clone(&self.schema),
            fmts: self.fmts.clone(),
            batches: self.batches.clone(),
            starts: self.starts.clone(),
            total: self.total,
            id_col: self.id_col,
            order: None,
            sorted: None,
            #[cfg(not(target_family = "wasm"))]
            ordered: self.ordered,
        };
        sorted.sort(col, descending).then_some(sorted)
    }
}

/// Memory the browser's sessions may hold for sorts, joins and aggregations (`DataFusion`'s
/// pool): past it the query fails. The worker has 4 GiB of address space, most of it the
/// index.
#[cfg(target_family = "wasm")]
const WEB_SQL_MEMORY: u64 = 256 << 20;

/// The session a heap's queries run in: as `verne sql` opens one over its index folder, or
/// over the index in memory when the heap has no folder (always in the browser).
pub(crate) fn open_session(heap: &Arc<Heap>) -> Result<Sql, String> {
    #[cfg(not(target_family = "wasm"))]
    if let Some(dir) = heap.run.index_dir.as_deref() {
        return open_stored(heap, dir);
    }
    let opts = options(heap, None);
    Sql::open_memory(Arc::clone(heap) as Arc<dyn SessionOwner>, &opts).map_err(|e| e.to_string())
}

/// A session over the index folder `dir` of `heap`.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn open_stored(heap: &Heap, dir: &Path) -> Result<Sql, String> {
    let index = verne_index::disk::StoredIndex::open(dir).map_err(|e| e.to_string())?;
    let root = dir.parent().unwrap_or(dir);
    let opts = options(heap, Some(root.join("sql-scratch")));
    Sql::open(Arc::new(index), &opts).map_err(|e| e.to_string())
}

/// A session's settings, the one place that decides them: the dump, and natively the
/// configured threads and memory budget; spill files only under `scratch` (a stored index's
/// root), so a session over the index in memory writes nothing (a query past the budget fails).
/// In the browser: one thread, [`WEB_SQL_MEMORY`], no spilling.
fn options(heap: &Heap, scratch: Option<PathBuf>) -> Options {
    let mut opts = Options::without_spilling();
    opts.scratch_dir = scratch;
    opts.dump = Some(heap.session.source_arc());
    #[cfg(not(target_family = "wasm"))]
    {
        opts.threads = query_threads();
        let budget = verne_store::config::Config::load()
            .unwrap_or_default()
            .memory_budget
            .resolve();
        opts.memory_limit = (budget != u64::MAX).then_some(budget);
    }
    #[cfg(target_family = "wasm")]
    {
        opts.threads = 1;
        opts.memory_limit = Some(WEB_SQL_MEMORY);
    }
    opts
}

/// A query's error as the app says it. The CLI's advice for the full stage names its flags;
/// here the stage is built in the background.
pub(crate) fn error_text(e: &SqlError) -> String {
    match e {
        SqlError::NeedsFull { what } => format!(
            "{what} needs the full stage (dominators, retained sizes, reachability), which is \
             still being built: run the query again once it is there"
        ),
        e => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::group_number;

    #[test]
    fn numbers_are_grouped_as_in_the_other_tables() {
        assert_eq!(group_number("1234567"), "1,234,567");
        assert_eq!(group_number("-1234"), "-1,234");
        assert_eq!(group_number("1234.5"), "1,234.5");
        assert_eq!(group_number("12"), "12");
        assert_eq!(group_number("NaN"), "NaN");
        assert_eq!(group_number("1e30"), "1e30");
    }
}

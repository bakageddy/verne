//! The SQL view: a query over the dump's index (`verne-sql`, the engine of `verne sql`), its
//! result as a table, and the schema to pick names from.
//!
//! The query runs on `verne-sql`'s own runtime ([`Sql::start`]); this view awaits its parts on
//! the UI thread's executor, which only receives them: the schema first, then the batches as
//! they are made, up to the row limit. Dropping the task that awaits them (Cancel, a new query,
//! closing the tab) drops the query, which stops it as the CLI's timeout does.
//!
//! What is held: the Arrow batches of the result, at most [`MAX_LIMIT`] rows (batches that
//! point into the index's mappings stay there; a batch that is a small window on a large
//! buffer is compacted so the buffer can go). Cells are formatted for the rows on screen only.
//! The query text is kept per dump for the session ([`Texts`]), in memory only.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use verne_sql::arrow::array::{Array, ArrayRef, AsArray as _, RecordBatch};
use verne_sql::arrow::compute::{SortOptions, concat, concat_batches, sort_to_indices};
use verne_sql::arrow::datatypes::{DataType, SchemaRef};
use verne_sql::arrow::util::display::{ArrayFormatter, FormatOptions};
use verne_sql::schema::{EXAMPLES, FUNCTIONS, TABLES};
use verne_sql::{Error as SqlError, Options, Part, Sql};

use crate::adapter::Heap;
use crate::format::{group_digits, seconds};
use crate::objects::target_in;
use crate::open::query_threads;
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::style::{RADIUS, TEXT_MD, TEXT_SM, heading, pal, sp};
use crate::ui::views::{chip, toolbar};
use crate::ui::vtable::{
    Anchor, ColKind, ColumnSpec, Row, RowKey, SortKey, TableModel, Target, VTable,
};

/// Rows kept when the limit field is left alone.
pub(crate) const DEFAULT_LIMIT: u64 = 10_000;
/// The most rows a result keeps, whatever the field says: memory stays bounded.
pub(crate) const MAX_LIMIT: u64 = 100_000;
/// Height of the query editor.
const EDITOR_H: f32 = 132.;
/// Width of the schema list.
const SCHEMA_W: f32 = 300.;

/// The query texts of the session, per dump (in memory only).
#[derive(Default)]
struct Texts(HashMap<PathBuf, String>);

impl Global for Texts {}

fn saved_text(path: &Path, cx: &App) -> Option<String> {
    cx.try_global::<Texts>()?.0.get(path).cloned()
}

// ---- the result ----

/// How a column's cells are formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fmt {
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

/// The text of the rows on screen, with which cells are null.
struct Shown {
    rows: Range<u64>,
    cells: Vec<Row>,
    nulls: Vec<Box<[bool]>>,
}

/// A query's result: its batches as they came, in the order a header click asked for.
pub(crate) struct SqlRows {
    heap: Arc<Heap>,
    schema: SchemaRef,
    fmts: Vec<Fmt>,
    batches: Vec<RecordBatch>,
    /// The first row of each batch.
    starts: Vec<u64>,
    total: u64,
    /// The `id` column: its rows stand for objects.
    id_col: Option<usize>,
    /// Rows in display order (indexes into all rows), once sorted.
    order: Option<Vec<u32>>,
    /// The order the rows are in: (column, descending).
    pub sorted: Option<(usize, bool)>,
    shown: Option<Shown>,
}

impl SqlRows {
    fn new(heap: Arc<Heap>, schema: SchemaRef) -> Self {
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
            shown: None,
        }
    }

    /// Adds a batch (in [`VTable::mutate`]); a sorted result is sorted again with it.
    fn push(&mut self, batch: RecordBatch) {
        let n = batch.num_rows() as u64;
        self.starts.push(self.total);
        self.total += n;
        self.batches.push(compact(batch));
        self.shown = None;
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
    fn sort(&mut self, col: usize, descending: bool) -> bool {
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
                self.shown = None;
                true
            }
            Err(_) => false,
        }
    }

    /// Formats the rows `rows` (the ones on screen).
    fn format(&self, rows: Range<u64>) -> Shown {
        let opts = FormatOptions::default();
        let mut cells = Vec::new();
        let mut nulls = Vec::new();
        for r in rows.clone() {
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
        Shown { rows, cells, nulls }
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

    /// Column widths from the names and the first rows' texts.
    fn widths(&self) -> Vec<f32> {
        let first = self.format(0..self.total.min(200));
        (0..self.schema.fields().len())
            .map(|c| {
                let name = self.schema.field(c).name().chars().count();
                let longest = first
                    .cells
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(name);
                #[allow(clippy::cast_precision_loss)] // a few hundred characters at most
                let w = longest as f32 * 7.5 + 2. * sp::M + sp::XL;
                let max = if self.fmts.get(c) == Some(&Fmt::Text) {
                    320.
                } else {
                    220.
                };
                w.clamp(80., max)
            })
            .collect()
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

impl TableModel for SqlRows {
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

    fn cells(&self, row: u64) -> Option<&[SharedString]> {
        let s = self.shown.as_ref()?;
        let i = usize::try_from(row.checked_sub(s.rows.start)?).ok()?;
        s.cells.get(i).map(|r| &r[..])
    }

    fn faint(&self, row: u64, col: usize) -> bool {
        let Some(s) = &self.shown else { return false };
        row.checked_sub(s.rows.start)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| s.nulls.get(i))
            .and_then(|n| n.get(col))
            .copied()
            .unwrap_or(false)
    }

    fn rows_needed(&mut self, rows: Range<u64>, _cx: &mut Context<VTable<Self>>) {
        if self.shown.as_ref().is_none_or(|s| s.rows != rows) {
            self.shown = Some(self.format(rows));
        }
    }

    fn row_key(&self, row: u64) -> Option<RowKey> {
        let i = match &self.order {
            Some(o) => *o.get(usize::try_from(row).ok()?)?,
            None => u32::try_from(row).ok()?,
        };
        Some(vec![i])
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        let k = *key.first()?;
        match &self.order {
            Some(o) => o.iter().position(|&i| i == k).map(|p| p as u64),
            None => (u64::from(k) < self.total).then_some(u64::from(k)),
        }
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = self.id_at(row)?;
        self.heap
            .with(|q| (id < q.index.objects).then(|| target_in(q, id)))
            .ok()
            .flatten()
    }

    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        // A failed sort keeps the order the rows were in, which `sort_order` reports.
        self.sort(col, descending);
        cx.notify();
        true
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

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        let (batch, i) = self.locate(row)?;
        key_at(batch.columns().get(col)?.as_ref(), i)
    }

    fn reformat(&mut self) {
        self.shown = None;
    }
}

pub(crate) type SqlTable = VTable<SqlRows>;

// ---- the view ----

/// Where the query stands.
#[derive(Debug, Clone)]
pub(crate) enum Status {
    /// Nothing run yet.
    Idle,
    /// Opening the index's SQL session (the first query).
    Opening {
        since: Instant,
    },
    Running {
        since: Instant,
        rows: u64,
    },
    Done {
        rows: u64,
        seconds: f64,
        /// The row limit, when it cut the result.
        cut_at: Option<u64>,
    },
    Cancelled {
        rows: u64,
        seconds: f64,
    },
    Failed(SharedString),
}

pub(crate) struct SqlView {
    state: Entity<DumpState>,
    pub editor: Entity<TextareaState>,
    pub limit_input: Entity<InputState>,
    /// The session over the heap it was opened for (a new one with the full stage).
    sql: Option<(Arc<Heap>, Arc<Sql>)>,
    /// Awaits the running query's parts; dropping it stops the query.
    task: Option<Task<()>>,
    pub status: Status,
    /// Said next to the status: the limit was capped, the field was not a number.
    pub limit_note: Option<SharedString>,
    pub result: Option<Entity<SqlTable>>,
    pub show_schema: bool,
    /// Tables whose columns the schema list shows.
    open_tables: Vec<&'static str>,
    generation: u64,
    dump: PathBuf,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    let dump = state.read(cx).heap.run.path.clone();
    let text = saved_text(&dump, cx).unwrap_or_default();
    Rc::new(cx.new(|cx| {
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("SELECT class_name(class_id) AS class, count(*) AS objects FROM objects GROUP BY 1 ORDER BY 2 DESC (Ctrl+Enter runs)")
                .default_value(text)
        });
        let limit_input =
            cx.new(|cx| InputState::new(window, cx).default_value(DEFAULT_LIMIT.to_string()));
        let subs = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this: &mut SqlView, s, e: &InputEvent, _, cx| match e {
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => this.run(cx),
                    InputEvent::Change => {
                        let text = s.read(cx).value().to_string();
                        cx.default_global::<Texts>().0.insert(this.dump.clone(), text);
                    }
                    _ => {}
                },
            ),
            cx.subscribe(
                &limit_input,
                |this: &mut SqlView, _, e: &InputEvent, cx| {
                    if let InputEvent::PressEnter { .. } = e {
                        this.run(cx);
                    }
                },
            ),
        ];
        // The editor has the keys once the tab is shown (the workspace focuses it after this).
        let focus = editor.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        SqlView {
            state,
            editor,
            limit_input,
            sql: None,
            task: None,
            status: Status::Idle,
            limit_note: None,
            result: None,
            show_schema: true,
            open_tables: Vec::new(),
            generation: 0,
            dump,
            _subs: subs,
        }
    }))
}

/// A session over `heap`'s index folder, as `verne sql` opens one: the configured threads and
/// memory budget, spill files under the index root.
fn open_sql(heap: &Heap) -> Result<Sql, String> {
    let Some(dir) = heap.run.index_dir.as_deref() else {
        return Err(
            "SQL reads the dump's index folder; this run indexed the dump in memory".to_owned(),
        );
    };
    let index = verne_index::disk::StoredIndex::open(dir).map_err(|e| e.to_string())?;
    let root = dir.parent().unwrap_or(dir);
    let mut opts = Options::new(root.join("sql-scratch"));
    opts.dump = Some(heap.session.source_arc());
    opts.threads = query_threads();
    let budget = verne_store::config::Config::load()
        .unwrap_or_default()
        .memory_budget
        .resolve();
    opts.memory_limit = (budget != u64::MAX).then_some(budget);
    Sql::open(Arc::new(index), &opts).map_err(|e| e.to_string())
}

/// A query's error as the view says it. The CLI's advice for the full stage names its flags;
/// here the stage is built in the background.
fn error_text(e: &SqlError) -> String {
    match e {
        SqlError::NeedsFull { what } => format!(
            "{what} needs the full stage (dominators, retained sizes, reachability), which is \
             still being built: run the query again once it is there"
        ),
        e => e.to_string(),
    }
}

impl SqlView {
    /// The query in the editor, as `verne sql` reads one: trimmed, without a final `;`.
    pub(crate) fn query_text(&self, cx: &App) -> String {
        let text = self.editor.read(cx).value();
        text.trim().trim_end_matches(';').trim().to_owned()
    }

    /// The row limit from its field, capped at [`MAX_LIMIT`].
    fn limit(&mut self, cx: &App) -> Result<u64, String> {
        let raw = self.limit_input.read(cx).value();
        let digits: String = raw
            .chars()
            .filter(|c| !matches!(c, ',' | '_' | ' '))
            .collect();
        match digits.parse::<u64>() {
            Ok(0) | Err(_) => Err(format!(
                "The row limit is a number from 1 to {}",
                group_digits(MAX_LIMIT)
            )),
            Ok(n) if n > MAX_LIMIT => {
                self.limit_note = Some(
                    format!(
                        "at most {} rows are kept, so memory stays bounded",
                        group_digits(MAX_LIMIT)
                    )
                    .into(),
                );
                Ok(MAX_LIMIT)
            }
            Ok(n) => Ok(n),
        }
    }

    pub(crate) fn running(&self) -> bool {
        matches!(self.status, Status::Running { .. } | Status::Opening { .. })
    }

    /// The session queries run in, once opened.
    pub(crate) fn session(&self) -> Option<&Arc<Sql>> {
        self.sql.as_ref().map(|(_, s)| s)
    }

    /// Sets the editor's text (the self-check, the shots tour).
    pub(crate) fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| {
            e.set_value(SharedString::from(text.to_owned()), window, cx);
        });
        cx.default_global::<Texts>()
            .0
            .insert(self.dump.clone(), text.to_owned());
    }

    /// Runs the editor's query (the one running is stopped).
    pub(crate) fn run(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.generation += 1;
        self.limit_note = None;
        let text = self.query_text(cx);
        if text.is_empty() {
            self.status = Status::Failed("The query is empty".into());
            cx.emit(BodyEvent::Changed);
            cx.notify();
            return;
        }
        let limit = match self.limit(cx) {
            Ok(n) => n,
            Err(e) => {
                self.status = Status::Failed(e.into());
                cx.emit(BodyEvent::Changed);
                cx.notify();
                return;
            }
        };
        let heap = self.state.read(cx).heap.clone();
        let generation = self.generation;
        let since = Instant::now();
        let session = self
            .sql
            .as_ref()
            .filter(|(h, _)| Arc::ptr_eq(h, &heap))
            .map(|(_, s)| s.clone());
        let opening = if let Some(s) = session.clone() {
            Task::ready(Ok(s))
        } else {
            let h = heap.clone();
            let t = platform::background(cx, move || open_sql(&h).map(Arc::new));
            cx.spawn(async move |_, _| t.await)
        };
        self.status = if session.is_some() {
            Status::Running { since, rows: 0 }
        } else {
            Status::Opening { since }
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let sql = match opening.await {
                Ok(s) => s,
                Err(e) => {
                    let _ = this.update(cx, |v, cx| v.failed(generation, e.into(), cx));
                    return;
                }
            };
            let mut rows = sql.start(&text, Some(limit));
            let keep = Arc::clone(&sql);
            let ok = this.update(cx, |v, cx| {
                v.sql = Some((heap, keep));
                v.status = Status::Running { since, rows: 0 };
                cx.notify();
            });
            if ok.is_err() {
                return;
            }
            while let Some(part) = rows.next().await {
                let ok = this.update(cx, |v, cx| v.on_part(generation, part, cx));
                if !ok.unwrap_or(false) {
                    return;
                }
            }
            let (n, truncated) = (rows.rows(), rows.truncated());
            let _ = this.update(cx, |v, cx| {
                if v.generation != generation {
                    return;
                }
                v.status = Status::Done {
                    rows: n,
                    seconds: since.elapsed().as_secs_f64(),
                    cut_at: truncated.then_some(limit),
                };
                v.task = None;
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
            // The session lives as long as its query (the view may have let it go).
            drop(sql);
        }));
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }

    fn failed(&mut self, generation: u64, message: SharedString, cx: &mut Context<Self>) {
        if self.generation != generation {
            return;
        }
        self.status = Status::Failed(message);
        self.task = None;
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }

    /// A part of the running query's result; `false` stops awaiting it.
    fn on_part(
        &mut self,
        generation: u64,
        part: Result<Part, SqlError>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.generation != generation {
            return false;
        }
        match part {
            Err(e) => {
                self.failed(generation, error_text(&e).into(), cx);
                false
            }
            Ok(Part::Schema(schema)) => {
                // The query planned: its (empty) result replaces the last one.
                let heap = self.state.read(cx).heap.clone();
                let table = cx.new(|cx| VTable::new(SqlRows::new(heap, schema), cx));
                forward_objects(&table, cx).detach();
                self.result = Some(table);
                cx.notify();
                true
            }
            Ok(Part::Batch(batch)) => {
                let n = batch.num_rows() as u64;
                if let Status::Running { rows, .. } = &mut self.status {
                    *rows += n;
                }
                if let Some(t) = &self.result {
                    t.update(cx, |t, cx| {
                        let first = t.model.total == 0;
                        t.mutate(Anchor::Keep, cx, |m, _| m.push(batch));
                        if first {
                            t.widths = t.model.widths();
                        }
                    });
                }
                cx.notify();
                true
            }
        }
    }

    /// Stops the running query; the rows that came stay.
    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.running() {
            return;
        }
        self.task = None;
        self.generation += 1;
        let (rows, since) = match self.status {
            Status::Running { rows, since } => (rows, since),
            Status::Opening { since } => (0, since),
            _ => (0, Instant::now()),
        };
        self.status = Status::Cancelled {
            rows,
            seconds: since.elapsed().as_secs_f64(),
        };
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }

    /// Puts `text` in the editor at the caret, or replaces the query with an example.
    fn insert(
        &mut self,
        text: &'static str,
        whole: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |e, cx| {
            if whole {
                e.replace_all(text, window, cx);
            } else {
                e.insert(text, window, cx);
            }
            e.focus(window, cx);
        });
    }

    pub(crate) fn table_entity(&self) -> Option<&Entity<SqlTable>> {
        self.result.as_ref()
    }

    /// The status line's text.
    pub(crate) fn status_text(&self) -> String {
        match &self.status {
            Status::Idle => format!(
                "Ctrl+Enter runs the query. Results keep at most {} rows; rows with an id column open in the object panel",
                group_digits(MAX_LIMIT)
            ),
            Status::Opening { since } => format!(
                "Opening the index for SQL\u{2026} {}",
                seconds(since.elapsed().as_secs_f64())
            ),
            Status::Running { since, rows } => format!(
                "Running\u{2026} {}, {} rows so far",
                seconds(since.elapsed().as_secs_f64()),
                group_digits(*rows)
            ),
            Status::Done {
                rows,
                seconds: s,
                cut_at,
            } => {
                let mut t = format!(
                    "{} row{} in {}",
                    group_digits(*rows),
                    if *rows == 1 { "" } else { "s" },
                    seconds(*s)
                );
                if let Some(l) = cut_at {
                    let _ = write!(
                        t,
                        "; cut at the row limit of {}: the result has more",
                        group_digits(*l)
                    );
                }
                t
            }
            Status::Cancelled { rows, seconds: s } => format!(
                "Cancelled after {}; the {} rows that came are shown",
                seconds(*s),
                group_digits(*rows)
            ),
            Status::Failed(e) => e.to_string(),
        }
    }

    #[allow(clippy::too_many_lines)] // one list: tables, functions, examples
    fn render_schema(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let full = self.state.read(cx).heap.has_full();
        let tag = move |needs_full: bool| {
            (needs_full && !full).then(|| {
                div()
                    .text_size(px(TEXT_SM))
                    .text_color(p.text_faint)
                    .child("full stage")
            })
        };
        let item = |id: SharedString, text: SharedString| {
            h_flex()
                .id(id)
                .px(px(sp::M))
                .py(px(sp::XS))
                .gap(px(sp::S))
                .rounded(px(RADIUS))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(text),
                )
        };
        let section = |title: &'static str| {
            div()
                .pt(px(sp::L))
                .pb(px(sp::XS))
                .px(px(sp::M))
                .child(heading(title, p))
        };
        let mut list = v_flex()
            .id("sql-schema")
            .size_full()
            .overflow_y_scroll()
            .p(px(sp::S))
            .text_size(px(TEXT_SM))
            .font_family(mono)
            .child(section("Tables"));
        for t in TABLES {
            let open = self.open_tables.contains(&t.name);
            list = list.child(
                h_flex()
                    .child(
                        div()
                            .id(SharedString::from(format!("sql-open-{}", t.name)))
                            .w(px(sp::XL))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .text_color(p.text_faint)
                            .child(
                                Icon::new(if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(12.)),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(i) = this.open_tables.iter().position(|n| *n == t.name)
                                {
                                    this.open_tables.remove(i);
                                } else {
                                    this.open_tables.push(t.name);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        item(format!("sql-table-{}", t.name).into(), t.name.into())
                            .flex_1()
                            .children(tag(t.full))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert(t.name, false, window, cx);
                            })),
                    ),
            );
            if open {
                for c in t.columns {
                    let label: SharedString = format!("{} {}", c.name, c.ty).into();
                    list = list.child(
                        item(format!("sql-col-{}-{}", t.name, c.name).into(), label)
                            .ml(px(sp::XL + sp::M))
                            .text_color(p.text_muted)
                            .children(tag(c.full))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert(c.name, false, window, cx);
                            })),
                    );
                }
            }
        }
        for (title, table) in [("Table functions", true), ("Functions", false)] {
            list = list.child(section(title));
            for f in FUNCTIONS.iter().filter(|f| f.table == table) {
                list = list.child(
                    item(format!("sql-fn-{}", f.name).into(), f.signature.into())
                        .children(tag(f.full))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.insert(f.name, false, window, cx);
                        })),
                );
            }
        }
        list = list.child(section("Examples"));
        for (i, e) in EXAMPLES.iter().enumerate() {
            list = list.child(
                item(format!("sql-example-{i}").into(), e.question.into())
                    .font_family(cx.theme().font_family.clone())
                    .children(tag(e.full))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.insert(e.sql, true, window, cx);
                    })),
            );
        }
        div()
            .w(px(SCHEMA_W))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(list)
    }
}

impl EventEmitter<BodyEvent> for SqlView {}

impl Body for SqlView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.result
            .as_ref()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.running().then(|| "Running the query".into())
    }

    fn set_heap(&mut self, _heap: Arc<Heap>, _: &mut Window, _: &mut Context<Self>) {
        // The next query opens a session over the full stage; a running one keeps its own.
        self.sql = None;
    }

    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.editor.update(cx, |s, cx| s.focus(window, cx));
        true
    }
}

impl Render for SqlView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let running = self.running();
        let failed = matches!(self.status, Status::Failed(_));
        let mut status = self.status_text();
        if let Some(n) = &self.limit_note {
            let _ = write!(status, " ({n})");
        }
        let body = match &self.result {
            Some(t) => t.clone().into_any_element(),
            None => crate::ui::style::centred_state(
                crate::ui::style::StateTone::Empty,
                "SQL over this dump",
                Some(
                    "Write a query over the tables on the right and press Ctrl+Enter. It is the engine of `verne sql`: the same tables, functions and answers."
                        .into(),
                ),
                None,
                p,
            )
            .into_any_element(),
        };
        let show_schema = self.show_schema;
        let main = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                toolbar(cx)
                    .child(if running {
                        Button::new("sql-cancel")
                            .label("Cancel")
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
                            .into_any_element()
                    } else {
                        Button::new("sql-run")
                            .primary()
                            .label("Run")
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.run(cx)))
                            .into_any_element()
                    })
                    .child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .child("Rows at most"),
                    )
                    .child(
                        div()
                            .w(px(96.))
                            .child(Input::new(&self.limit_input).small()),
                    )
                    .child(div().flex_1())
                    .child(
                        chip("sql-schema-toggle", "Schema", show_schema, cx).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.show_schema = !show_schema;
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .p(px(sp::M))
                    .border_b_1()
                    .border_color(p.border)
                    .font_family(mono)
                    .text_size(px(TEXT_MD))
                    .child(Textarea::new(&self.editor).h(px(EDITOR_H))),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(sp::L))
                    .py(px(sp::S))
                    .text_size(px(TEXT_SM))
                    .text_color(if failed { p.danger } else { p.text_muted })
                    // An error is read whole; the other states fit one line.
                    .when(!failed, |d| d.overflow_hidden().text_ellipsis().whitespace_nowrap())
                    .child(status),
            )
            .child(div().flex_1().min_h_0().child(body));
        h_flex()
            .size_full()
            .child(main)
            .when(show_schema, |d| d.child(self.render_schema(cx)))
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

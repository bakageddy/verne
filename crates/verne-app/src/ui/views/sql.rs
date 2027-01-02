//! The SQL view: a query over the dump's index (`verne-sql`, the engine of `verne sql`), its
//! result as a table, and the schema to pick names from.
//!
//! With the index in this process the query runs on `verne-sql`'s own runtime ([`Sql::start`]);
//! this view awaits its parts on the UI thread's executor, which only receives them: the schema
//! first, then the batches as they are made, up to the row limit. With the index behind a server
//! the query runs there ([`RemoteQuery`]): the view hears the rows so far while it runs, and
//! pages through its result once it ended. Dropping the task that awaits either (Cancel, a new
//! query, closing the tab) drops the query, which stops it as the CLI's timeout does.
//!
//! What is held: the Arrow batches of the result, at most [`MAX_LIMIT`] rows (batches that
//! point into the index's mappings stay there; a batch that is a small window on a large
//! buffer is compacted so the buffer can go). Cells are formatted for the rows on screen only.
//! The query text is kept per dump for the session ([`Texts`]), in memory only.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use web_time::Instant;

use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use verne_sql::arrow::array::RecordBatch;
use verne_sql::arrow::datatypes::SchemaRef;
use verne_sql::schema::{EXAMPLES, FUNCTIONS, TABLES};
use verne_sql::{Error as SqlError, Part, Sql};

use crate::adapter::Heap;
use crate::data::{Data, Src};
use crate::format::{group_digits, seconds};
use crate::platform;
use crate::remote::client::{Client, FinishedQuery, RemoteQuery};
pub(crate) use crate::sql_result::MAX_LIMIT;
use crate::sql_result::{Fmt, Formatted, SqlResult, error_text};
#[cfg(not(target_family = "wasm"))]
use crate::sql_result::{open_session, open_stored};
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::paged::{PagedModel, RowSource};
use crate::ui::registry::Arg;
use crate::ui::style::{RADIUS, TEXT_MD, TEXT_SM, heading, pal, sp};
use crate::ui::views::{chip, toolbar};
use crate::ui::vtable::{Anchor, ColumnSpec, Row, RowKey, SortKey, TableModel, Target, VTable};

/// Rows kept when the limit field is left alone.
pub(crate) const DEFAULT_LIMIT: u64 = 10_000;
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

/// The text of the rows on screen, with which cells are null.
struct Shown {
    rows: Range<u64>,
    cells: Vec<Row>,
    nulls: Vec<Box<[bool]>>,
}

/// A query's result as the table's model: the [`SqlResult`] and the rows on screen.
pub(crate) struct SqlRows {
    result: SqlResult,
    shown: Option<Shown>,
}

impl Deref for SqlRows {
    type Target = SqlResult;

    fn deref(&self) -> &SqlResult {
        &self.result
    }
}

impl SqlRows {
    fn new(heap: Arc<Heap>, schema: SchemaRef) -> Self {
        Self {
            result: SqlResult::new(heap, schema),
            shown: None,
        }
    }

    /// Adds a batch (in [`VTable::mutate`]); a sorted result is sorted again with it.
    fn push(&mut self, batch: RecordBatch) {
        self.result.push(batch);
        self.shown = None;
    }

    /// Sorts all rows by `col` (see [`SqlResult::sort`]).
    fn sort(&mut self, col: usize, descending: bool) -> bool {
        let sorted = self.result.sort(col, descending);
        if sorted {
            self.shown = None;
        }
        sorted
    }

    /// Formats the rows `rows` (the ones on screen).
    fn format(&self, rows: Range<u64>) -> Shown {
        let Formatted { cells, nulls } = self.result.format(rows.clone());
        Shown { rows, cells, nulls }
    }

    /// Column widths from the names and the first rows' texts.
    fn widths(&self) -> Vec<f32> {
        let first = self.format(0..self.total.min(200));
        (0..self.schema().fields().len())
            .map(|c| {
                let name = self.schema().field(c).name().chars().count();
                let longest = first
                    .cells
                    .iter()
                    .filter_map(|r| r.cells.get(c))
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(name);
                #[allow(clippy::cast_precision_loss)] // a few hundred characters at most
                let w = longest as f32 * 7.5 + 2. * sp::M + sp::XL;
                let max = if self.fmt(c) == Some(Fmt::Text) {
                    320.
                } else {
                    220.
                };
                w.clamp(80., max)
            })
            .collect()
    }
}

impl TableModel for SqlRows {
    fn columns(&self) -> Vec<ColumnSpec> {
        RowSource::columns(&self.result)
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
        Some(vec![RowSource::row_key(&self.result, row)?])
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        RowSource::row_of_key(&self.result, *key.first()?)
    }

    fn target(&self, row: u64) -> Option<Target> {
        RowSource::target(&self.result, row)
    }

    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        // A failed sort keeps the order the rows were in, which `sort_order` reports.
        self.sort(col, descending);
        cx.notify();
        true
    }

    fn sortable(&self, col: usize) -> bool {
        RowSource::sortable(&self.result, col)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.sorted
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        RowSource::sort_key(&self.result, row, col)
    }

    fn reformat(&mut self) {
        self.shown = None;
    }
}
pub(crate) type SqlTable = VTable<SqlRows>;
/// A finished query's rows on a server, paged through.
pub(crate) type RemoteSqlTable = VTable<PagedModel<SqlResult>>;

/// The result's table: a query's own rows, or a finished query's rows on a server.
pub(crate) enum ResultTable {
    Direct(Entity<SqlTable>),
    Remote {
        table: Entity<RemoteSqlTable>,
        /// Bytes of the batches the server holds for it.
        held_bytes: u64,
    },
}

impl ResultTable {
    fn any(&self) -> Rc<dyn AnyTable> {
        match self {
            Self::Direct(t) => Rc::new(t.clone()),
            Self::Remote { table, .. } => Rc::new(table.clone()),
        }
    }

    fn element(&self) -> AnyElement {
        match self {
            Self::Direct(t) => t.clone().into_any_element(),
            Self::Remote { table, .. } => table.clone().into_any_element(),
        }
    }
}

/// Whether `text` orders its rows: an `ORDER BY` outside parentheses and quotes.
#[cfg(not(target_family = "wasm"))]
fn orders_rows(text: &str) -> bool {
    let mut depth = 0_u32;
    let mut quote = None;
    let top: String = text
        .chars()
        .map(|c| {
            match (quote, c) {
                (Some(q), _) if c == q => quote = None,
                (None, '\'' | '"') => quote = Some(c),
                (None, '(') => depth += 1,
                (None, ')') => depth = depth.saturating_sub(1),
                (None, _) if depth == 0 => return c.to_ascii_lowercase(),
                _ => {}
            }
            ' '
        })
        .collect();
    let words: Vec<&str> = top.split_whitespace().collect();
    words.windows(2).any(|w| w == ["order", "by"])
}

/// `text` run in `sql` and collected: the direct twin of a remote query's result.
#[cfg(not(target_family = "wasm"))]
async fn collect(sql: &Sql, heap: &Arc<Heap>, text: &str, limit: u64) -> Result<SqlResult, String> {
    let mut rows = sql.start(text, Some(limit));
    let mut result = None;
    while let Some(part) = rows.next().await {
        match part.map_err(|e| error_text(&e))? {
            Part::Schema(schema) => result = Some(SqlResult::new(Arc::clone(heap), schema)),
            Part::Batch(batch) => {
                if let Some(r) = &mut result {
                    r.push(batch);
                }
            }
        }
    }
    let mut result = result.ok_or("the query gave no schema")?;
    result.ordered = orders_rows(text) || result.total <= 1;
    Ok(result)
}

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
        /// Whether the rows that came are shown (a server's are not, as the query did not end).
        shown: bool,
    },
    Failed(SharedString),
}

pub(crate) struct SqlView {
    state: Entity<DumpState>,
    pub editor: Entity<TextareaState>,
    pub limit_input: Entity<InputState>,
    /// The session over the heap it was opened for (a new one with the full stage): the
    /// queries' own, or natively with a server the direct twins'.
    sql: Option<(Arc<Heap>, Arc<Sql>)>,
    /// Awaits the running query's parts; dropping it stops the query.
    task: Option<Task<()>>,
    pub status: Status,
    /// Said next to the status: the limit was capped, the field was not a number.
    pub limit_note: Option<SharedString>,
    pub result: Option<ResultTable>,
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
    let dump = state.read(cx).info.run.path.clone();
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
#[cfg(not(target_family = "wasm"))]
fn open_sql(heap: &Heap) -> Result<Sql, String> {
    let Some(dir) = heap.run.index_dir.as_deref() else {
        return Err(
            "SQL reads the dump's index folder; this run indexed the dump in memory".to_owned(),
        );
    };
    open_stored(heap, dir)
}

/// The browser has no index folder; its worker runs SQL over the in-memory index.
#[cfg(target_family = "wasm")]
fn open_sql(_heap: &Heap) -> Result<Sql, String> {
    Err("the SQL view is not in the browser yet".to_owned())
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
        let since = Instant::now();
        match self.state.read(cx).data.clone() {
            Data::Direct(heap, _) => self.run_direct(heap, text, limit, since, cx),
            Data::Remote {
                client,
                #[cfg(not(target_family = "wasm"))]
                heap,
                ..
            } => {
                #[cfg(not(target_family = "wasm"))]
                self.run_remote(&client, heap, text, limit, since, cx);
                #[cfg(target_family = "wasm")]
                self.run_remote(&client, text, limit, since, cx);
            }
        }
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }

    /// The open session over `heap`, if any.
    fn session_over(&self, heap: &Arc<Heap>) -> Option<Arc<Sql>> {
        self.sql
            .as_ref()
            .filter(|(h, _)| Arc::ptr_eq(h, heap))
            .map(|(_, s)| s.clone())
    }

    /// Runs `text` in this process's session over `heap`, the parts arriving in the table.
    fn run_direct(
        &mut self,
        heap: Arc<Heap>,
        text: String,
        limit: u64,
        since: Instant,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let session = self.session_over(&heap);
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
            let keep = (Arc::clone(&heap), Arc::clone(&sql));
            let ok = this.update(cx, |v, cx| {
                v.sql = Some(keep);
                v.status = Status::Running { since, rows: 0 };
                cx.notify();
            });
            if ok.is_err() {
                return;
            }
            while let Some(part) = rows.next().await {
                let ok = this.update(cx, |v, cx| v.on_part(generation, &heap, part, cx));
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
    }

    /// Runs `text` on the server behind `client`: the status follows its steps, and its result
    /// is the table once it ended. Natively the same query runs here too, into the direct twin
    /// the table's pages are compared with.
    fn run_remote(
        &mut self,
        client: &Arc<Client>,
        #[cfg(not(target_family = "wasm"))] heap: Arc<Heap>,
        text: String,
        limit: u64,
        since: Instant,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let (tx, mut steps) = futures::channel::mpsc::unbounded::<u64>();
        let start = RemoteQuery::start(client, &text, limit);
        let work = cx.background_executor().spawn(async move {
            let query = start.await?;
            query
                .finish(move |rows| {
                    // A run given up has nobody to tell.
                    tx.unbounded_send(rows).ok();
                })
                .await
        });
        #[cfg(not(target_family = "wasm"))]
        let opening = if let Some(s) = self.session_over(&heap) {
            Task::ready(Ok(s))
        } else {
            let h = Arc::clone(&heap);
            let t = platform::background(cx, move || open_session(&h).map(Arc::new));
            cx.spawn(async move |_, _| t.await)
        };
        self.status = Status::Running { since, rows: 0 };
        self.task = Some(cx.spawn(async move |this, cx| {
            // The steps end with the query.
            while let Some(rows) = steps.next().await {
                let ok = this.update(cx, |v, cx| v.on_rows(generation, rows, cx));
                if !ok.unwrap_or(false) {
                    return;
                }
            }
            let FinishedQuery {
                rows,
                seconds,
                cut_at,
                held_bytes,
            } = match work.await {
                Ok(f) => f,
                Err(e) => {
                    let _ = this.update(cx, |v, cx| v.failed(generation, e.into(), cx));
                    return;
                }
            };
            #[cfg(not(target_family = "wasm"))]
            let twin = {
                let twin = match opening.await {
                    Ok(sql) => {
                        let keep = (Arc::clone(&heap), Arc::clone(&sql));
                        let _ = this.update(cx, |v, _| v.sql = Some(keep));
                        collect(&sql, &heap, &text, limit).await
                    }
                    Err(e) => Err(e),
                };
                match twin {
                    Ok(t) => t,
                    Err(e) => {
                        let e = format!("The query's direct twin failed: {e}");
                        let _ = this.update(cx, |v, cx| v.failed(generation, e.into(), cx));
                        return;
                    }
                }
            };
            let status = Status::Done {
                rows: rows.head().row_count,
                seconds,
                cut_at,
            };
            let src = Src::Remote {
                rows: Arc::new(rows),
                #[cfg(not(target_family = "wasm"))]
                twin: Arc::new(twin),
            };
            let _ = this.update(cx, |v, cx| {
                v.remote_done(generation, src, held_bytes, status, cx);
            });
        }));
    }

    /// The rows so far of the query running on a server; `false` stops awaiting it.
    fn on_rows(&mut self, generation: u64, so_far: u64, cx: &mut Context<Self>) -> bool {
        if self.generation != generation {
            return false;
        }
        if let Status::Running { rows, .. } = &mut self.status {
            *rows = so_far;
        }
        cx.notify();
        true
    }

    /// A query on a server ended: its rows, paged through, replace the last result.
    fn remote_done(
        &mut self,
        generation: u64,
        src: Src<SqlResult>,
        held_bytes: u64,
        status: Status,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        let table = cx.new(|cx| VTable::new(PagedModel::over(src), cx));
        forward_objects(&table, cx).detach();
        self.result = Some(ResultTable::Remote { table, held_bytes });
        self.status = status;
        self.task = None;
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
        heap: &Arc<Heap>,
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
                let heap = Arc::clone(heap);
                let table = cx.new(|cx| VTable::new(SqlRows::new(heap, schema), cx));
                forward_objects(&table, cx).detach();
                self.result = Some(ResultTable::Direct(table));
                cx.notify();
                true
            }
            Ok(Part::Batch(batch)) => {
                let n = batch.num_rows() as u64;
                if let Status::Running { rows, .. } = &mut self.status {
                    *rows += n;
                }
                if let Some(ResultTable::Direct(t)) = &self.result {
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
        // A server's query that did not end has no rows to show.
        let shown = matches!(self.state.read(cx).data, Data::Direct(..));
        if !shown {
            self.result = None;
        }
        self.status = Status::Cancelled {
            rows,
            seconds: since.elapsed().as_secs_f64(),
            shown,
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

    pub(crate) fn table_entity(&self) -> Option<&ResultTable> {
        self.result.as_ref()
    }

    /// `f` of the result's rows in this process (the self-check's view of them): the direct
    /// table's, or natively a remote table's twin.
    pub(crate) fn with_result<R>(&self, cx: &App, f: impl FnOnce(&SqlResult) -> R) -> Option<R> {
        match self.result.as_ref()? {
            ResultTable::Direct(t) => Some(f(&t.read(cx).model)),
            ResultTable::Remote { table, .. } => match table.read(cx).model.src() {
                Src::Direct(s) => Some(f(s)),
                #[cfg(not(target_family = "wasm"))]
                Src::Remote { twin, .. } => Some(f(twin)),
                #[cfg(target_family = "wasm")]
                Src::Remote { .. } | Src::Pending(_) => None,
                #[cfg(not(target_family = "wasm"))]
                Src::Pending(_) => None,
            },
        }
    }

    /// Bytes of the result's batches, where they are held.
    pub(crate) fn held_bytes(&self, cx: &App) -> u64 {
        match &self.result {
            Some(ResultTable::Direct(t)) => {
                u64::try_from(t.read(cx).model.held_bytes()).unwrap_or(u64::MAX)
            }
            Some(ResultTable::Remote { held_bytes, .. }) => *held_bytes,
            None => 0,
        }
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
            Status::Cancelled {
                rows,
                seconds: s,
                shown: true,
            } => format!(
                "Cancelled after {}; the {} rows that came are shown",
                seconds(*s),
                group_digits(*rows)
            ),
            Status::Cancelled {
                rows,
                seconds: s,
                shown: false,
            } => format!(
                "Cancelled after {}, with {} rows so far",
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
        let full = self.state.read(cx).info.has_full;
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
        self.result.as_ref().map(ResultTable::any)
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
            Some(t) => t.element(),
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

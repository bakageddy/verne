//! SQL queries on the server: the session over the served heap, opened on the first query,
//! and the queries running in it, each stepped by [`Request::StepQuery`] until it ends.
//!
//! A step polls the query's [`Rows`] on the server's thread for at most [`STEP_WAIT`]: the
//! thread parks until the query's runtime wakes it or the wait ends, so the requests after the
//! step are served while the query goes on.
//!
//! [`Request::StepQuery`]: super::proto::Request::StepQuery

use std::collections::HashMap;
use std::future::Future as _;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use verne_sql::{Error as SqlError, Part, Rows, Sql};
use web_time::Instant;

use super::proto::{Handle, PageRow, RowsHead};
use super::server::{Open, head_of, page_of};
use crate::adapter::Heap;
use crate::sql_result::{MAX_LIMIT, SqlResult, error_text, open_session};
use crate::ui::paged::RowSource;

/// The longest a step waits for a part of the result.
pub(super) const STEP_WAIT: Duration = Duration::from_millis(30);

/// A finished query's result, served like any source (its info is empty).
impl Open for SqlResult {
    fn head(&self, handle: Handle) -> Result<RowsHead, String> {
        Ok(head_of(self, handle, Vec::new()))
    }

    fn page(&self, start: u64, end: u64) -> Vec<PageRow> {
        page_of(self, start, end)
    }

    fn find(&self, key: u32) -> Option<u64> {
        self.row_of_key(key)
    }

    fn sorted(&self, col: usize, descending: bool) -> Option<Box<dyn Open>> {
        if !self.sortable(col) {
            return None;
        }
        self.sorted_by(col, descending)
            .map(|s| Box::new(s) as Box<dyn Open>)
    }
}

/// A query that has not ended.
struct Running {
    rows: Rows,
    /// Made when the schema comes.
    result: Option<SqlResult>,
    since: Instant,
    max_rows: u64,
}

/// What a step did to a query.
pub(super) enum Stepped {
    Running(u64),
    /// The query ended: its result and the facts of its end (the head is the server's to
    /// make).
    Done {
        result: SqlResult,
        seconds: f64,
        cut_at: Option<u64>,
    },
    Failed(String),
}

/// The SQL session of the served heap and its running queries. Dropped with the heap.
#[derive(Default)]
pub(super) struct Queries {
    /// Before the session: dropped first.
    running: HashMap<Handle, Running>,
    session: Option<Arc<Sql>>,
}

impl Queries {
    /// Starts `text` under `handle` (the session opened over `heap` first if need be).
    pub(super) fn start(
        &mut self,
        heap: &Arc<Heap>,
        handle: Handle,
        text: &str,
        max_rows: u64,
    ) -> Result<(), String> {
        let session = match &self.session {
            Some(s) => s,
            None => self.session.insert(Arc::new(open_session(heap)?)),
        };
        let max_rows = max_rows.min(MAX_LIMIT);
        let rows = session.start(text, Some(max_rows));
        self.running.insert(
            handle,
            Running {
                rows,
                result: None,
                since: Instant::now(),
                max_rows,
            },
        );
        Ok(())
    }

    /// Stops the query `handle`; `false` when it is not running.
    pub(super) fn stop(&mut self, handle: Handle) -> bool {
        self.running.remove(&handle).is_some()
    }

    /// Takes the parts of query `handle` that come within [`STEP_WAIT`]; a query that ended
    /// or failed is no longer running. `None` when it is not running.
    pub(super) fn step(&mut self, heap: &Arc<Heap>, handle: Handle) -> Option<Stepped> {
        let q = self.running.get_mut(&handle)?;
        let stepped = q.step(heap, Instant::now() + STEP_WAIT);
        if !matches!(stepped, Stepped::Running(_)) {
            self.running.remove(&handle);
        }
        Some(stepped)
    }
}

impl Running {
    fn step(&mut self, heap: &Arc<Heap>, deadline: Instant) -> Stepped {
        loop {
            let Poll::Ready(part) = next_by(&mut self.rows, deadline) else {
                return Stepped::Running(self.rows.rows());
            };
            match part {
                None => return self.done(),
                Some(Err(e)) => return Stepped::Failed(error_text(&e)),
                Some(Ok(Part::Schema(schema))) => {
                    self.result = Some(SqlResult::new(Arc::clone(heap), schema));
                }
                Some(Ok(Part::Batch(batch))) => {
                    if let Some(r) = &mut self.result {
                        r.push(batch);
                    }
                }
            }
        }
    }

    fn done(&mut self) -> Stepped {
        match self.result.take() {
            Some(result) => Stepped::Done {
                result,
                seconds: self.since.elapsed().as_secs_f64(),
                cut_at: self.rows.truncated().then_some(self.max_rows),
            },
            None => Stepped::Failed("the query ended without a result".to_owned()),
        }
    }
}

/// Wakes the thread that polls a query.
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// The next part of `rows` if it comes by `deadline` (`Pending` when it does not). Dropping
/// the unfinished [`Rows::next`] loses nothing: it only awaits the query's channel.
fn next_by(rows: &mut Rows, deadline: Instant) -> Poll<Option<Result<Part, SqlError>>> {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut next = pin!(rows.next());
    loop {
        if let Poll::Ready(part) = next.as_mut().poll(&mut cx) {
            return Poll::Ready(part);
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        if left.is_zero() {
            return Poll::Pending;
        }
        thread::park_timeout(left);
    }
}

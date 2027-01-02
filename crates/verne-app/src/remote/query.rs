//! SQL queries on the server: the session over the served heap, opened on the first query,
//! and the queries running in it, each stepped by [`Request::StepQuery`] until it ends.
//!
//! Natively a step polls the query's [`Rows`] on the server's thread for at most `STEP_WAIT`:
//! the thread parks until the query's runtime wakes it or the wait ends, so the requests after
//! the step are served while the query goes on. In the browser's worker the query runs only
//! while a step drives it ([`Sql::step`]): a step takes its next part, however long that takes,
//! and the requests after it (a stop among them) are served between parts.
//!
//! [`Request::StepQuery`]: super::proto::Request::StepQuery

use std::collections::HashMap;
#[cfg(not(target_family = "wasm"))]
use std::future::Future as _;
#[cfg(not(target_family = "wasm"))]
use std::pin::pin;
use std::sync::Arc;
#[cfg(not(target_family = "wasm"))]
use std::task::{Context, Poll, Wake, Waker};
#[cfg(not(target_family = "wasm"))]
use std::thread::{self, Thread};
#[cfg(not(target_family = "wasm"))]
use std::time::Duration;

use verne_sql::{Error as SqlError, Part, Rows, Sql};
use web_time::Instant;

use super::proto::{Handle, PageRow, RowsHead};
use super::server::{Open, head_of, page_of};
use crate::adapter::Heap;
use crate::sql_result::{MAX_LIMIT, SqlResult, error_text, open_session};
use crate::ui::paged::RowSource;

/// The longest a step waits for a part of the result.
#[cfg(not(target_family = "wasm"))]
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

    /// Takes the parts of query `handle` that come within `STEP_WAIT` (in the browser: its
    /// next part); a query that ended or failed is no longer running. `None` when it is not
    /// running.
    pub(super) fn step(&mut self, heap: &Arc<Heap>, handle: Handle) -> Option<Stepped> {
        let q = self.running.get_mut(&handle)?;
        #[cfg(not(target_family = "wasm"))]
        let stepped = q.step(heap, Instant::now() + STEP_WAIT);
        #[cfg(target_family = "wasm")]
        let stepped = {
            // A query runs only in the session it was started in.
            let session = self.session.as_deref()?;
            let part = session.step(&mut q.rows);
            q.take(heap, part)
                .unwrap_or_else(|| Stepped::Running(q.rows.rows()))
        };
        if !matches!(stepped, Stepped::Running(_)) {
            self.running.remove(&handle);
        }
        Some(stepped)
    }

    /// The session, once a query opened it.
    #[cfg(test)]
    pub(super) fn session(&self) -> Option<&Arc<Sql>> {
        self.session.as_ref()
    }
}

impl Running {
    #[cfg(not(target_family = "wasm"))]
    fn step(&mut self, heap: &Arc<Heap>, deadline: Instant) -> Stepped {
        loop {
            let Poll::Ready(part) = next_by(&mut self.rows, deadline) else {
                return Stepped::Running(self.rows.rows());
            };
            if let Some(ended) = self.take(heap, part) {
                return ended;
            }
        }
    }

    /// Keeps `part` of the result; how the query ended when it did.
    fn take(&mut self, heap: &Arc<Heap>, part: Option<Result<Part, SqlError>>) -> Option<Stepped> {
        match part {
            None => return Some(self.done()),
            Some(Err(e)) => return Some(Stepped::Failed(error_text(&e))),
            Some(Ok(Part::Schema(schema))) => {
                self.result = Some(SqlResult::new(Arc::clone(heap), schema));
            }
            Some(Ok(Part::Batch(batch))) => {
                if let Some(r) = &mut self.result {
                    r.push(batch);
                }
            }
        }
        None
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
#[cfg(not(target_family = "wasm"))]
struct Unpark(Thread);

#[cfg(not(target_family = "wasm"))]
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
#[cfg(not(target_family = "wasm"))]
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;
    use std::time::Duration;

    use futures::executor::block_on;
    use verne_sql::Part;
    use web_time::Instant;

    use super::super::client::{FinishedQuery, RemoteQuery, RemoteRows};
    use super::super::loopback::connect;
    use super::super::proto::{QueryState, Reply, Request};
    use super::super::server::Server;
    use super::super::server::tests::call;
    use super::super::testheap::{heap_of, tiny_dump};
    use crate::adapter::Heap;
    use crate::sql_result::{SqlResult, error_text, open_session};
    use crate::ui::paged::RowSource;

    /// Queries over the tiny heap: every column type the view formats, nulls, an `id`.
    const QUERIES: &[&str] = &[
        "SELECT * FROM objects",
        "SELECT id, CASE WHEN id % 2 = 0 THEN NULL ELSE 'odd' END AS parity, \
         CAST(id AS DOUBLE) / 3 AS third, id * -1000 AS negative FROM objects",
        "SELECT * FROM classes",
    ];

    /// `text` run here, in a session of its own, into a holder as the server fills it; and
    /// whether the limit cut it.
    fn direct(heap: &Arc<Heap>, text: &str, max: u64) -> Result<(SqlResult, bool), String> {
        let sql = open_session(heap).unwrap();
        let mut rows = sql.start(text, Some(max));
        let mut result = None;
        while let Some(part) = block_on(rows.next()) {
            match part.map_err(|e| error_text(&e))? {
                Part::Schema(s) => result = Some(SqlResult::new(Arc::clone(heap), s)),
                Part::Batch(b) => result.as_mut().unwrap().push(b),
            }
        }
        Ok((result.unwrap(), rows.truncated()))
    }

    /// `text` through `client`, the counts it reported on the way.
    fn remote(
        client: &Arc<super::super::client::Client>,
        text: &str,
        max: u64,
    ) -> (Result<FinishedQuery, String>, Vec<u64>) {
        let counts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&counts);
        let q = block_on(RemoteQuery::start(client, text, max)).unwrap();
        let got = block_on(q.finish(move |n| seen.lock().unwrap().push(n)));
        let counts = counts.lock().unwrap().clone();
        (got, counts)
    }

    /// Checks every fact and row of `got` against `want`, in pages of 3.
    fn same_rows(got: &RemoteRows, want: &SqlResult, what: &str) {
        let head = got.head();
        let columns = want.columns();
        assert_eq!(head.columns.len(), columns.len(), "{what}");
        for (g, w) in head.columns.iter().zip(&columns) {
            assert_eq!(g.name, w.name, "{what}");
            assert_eq!(g.kind, w.kind, "{what}");
            assert_eq!(g.flex, w.flex, "{what}");
        }
        let sortable: Vec<bool> = (0..columns.len()).map(|c| want.sortable(c)).collect();
        assert_eq!(head.sortable, sortable, "{what}");
        let order = want
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap(), d));
        assert_eq!(head.sort_order, order, "{what}");
        assert!(!head.owner_sorts);
        let n = want.row_count();
        assert_eq!(head.row_count, n, "{what}");
        let mut start = 0;
        while start < n {
            let page = block_on(got.fetch(start..start + 3)).unwrap();
            let rows = want.fetch(start..(start + 3).min(n));
            assert_eq!(page.len(), rows.len(), "{what} at {start}");
            for ((g, w), i) in page.iter().zip(&rows).zip(start..) {
                assert_eq!(g.row.cells, w.cells, "{what} row {i}");
                assert_eq!(g.key, want.row_key(i), "{what} row {i}");
                assert_eq!(g.target, want.target(i), "{what} row {i}");
                let key = g.key.unwrap();
                assert_eq!(block_on(got.row_of_key(key)).unwrap(), Some(i));
            }
            start += 3;
        }
        assert_eq!(block_on(got.row_of_key(u32::MAX)).unwrap(), None);
    }

    /// Each query through the loopback equals the holder filled here, and so does each
    /// order a sortable column gives.
    fn compare(heap: &Arc<Heap>, queries: &[&str], max: u64) {
        let client = connect(Arc::clone(heap));
        for &text in queries {
            let (want, cut) = direct(heap, text, max).unwrap();
            let (got, counts) = remote(&client, text, max);
            let got = got.unwrap();
            assert_eq!(counts.last(), Some(&want.row_count()), "{text}");
            assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{text}");
            assert_eq!(got.cut_at, cut.then_some(max), "{text}");
            assert_eq!(got.held_bytes, want.held_bytes() as u64, "{text}");
            assert!(got.seconds >= 0.);
            same_rows(&got.rows, &want, text);
            for col in 0..want.columns().len() {
                for descending in [false, true] {
                    let what = format!("{text} by {col} {descending}");
                    let Some(sorted) = want.sorted_by(col, descending) else {
                        assert!(
                            block_on(got.rows.sorted(col, descending)).is_err(),
                            "{what}"
                        );
                        continue;
                    };
                    let remote = block_on(got.rows.sorted(col, descending)).unwrap();
                    assert_eq!(sorted.sort_order(), Some((col, descending)));
                    same_rows(&remote, &sorted, &what);
                }
            }
        }
    }

    #[test]
    fn queries_through_the_protocol_match_the_holder() {
        let heap = heap_of(tiny_dump());
        compare(&heap, QUERIES, 1000);
        let (objects, _) = direct(&heap, QUERIES[0], 1000).unwrap();
        assert!(objects.row_count() >= 8);
        assert!((0..objects.row_count()).any(|r| objects.target(r).is_some()));
        // Cut by the limit.
        compare(&heap, &QUERIES[..1], 4);
    }

    #[test]
    fn a_failing_query_answers_its_error() {
        let heap = heap_of(tiny_dump());
        let client = connect(Arc::clone(&heap));
        for text in ["SELECT nope FROM objects", "DROP TABLE objects", "not sql"] {
            let Err(want) = direct(&heap, text, 10) else {
                panic!("{text} ran");
            };
            let Err(got) = remote(&client, text, 10).0 else {
                panic!("{text} ran remotely");
            };
            assert_eq!(got, want, "{text}");
        }
        // The server still serves queries.
        assert!(remote(&client, QUERIES[0], 10).0.is_ok());
    }

    /// Waits up to 10 s for `done`.
    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_query_closed_while_running_stops() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(heap);
        let mut id = 0;
        let start = Request::StartQuery {
            text: "SELECT count(*) FROM range(1000000000000)".to_owned(),
            max_rows: 10,
        };
        let Reply::QueryStarted(query) = call(&mut server, &mut id, start) else {
            panic!("not started");
        };
        let asked = Instant::now();
        let Reply::QueryStep(step) = call(&mut server, &mut id, Request::StepQuery { query })
        else {
            panic!("not stepped");
        };
        assert!(matches!(step.state, QueryState::Running), "{step:?}");
        assert!(asked.elapsed() < Duration::from_millis(500));
        // Served between steps.
        let other = Request::StepQuery { query: query + 1 };
        assert!(matches!(
            call(&mut server, &mut id, other),
            Reply::Failed(_)
        ));
        let sql = Arc::clone(server.sql_session().unwrap());
        assert!(sql.running_tasks() > 0);
        let close = Request::CloseRows { rows: query };
        assert!(matches!(call(&mut server, &mut id, close), Reply::Closed));
        eventually("the query's tasks ended", || {
            sql.running_tasks() == 0 && sql.running_producers() == 0
        });
        // It is gone.
        let step = Request::StepQuery { query };
        assert!(matches!(call(&mut server, &mut id, step), Reply::Failed(_)));
    }

    #[test]
    fn dropping_a_remote_query_stops_it() {
        let heap = heap_of(tiny_dump());
        let client = connect(heap);
        let q = block_on(RemoteQuery::start(
            &client,
            "SELECT count(*) FROM range(1000000000000)",
            10,
        ))
        .unwrap();
        let query = q.handle();
        let step = || block_on(client.call(Request::StepQuery { query }));
        assert!(matches!(step(), Reply::QueryStep(_)));
        drop(q);
        assert!(matches!(step(), Reply::Failed(_)));
    }

    #[test]
    fn the_session_goes_with_the_heap() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let mut id = 0;
        let start = Request::StartQuery {
            text: QUERIES[0].to_owned(),
            max_rows: 100,
        };
        let Reply::QueryStarted(query) = call(&mut server, &mut id, start) else {
            panic!("not started");
        };
        loop {
            let Reply::QueryStep(step) = call(&mut server, &mut id, Request::StepQuery { query })
            else {
                panic!("not stepped");
            };
            match step.state {
                QueryState::Running => {}
                QueryState::Done(_) => break,
                QueryState::Failed(e) => panic!("{e}"),
            }
        }
        let fetch = Request::Fetch {
            rows: query,
            start: 0,
            end: 1,
        };
        assert!(matches!(call(&mut server, &mut id, fetch), Reply::Page(_)));
        let sql = Arc::downgrade(server.sql_session().unwrap());
        let weak = Arc::downgrade(&heap);
        drop(heap);
        server.set_heap(heap_of(tiny_dump()));
        assert!(sql.upgrade().is_none(), "the session outlived its heap");
        assert!(
            weak.upgrade().is_none(),
            "the heap outlived the server's letting go"
        );
        assert!(server.sql_session().is_none());
    }

    #[test]
    fn a_session_in_memory_writes_no_spill_files() {
        let heap = heap_of(tiny_dump());
        assert!(heap.run.index_dir.is_none());
        let pid = format!("{}-", std::process::id());
        let ours = || {
            std::fs::read_dir(std::env::temp_dir().join("verne-sql-scratch"))
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(&pid))
        };
        let sql = open_session(&heap).unwrap();
        assert!(sql.scratch_dir().is_none());
        let (sorted, _) = direct(&heap, "SELECT * FROM objects ORDER BY id DESC", 1000).unwrap();
        assert!(sorted.row_count() > 0);
        assert!(!ours(), "a spill folder of this process in the temp folder");
    }

    /// The same comparison over `${VERNE_FIXTURES}/graph-g1.hprof`.
    #[test]
    #[ignore = "needs VERNE_FIXTURES"]
    fn fixture_queries_through_the_protocol_match() {
        let dir = std::env::var("VERNE_FIXTURES")
            .expect("set VERNE_FIXTURES to the folder that holds graph-g1.hprof");
        let path = std::path::Path::new(&dir).join("graph-g1.hprof");
        let dump =
            std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let heap = heap_of(dump);
        compare(
            &heap,
            &[
                "SELECT * FROM objects ORDER BY id LIMIT 300",
                "SELECT * FROM classes",
                "SELECT class_id, count(*) AS n, sum(shallow_size) AS bytes FROM objects \
                 GROUP BY class_id ORDER BY class_id",
            ],
            10_000,
        );
    }
}

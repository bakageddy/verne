//! The server side of the protocol: opens the dump, holds the heap and the open sources, and
//! answers each [`Request`] with its [`Reply`] (after [`Reply::Progress`] messages for
//! [`Request::OpenDump`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use verne_index::Cancel;
use verne_store::DumpSource;
use web_time::Instant;

use super::asks::{
    ClassName, GetBiggest, GetJvm, GetLeakReport, GoMatches, ObjectFacts, ObjectHeader, SearchText,
};
use super::dump::{GetDumpInfo, GetServerMemory};
use super::proto::{
    AskKind, DumpRef, Envelope, Handle, PageRow, Reply, Request, RowsHead, RowsKind, TreeKind,
    decode, encode,
};
use super::tree::{OpenTree, ServedTree};
use super::{Ask, FromSpec, FromTreeSpec};
use crate::adapter::Heap;
use crate::contents::Contents;
use crate::inspector::Fields;
use crate::objects::{Instances, PathTree, RefTree, ThreadTree};
use crate::open::index_in_memory;
use crate::records::Records;
use crate::sources::{Dominators, Histogram};
use crate::ui::paged::RowSource;
use crate::ui::views::strings::{IdList, Props};
use crate::ui::views::summary::{DiffSpec, NO_BASELINE};

/// Opens the dump a [`DumpRef`] names, for [`Request::OpenDump`].
pub(crate) type Opener = Box<dyn Fn(&DumpRef) -> Result<Arc<dyn DumpSource>, String> + Send>;

/// The most objects a wasm32 server indexes: the index must fit in 4 GiB. A dump of 46.2
/// million objects ended with 4.03 GB of wasm memory (about 87 bytes per object at the peak),
/// so 48 million is what still fits.
const WASM_MAX_OBJECTS: u64 = 48_000_000;

/// An open source, as the server holds it.
pub(super) trait Open: Send + Sync {
    /// Its head, under `handle`.
    fn head(&self, handle: Handle) -> Result<RowsHead, String>;
    /// Rows `start..end`, clamped to the row count.
    fn page(&self, start: u64, end: u64) -> Vec<PageRow>;
    /// The row whose key is `key`.
    fn find(&self, key: u32) -> Option<u64>;
    /// The same rows ordered by `col`, when the source sorts itself by that column.
    fn sorted(&self, col: usize, descending: bool) -> Option<Box<dyn Open>>;
}

/// The head of `src` under `handle`, with `info` (the postcard of its facts).
pub(super) fn head_of<S: RowSource>(src: &S, handle: Handle, info: Vec<u8>) -> RowsHead {
    let columns = src.columns();
    let sortable = (0..columns.len()).map(|c| src.sortable(c)).collect();
    let sort_order = src
        .sort_order()
        .map(|(c, d)| (u32::try_from(c).unwrap_or(u32::MAX), d));
    RowsHead {
        handle,
        columns,
        row_count: src.row_count(),
        sortable,
        sort_order,
        owner_sorts: src.owner_sorts(),
        info,
    }
}

/// Rows `start..end` of `src`, clamped to its row count.
pub(super) fn page_of<S: RowSource>(src: &S, start: u64, end: u64) -> Vec<PageRow> {
    let end = end.min(src.row_count());
    let start = start.min(end);
    src.fetch(start..end)
        .into_iter()
        .zip(start..)
        .map(|(row, i)| PageRow {
            row,
            key: src.row_key(i),
            target: src.target(i),
        })
        .collect()
}

impl<S: FromSpec> Open for S {
    fn head(&self, handle: Handle) -> Result<RowsHead, String> {
        let info = encode(&self.info()).map_err(|e| format!("cannot encode the info: {e}"))?;
        Ok(head_of(self, handle, info))
    }

    fn page(&self, start: u64, end: u64) -> Vec<PageRow> {
        page_of(self, start, end)
    }

    fn find(&self, key: u32) -> Option<u64> {
        self.row_of_key(key)
    }

    fn sorted(&self, col: usize, descending: bool) -> Option<Box<dyn Open>> {
        if self.owner_sorts() || !self.sortable(col) {
            return None;
        }
        self.sorted_by(col, descending)
            .map(|s| Box::new(s) as Box<dyn Open>)
    }
}

/// Serves one heap's sources and questions to a client that only sends messages.
pub(crate) struct Server {
    /// `None` until [`Server::set_heap`] or an [`Request::OpenDump`].
    heap: Option<Arc<Heap>>,
    open: HashMap<Handle, Box<dyn Open>>,
    trees: HashMap<Handle, Box<dyn OpenTree>>,
    /// The dump `heap` is compared with, for [`Request::OpenDiff`].
    baseline: Option<Arc<Heap>>,
    /// The open trees that compare with the baseline.
    diffs: HashSet<Handle>,
    /// The handle the next opened source or tree gets.
    next: Handle,
    opener: Opener,
    /// [`Request::OpenDump`] fails for a dump with more objects than this.
    pub(crate) max_objects: Option<u64>,
    /// The SQL session over `heap` and its running queries.
    #[cfg(feature = "sql")]
    queries: super::query::Queries,
}

/// Why a SQL request fails in a build without SQL.
#[cfg(not(feature = "sql"))]
const NO_SQL: &str = "this build runs no SQL";

fn unknown(rows: Handle) -> Reply {
    Reply::Failed(format!("no open rows with handle {rows}"))
}

fn unknown_tree(tree: Handle) -> Reply {
    Reply::Failed(format!("no open tree with handle {tree}"))
}

impl Server {
    /// A server that opens no dumps itself: its heap comes from [`Server::set_heap`].
    pub(crate) fn new() -> Self {
        Self::with_opener(Box::new(|_| Err("this server opens no dumps".to_owned())))
    }

    /// A server that opens dumps with `opener`.
    pub(crate) fn with_opener(opener: Opener) -> Self {
        Self {
            heap: None,
            open: HashMap::new(),
            trees: HashMap::new(),
            baseline: None,
            diffs: HashSet::new(),
            next: 0,
            opener,
            max_objects: cfg!(target_arch = "wasm32").then_some(WASM_MAX_OBJECTS),
            #[cfg(feature = "sql")]
            queries: super::query::Queries::default(),
        }
    }

    /// Serves this heap from now on; every open source and tree, every query and the SQL
    /// session are dropped.
    pub(crate) fn set_heap(&mut self, heap: Arc<Heap>) {
        #[cfg(feature = "sql")]
        {
            self.queries = super::query::Queries::default();
        }
        self.heap = Some(heap);
        self.open.clear();
        self.trees.clear();
        self.diffs.clear();
    }

    /// Compares with this baseline from now on (`None`: with none); the open comparisons are
    /// dropped.
    pub(crate) fn set_baseline(&mut self, baseline: Option<Arc<Heap>>) {
        self.baseline = baseline;
        for h in self.diffs.drain() {
            self.trees.remove(&h);
        }
    }

    /// Answers one request; `progress` hears each stage of an [`Request::OpenDump`].
    pub(crate) fn handle(
        &mut self,
        req: Request,
        progress: &mut (dyn FnMut(&'static str) + Send),
    ) -> Reply {
        // Served without a heap.
        if let Request::OpenDump { source } = &req {
            return self.open_dump(source, progress);
        }
        let Some(heap) = self.heap.clone() else {
            return Reply::Failed("no heap is open".to_owned());
        };
        match req {
            Request::OpenRows { kind, spec } => match kind {
                RowsKind::Histogram => self.open_rows::<Histogram>(&heap, &spec),
                RowsKind::Fields => self.open_rows::<Fields>(&heap, &spec),
                RowsKind::Contents => self.open_rows::<Contents>(&heap, &spec),
                RowsKind::Instances => self.open_rows::<Instances>(&heap, &spec),
                RowsKind::FoundStrings => self.open_rows::<IdList>(&heap, &spec),
                RowsKind::Properties => self.open_rows::<Props>(&heap, &spec),
            },
            Request::Fetch { rows, start, end } => match self.open.get(&rows) {
                Some(s) => Reply::Page(s.page(start, end)),
                None => unknown(rows),
            },
            Request::SortRows {
                rows,
                col,
                descending,
            } => {
                let Some(s) = self.open.get(&rows) else {
                    return unknown(rows);
                };
                match s.sorted(usize::try_from(col).unwrap_or(usize::MAX), descending) {
                    Some(sorted) => self.insert(sorted),
                    None => Reply::Failed(format!("these rows do not sort by column {col}")),
                }
            }
            Request::RowOfKey { rows, key } => match self.open.get(&rows) {
                Some(s) => Reply::RowOfKey(s.find(key)),
                None => unknown(rows),
            },
            Request::CloseRows { rows } => self.close_rows(rows),
            Request::OpenTree { kind, spec } => match kind {
                TreeKind::Dominators => self.open_tree::<Dominators>(&heap, &spec),
                TreeKind::References => self.open_tree::<RefTree>(&heap, &spec),
                TreeKind::Paths => self.open_tree::<PathTree>(&heap, &spec),
                TreeKind::Threads => self.open_tree::<ThreadTree>(&heap, &spec),
                TreeKind::Summary => self.open_tree::<Records>(&heap, &spec),
            },
            Request::TreeRows { tree, start, end } => match self.trees.get(&tree) {
                Some(t) => Reply::TreePage(t.page(start, end)),
                None => unknown_tree(tree),
            },
            Request::ToggleTree { tree, row } => match self.trees.get_mut(&tree) {
                Some(t) => {
                    t.toggle(row);
                    Reply::TreeChanged {
                        row_count: t.row_count(),
                    }
                }
                None => unknown_tree(tree),
            },
            Request::SortTree {
                tree,
                col,
                descending,
            } => {
                let Some(t) = self.trees.get_mut(&tree) else {
                    return unknown_tree(tree);
                };
                if !t.sort(usize::try_from(col).unwrap_or(usize::MAX), descending) {
                    return Reply::Failed(format!("this tree does not sort by column {col}"));
                }
                t.head(tree).map_or_else(Reply::Failed, Reply::Tree)
            }
            Request::RevealInTree { tree, object } => match self.trees.get_mut(&tree) {
                Some(t) => Reply::Revealed {
                    row: t.reveal(object),
                    row_count: t.row_count(),
                },
                None => unknown_tree(tree),
            },
            Request::OpenDiff { spec } => self.open_diff(&heap, &spec),
            Request::CloseTree { tree } => self.close_tree(tree),
            Request::Ask { kind, body } => match kind {
                AskKind::DumpInfo => answer::<GetDumpInfo>(&heap, &body),
                AskKind::ServerMemory => answer::<GetServerMemory>(&heap, &body),
                AskKind::ObjectFacts => answer::<ObjectFacts>(&heap, &body),
                AskKind::ClassName => answer::<ClassName>(&heap, &body),
                AskKind::GoMatches => answer::<GoMatches>(&heap, &body),
                AskKind::ObjectHeader => answer::<ObjectHeader>(&heap, &body),
                AskKind::Biggest => answer::<GetBiggest>(&heap, &body),
                AskKind::Jvm => answer::<GetJvm>(&heap, &body),
                AskKind::LeakReport => answer::<GetLeakReport>(&heap, &body),
                AskKind::SearchText => answer::<SearchText>(&heap, &body),
                #[cfg(feature = "sql")]
                AskKind::SqlRowCount => answer::<super::asks::SqlRowCount>(&heap, &body),
            },
            Request::OpenDump { source } => self.open_dump(&source, progress),
            Request::StartQuery { text, max_rows } => self.start_query(&heap, &text, max_rows),
            Request::StepQuery { query } => self.step_query(&heap, query),
        }
    }

    /// Drops a source, or stops a running query.
    fn close_rows(&mut self, rows: Handle) -> Reply {
        if self.open.remove(&rows).is_some() || self.stop_query(rows) {
            Reply::Closed
        } else {
            unknown(rows)
        }
    }

    /// Starts a query under a fresh handle.
    #[cfg(feature = "sql")]
    fn start_query(&mut self, heap: &Arc<Heap>, text: &str, max_rows: u64) -> Reply {
        let Some(handle) = self.fresh() else {
            return Reply::Failed("out of handles".to_owned());
        };
        match self.queries.start(heap, handle, text, max_rows) {
            Ok(()) => Reply::QueryStarted(handle),
            Err(e) => Reply::Failed(e),
        }
    }

    /// Steps a running query; a query that ended is an open source from then on.
    #[cfg(feature = "sql")]
    fn step_query(&mut self, heap: &Arc<Heap>, query: Handle) -> Reply {
        use super::proto::{QueryDone, QueryState, QueryStep};
        use super::query::Stepped;
        let Some(stepped) = self.queries.step(heap, query) else {
            return Reply::Failed(format!("no running query with handle {query}"));
        };
        let (rows, state) = match stepped {
            Stepped::Running(rows) => (rows, QueryState::Running),
            Stepped::Failed(e) => (0, QueryState::Failed(e)),
            Stepped::Done {
                result,
                seconds,
                cut_at,
            } => {
                let done = QueryDone {
                    seconds,
                    cut_at,
                    held_bytes: result.held_bytes() as u64,
                    head: head_of(&result, query, Vec::new()),
                };
                let rows = result.total;
                self.open.insert(query, Box::new(result));
                (rows, QueryState::Done(Box::new(done)))
            }
        };
        Reply::QueryStep(QueryStep { rows, state })
    }

    /// Stops a running query; `false` when `query` is not one.
    #[cfg(feature = "sql")]
    fn stop_query(&mut self, query: Handle) -> bool {
        self.queries.stop(query)
    }

    /// The SQL session, once a query opened it.
    #[cfg(all(test, feature = "sql"))]
    pub(super) fn sql_session(&self) -> Option<&Arc<verne_sql::Sql>> {
        self.queries.session()
    }

    #[cfg(not(feature = "sql"))]
    #[expect(clippy::unused_self, reason = "the same call as with SQL")]
    fn start_query(&mut self, _heap: &Arc<Heap>, _text: &str, _max_rows: u64) -> Reply {
        Reply::Failed(NO_SQL.to_owned())
    }

    #[cfg(not(feature = "sql"))]
    #[expect(clippy::unused_self, reason = "the same call as with SQL")]
    fn step_query(&mut self, _heap: &Arc<Heap>, _query: Handle) -> Reply {
        Reply::Failed(NO_SQL.to_owned())
    }

    #[cfg(not(feature = "sql"))]
    #[expect(clippy::unused_self, reason = "the same call as with SQL")]
    fn stop_query(&mut self, _query: Handle) -> bool {
        false
    }

    /// One encoded `Envelope<Request>` in; each encoded `Envelope<Reply>` (same id) goes to
    /// `out`: the progress of an [`Request::OpenDump`] while it runs, then the reply.
    pub(crate) fn handle_bytes(&mut self, msg: &[u8], out: &mut (dyn FnMut(Vec<u8>) + Send)) {
        let (id, body) = match decode::<Envelope<Request>>(msg) {
            Ok(Envelope { id, body }) => {
                let reply = self.handle(body, &mut |stage| {
                    out(reply_bytes(id, Reply::Progress(stage.to_owned())));
                });
                (id, reply)
            }
            // The id leads the envelope: answer under it when it at least decodes.
            Err(e) => (
                postcard::take_from_bytes::<u64>(msg).map_or(0, |(id, _)| id),
                Reply::Failed(format!("undecodable request: {e}")),
            ),
        };
        out(reply_bytes(id, body));
    }

    /// Opens and indexes the dump at `source`; on success serves it instead of the heap it had.
    fn open_dump(
        &mut self,
        source: &DumpRef,
        progress: &mut (dyn FnMut(&'static str) + Send),
    ) -> Reply {
        let asked = Instant::now();
        let src = match (self.opener)(source) {
            Ok(src) => src,
            Err(e) => return Reply::Failed(e),
        };
        let path = match source {
            DumpRef::Path(p) | DumpRef::Url(p) => PathBuf::from(p),
            DumpRef::Picked => PathBuf::new(),
        };
        let heap = match index_in_memory(
            src,
            path,
            &Cancel::default(),
            asked,
            self.max_objects,
            progress,
        ) {
            Ok(heap) => heap,
            Err(e) => return Reply::Failed(format!("{e:#}")),
        };
        let heap = Arc::new(heap);
        let info = GetDumpInfo.answer(&heap);
        self.set_heap(heap);
        Reply::Opened(Box::new(info))
    }

    /// Builds an `S` from the postcard `spec` and opens it.
    fn open_rows<S: FromSpec>(&mut self, heap: &Arc<Heap>, spec: &[u8]) -> Reply {
        match decode::<S::Spec>(spec) {
            Ok(spec) => self.insert(Box::new(S::build(heap, &spec))),
            Err(e) => Reply::Failed(format!("undecodable spec: {e}")),
        }
    }

    /// Builds a tree `S` from the postcard `spec` and opens it, its first level listed.
    fn open_tree<S: FromTreeSpec>(&mut self, heap: &Arc<Heap>, spec: &[u8]) -> Reply {
        let spec = match decode::<S::Spec>(spec) {
            Ok(spec) => spec,
            Err(e) => return Reply::Failed(format!("undecodable spec: {e}")),
        };
        self.serve_tree(S::build(heap, &spec))
    }

    /// Builds the comparison the postcard `spec` describes and opens it as [`Self::open_tree`]
    /// does.
    fn open_diff(&mut self, heap: &Arc<Heap>, spec: &[u8]) -> Reply {
        let spec = match decode::<DiffSpec>(spec) {
            Ok(spec) => spec,
            Err(e) => return Reply::Failed(format!("undecodable spec: {e}")),
        };
        let Some(baseline) = &self.baseline else {
            return Reply::Failed(NO_BASELINE.to_owned());
        };
        let reply = self.serve_tree(spec.build(baseline, heap));
        if let Reply::Tree(head) = &reply {
            self.diffs.insert(head.handle);
        }
        reply
    }

    /// Drops a tree.
    fn close_tree(&mut self, tree: Handle) -> Reply {
        self.diffs.remove(&tree);
        match self.trees.remove(&tree) {
            Some(_) => Reply::Closed,
            None => unknown_tree(tree),
        }
    }

    /// Opens `tree` under a fresh handle, its first level listed.
    fn serve_tree<S: FromTreeSpec>(&mut self, tree: S) -> Reply {
        let Some(handle) = self.fresh() else {
            return Reply::Failed("out of handles".to_owned());
        };
        let tree = ServedTree::new(Arc::new(tree));
        let reply = tree.head(handle).map_or_else(Reply::Failed, Reply::Tree);
        if matches!(reply, Reply::Tree(_)) {
            self.trees.insert(handle, Box::new(tree));
        }
        reply
    }

    /// A handle no source or tree of this server has had.
    fn fresh(&mut self) -> Option<Handle> {
        let handle = self.next;
        self.next = handle.checked_add(1)?;
        Some(handle)
    }

    /// Opens `src` under a fresh handle.
    fn insert(&mut self, src: Box<dyn Open>) -> Reply {
        let Some(handle) = self.fresh() else {
            return Reply::Failed("out of handles".to_owned());
        };
        match src.head(handle) {
            Ok(head) => {
                self.open.insert(handle, src);
                Reply::Rows(head)
            }
            Err(e) => Reply::Failed(e),
        }
    }
}

/// `body` as an encoded `Envelope<Reply>` under `id` (a `Failed` one if it does not encode).
fn reply_bytes(id: u64, body: Reply) -> Vec<u8> {
    encode(&Envelope { id, body })
        .or_else(|e| {
            encode(&Envelope {
                id,
                body: Reply::Failed(format!("cannot encode the reply: {e}")),
            })
        })
        .unwrap_or_default()
}

/// Answers the postcard question `body` of type `A`.
fn answer<A: Ask>(heap: &Arc<Heap>, body: &[u8]) -> Reply {
    let q = match decode::<A>(body) {
        Ok(q) => q,
        Err(e) => return Reply::Failed(format!("undecodable question: {e}")),
    };
    match encode(&q.answer(heap)) {
        Ok(a) => Reply::Answer(a),
        Err(e) => Reply::Failed(format!("cannot encode the answer: {e}")),
    }
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;

    use verne_engine::HistogramGrouping;

    use super::super::dump::{DumpInfo, GetDumpInfo};
    use super::super::proto::{Envelope, Reply, Request, RowsHead, decode, encode};
    use super::super::testheap::{heap_of, tiny_dump};
    use super::super::{Ask, FromSpec};
    use super::Server;
    use crate::adapter::Heap;
    use crate::sources::{HistCol, HistInfo, HistQuery, HistScope, Histogram};
    use crate::ui::paged::RowSource;

    /// The one reply `server` sends to the encoded message `msg`.
    pub(in crate::remote) fn reply_to(server: &mut Server, msg: &[u8]) -> Envelope<Reply> {
        let mut out = Vec::new();
        server.handle_bytes(msg, &mut |m| out.push(m));
        assert_eq!(out.len(), 1);
        decode(&out[0]).unwrap()
    }

    /// Sends `req` through the codec with a fresh id; checks the reply carries it.
    pub(in crate::remote) fn call(server: &mut Server, id: &mut u64, req: Request) -> Reply {
        *id += 1;
        let msg = encode(&Envelope { id: *id, body: req }).unwrap();
        let env = reply_to(server, &msg);
        assert_eq!(env.id, *id);
        env.body
    }

    pub(in crate::remote) fn open(server: &mut Server, id: &mut u64, q: &HistQuery) -> RowsHead {
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: encode(q).unwrap(),
        };
        match call(server, id, req) {
            Reply::Rows(head) => head,
            r => panic!("{q:?}: {r:?}"),
        }
    }

    pub(in crate::remote) fn failed(r: &Reply) -> bool {
        matches!(r, Reply::Failed(_))
    }

    /// Opens `q` through the server and checks every fact and row against the direct build.
    fn compare(server: &mut Server, heap: &Arc<Heap>, q: &HistQuery, id: &mut u64) {
        let direct = Histogram::build(Arc::clone(heap), q);
        let rows = open(server, id, q);
        let columns = direct.columns();
        assert_eq!(rows.columns.len(), columns.len(), "{q:?}");
        for (got, want) in rows.columns.iter().zip(&columns) {
            assert_eq!(got.name, want.name);
            assert_eq!(got.width.to_bits(), want.width.to_bits());
            assert_eq!(got.kind, want.kind);
            assert_eq!(got.flex, want.flex);
        }
        let n = direct.row_count();
        assert_eq!(rows.row_count, n, "{q:?}");
        let sortable: Vec<bool> = (0..columns.len()).map(|c| direct.sortable(c)).collect();
        assert_eq!(rows.sortable, sortable, "{q:?}");
        let order = direct
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap(), d));
        assert_eq!(rows.sort_order, order, "{q:?}");
        assert_eq!(rows.owner_sorts, direct.owner_sorts());
        assert_eq!(decode::<HistInfo>(&rows.info).unwrap(), direct.info());

        // Pages that do not divide the rows evenly, the last one past the end.
        let step = 3;
        let mut start = 0;
        while start < n {
            let req = Request::Fetch {
                rows: rows.handle,
                start,
                end: start + step,
            };
            let Reply::Page(page) = call(server, id, req) else {
                panic!("fetch {start}");
            };
            let want = direct.fetch(start..(start + step).min(n));
            assert_eq!(page.len(), want.len(), "{q:?} at {start}");
            for ((got, want), i) in page.iter().zip(&want).zip(start..) {
                assert_eq!(got.row.cells, want.cells, "{q:?} row {i}");
                assert_eq!(got.row.kind, want.kind, "{q:?} row {i}");
                assert_eq!(got.key, direct.row_key(i), "{q:?} row {i}");
                assert_eq!(got.target, direct.target(i), "{q:?} row {i}");
                if let Some(key) = got.key {
                    let req = Request::RowOfKey {
                        rows: rows.handle,
                        key,
                    };
                    let Reply::RowOfKey(row) = call(server, id, req) else {
                        panic!("row of key {key}");
                    };
                    assert_eq!(row, direct.row_of_key(key));
                }
            }
            start += step;
        }
        let req = Request::RowOfKey {
            rows: rows.handle,
            key: 0x7fff_0000,
        };
        let Reply::RowOfKey(row) = call(server, id, req) else {
            panic!("row of a missing key");
        };
        assert_eq!(row, direct.row_of_key(0x7fff_0000));
        let req = Request::CloseRows { rows: rows.handle };
        assert!(matches!(call(server, id, req), Reply::Closed));
    }

    #[test]
    fn histogram_through_the_server_matches_the_direct_one() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let mut id = 0;
        compare(&mut server, &heap, &HistQuery::default(), &mut id);
        let filtered = HistQuery {
            sort: HistCol::Name,
            descending: false,
            filter: "example".to_owned(),
            regex: false,
            grouping: HistogramGrouping::Package,
            scope: HistScope::Heap,
        };
        compare(&mut server, &heap, &filtered, &mut id);
        // `com.example` (the loader), `com.example.a` and `com.example.b`.
        assert_eq!(
            Histogram::build(Arc::clone(&heap), &filtered).row_count(),
            3
        );
        assert!(Histogram::build(Arc::clone(&heap), &HistQuery::default()).row_count() >= 7);
        let bad_regex = HistQuery {
            filter: "(".to_owned(),
            regex: true,
            ..HistQuery::default()
        };
        compare(&mut server, &heap, &bad_regex, &mut id);
        assert!(
            Histogram::build(Arc::clone(&heap), &bad_regex)
                .error
                .is_some()
        );
    }

    #[test]
    fn dump_info_matches_the_direct_answer() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let req = Request::Ask {
            kind: GetDumpInfo::KIND,
            body: encode(&GetDumpInfo).unwrap(),
        };
        let Reply::Answer(bytes) = call(&mut server, &mut 0, req) else {
            panic!("no answer");
        };
        let got: DumpInfo = decode(&bytes).unwrap();
        assert_eq!(got, GetDumpInfo.answer(&heap));
        assert!(got.counts.objects > 0);
    }

    #[test]
    fn what_cannot_be_served_fails() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        let mut id = 0;
        let q = HistQuery::default();
        // No heap yet.
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: encode(&q).unwrap(),
        };
        assert!(failed(&call(&mut server, &mut id, req)));

        server.set_heap(Arc::clone(&heap));
        // Unknown handle.
        let fetch = |rows| Request::Fetch {
            rows,
            start: 0,
            end: 10,
        };
        assert!(failed(&call(&mut server, &mut id, fetch(99))));
        // Closed handle.
        let first = open(&mut server, &mut id, &q).handle;
        let close = Request::CloseRows { rows: first };
        assert!(matches!(
            call(&mut server, &mut id, close.clone()),
            Reply::Closed
        ));
        assert!(failed(&call(&mut server, &mut id, fetch(first))));
        assert!(failed(&call(&mut server, &mut id, close)));
        // The histogram is sorted by its owner, not by the server.
        let second = open(&mut server, &mut id, &q).handle;
        assert_ne!(second, first);
        let sort = Request::SortRows {
            rows: second,
            col: 1,
            descending: true,
        };
        assert!(failed(&call(&mut server, &mut id, sort)));
        // A new heap drops the open rows; handles are not reused.
        server.set_heap(Arc::clone(&heap));
        assert!(failed(&call(&mut server, &mut id, fetch(second))));
        let third = open(&mut server, &mut id, &q).handle;
        assert!(third != first && third != second);
        // A spec, a question or a message that does not decode.
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: vec![0xff, 0xff],
        };
        assert!(failed(&call(&mut server, &mut id, req)));
        let req = Request::Ask {
            kind: GetDumpInfo::KIND,
            body: vec![1, 2, 3],
        };
        assert!(failed(&call(&mut server, &mut id, req)));
        let env = reply_to(&mut server, &[7, 0xff, 0xff]);
        assert_eq!(env.id, 7);
        assert!(failed(&env.body));
        let env = reply_to(&mut server, &[]);
        assert!(failed(&env.body));
    }

    /// The same comparison over `${VERNE_FIXTURES}/graph-g1.hprof`, for every grouping, scope,
    /// column and direction.
    #[test]
    #[ignore = "needs VERNE_FIXTURES"]
    fn fixture_histograms_through_the_server_match() {
        let dir = std::env::var("VERNE_FIXTURES")
            .expect("set VERNE_FIXTURES to the folder that holds graph-g1.hprof");
        let path = std::path::Path::new(&dir).join("graph-g1.hprof");
        let dump =
            std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let heap = heap_of(dump);
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let mut id = 0;
        for grouping in [
            HistogramGrouping::Class,
            HistogramGrouping::Superclass,
            HistogramGrouping::ClassLoader,
            HistogramGrouping::Package,
        ] {
            for scope in [HistScope::Heap, HistScope::Unreachable] {
                for col in 0..5 {
                    for descending in [false, true] {
                        let q = HistQuery {
                            sort: HistCol::from_index(col),
                            descending,
                            grouping,
                            scope,
                            ..HistQuery::default()
                        };
                        compare(&mut server, &heap, &q, &mut id);
                    }
                }
            }
        }
    }
}

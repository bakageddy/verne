//! The wire types of the protocol (see the [module docs](super)) and their codec.
//!
//! A page's cells are [`SharedString`](gpui_kit::SharedString)s: they serialize as the `str`
//! they hold, and each decodes straight into its own string (no `String` in between).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::dump::DumpInfo;
use crate::ui::vtable::{ColumnSpec, Row, Target};

/// The server's name of an open source.
pub(crate) type Handle = u32;

/// The flat sources a client can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RowsKind {
    /// The class histogram (spec: a `HistQuery`).
    Histogram,
    /// An object's fields and elements (spec: the object id).
    Fields,
    /// A collection's members (spec: the object id).
    Contents,
    /// A class's instances (spec: an `InstSpec`).
    Instances,
    /// The strings a search finds (spec: a `FindSpec`).
    FoundStrings,
    /// The system properties (spec: a `PropsSpec`).
    Properties,
}

/// The trees a client can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TreeKind {
    /// The dominator tree (spec: a `DomSpec`).
    Dominators,
    /// An object's outgoing or incoming references (spec: a `RefSpec`).
    References,
    /// The shortest paths from GC roots to an object (spec: a `PathSpec`).
    Paths,
    /// The threads with their frames and what each holds (spec: nothing).
    Threads,
    /// A summary view's rows (spec: a `SummarySpec`).
    Summary,
}

/// The questions a client can ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AskKind {
    /// What the overview shows about the dump.
    DumpInfo,
    /// How much memory the server holds.
    ServerMemory,
    /// What the main window reads of an object.
    ObjectFacts,
    /// A class's name.
    ClassName,
    /// The go-to box's matches.
    GoMatches,
    /// What the object panel's header shows of an object.
    ObjectHeader,
    /// The classes and objects that retain most (the overview's).
    Biggest,
    /// What the dump tells of the JVM.
    Jvm,
    /// The leak report.
    LeakReport,
    /// The text find strings looks for to list the strings with a string's text.
    SearchText,
}

/// Where the dump to open is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DumpRef {
    /// A file path, for a native server.
    Path(String),
    /// A URL the server reads with Range requests.
    Url(String),
    /// The file the user picked, which the host hands to the server beside the message.
    Picked,
}

/// What a client asks the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Request {
    /// Build a source of `kind` from `spec` (the postcard of its spec); answered
    /// [`Reply::Rows`].
    OpenRows { kind: RowsKind, spec: Vec<u8> },
    /// Rows `start..end` of a source; answered [`Reply::Page`].
    Fetch { rows: Handle, start: u64, end: u64 },
    /// The same rows ordered by column `col`, as a new source; answered [`Reply::Rows`].
    SortRows {
        rows: Handle,
        col: u32,
        descending: bool,
    },
    /// The row whose key is `key`; answered [`Reply::RowOfKey`].
    RowOfKey { rows: Handle, key: u32 },
    /// Drop a source; answered [`Reply::Closed`].
    CloseRows { rows: Handle },
    /// Build a tree of `kind` from `spec` (the postcard of its spec) with its first level
    /// listed; answered [`Reply::Tree`].
    OpenTree { kind: TreeKind, spec: Vec<u8> },
    /// Visible rows `start..end` of a tree; answered [`Reply::TreePage`].
    TreeRows { tree: Handle, start: u64, end: u64 },
    /// Expand or collapse visible row `row`; answered [`Reply::TreeChanged`].
    ToggleTree { tree: Handle, row: u64 },
    /// Order every level by column `col`, keeping the expanded nodes expanded; answered
    /// [`Reply::Tree`] under the same handle.
    SortTree {
        tree: Handle,
        col: u32,
        descending: bool,
    },
    /// Expand the nodes down to the one that stands for `object`; answered
    /// [`Reply::Revealed`].
    RevealInTree { tree: Handle, object: u32 },
    /// Build the comparison of the baseline and the heap that `spec` (the postcard of a
    /// [`DiffSpec`](crate::ui::views::summary::DiffSpec)) describes, as a tree; answered
    /// [`Reply::Tree`], or [`Reply::Failed`] when no baseline is open.
    OpenDiff { spec: Vec<u8> },
    /// Drop a tree; answered [`Reply::Closed`].
    CloseTree { tree: Handle },
    /// A question of `kind` (`body` is its postcard); answered [`Reply::Answer`].
    Ask { kind: AskKind, body: Vec<u8> },
    /// Index the dump at `source` and serve it from now on; answered with zero or more
    /// [`Reply::Progress`], then [`Reply::Opened`]. Served without a heap.
    OpenDump { source: DumpRef },
    /// Start the SQL query `text`, keeping at most `max_rows` rows (and never more than the
    /// server's cap); answered [`Reply::QueryStarted`] at once, the query running.
    StartQuery { text: String, max_rows: u64 },
    /// Take the parts of a running query that arrive within a short wait; answered
    /// [`Reply::QueryStep`].
    StepQuery { query: Handle },
}

/// What the server answers to one [`Request`] (one reply, except for
/// [`Request::OpenDump`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Reply {
    /// A source was opened.
    Rows(RowsHead),
    /// The rows asked for, in order.
    Page(Vec<PageRow>),
    /// The row of the key, if the source has it.
    RowOfKey(Option<u64>),
    /// The source or tree was dropped.
    Closed,
    /// A tree was opened or sorted.
    Tree(TreeHead),
    /// The visible rows asked for, in order.
    TreePage(Vec<TreeRow>),
    /// A row was toggled (or was a leaf): the visible rows now.
    TreeChanged { row_count: u64 },
    /// The row of the revealed node (`None` when the tree does not show the object, and
    /// then nothing changed), and the visible rows now.
    Revealed { row: Option<u64>, row_count: u64 },
    /// The postcard of the question's answer.
    Answer(Vec<u8>),
    /// A stage of building the index started (its name).
    Progress(String),
    /// The dump was opened and is served from now on.
    Opened(Box<DumpInfo>),
    /// A query was started under this handle.
    QueryStarted(Handle),
    /// Where a query stands after a [`Request::StepQuery`].
    QueryStep(QueryStep),
    /// Why the request could not be served.
    Failed(String),
}

/// Where a running query stands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueryStep {
    /// Rows so far.
    pub rows: u64,
    pub state: QueryState,
}

/// Whether a query runs, ended or failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum QueryState {
    Running,
    /// The query ended: its handle is an open source from now on.
    Done(Box<QueryDone>),
    /// The query failed (its error as the SQL view says it); its handle is gone.
    Failed(String),
}

/// What a query's end tells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueryDone {
    /// From its start to its end.
    pub seconds: f64,
    /// The row limit, when it cut the result.
    pub cut_at: Option<u64>,
    /// Bytes of the batches the server holds for it.
    pub held_bytes: u64,
    /// The result as an open source, under the query's handle.
    pub head: RowsHead,
}

/// What a client knows about an open source without fetching rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RowsHead {
    /// The name later requests use.
    pub handle: Handle,
    pub columns: Vec<ColumnSpec>,
    pub row_count: u64,
    /// Per column, whether it sorts.
    pub sortable: Vec<bool>,
    /// The order of the rows: `(column, descending)`.
    pub sort_order: Option<(u32, bool)>,
    /// Whether the client sorts by opening the source again with another spec (true), or
    /// with [`Request::SortRows`] (false).
    pub owner_sorts: bool,
    /// The postcard of the source's [`FromSpec::Info`](super::FromSpec::Info).
    pub info: Vec<u8>,
}

/// One row of a page, with what the table reads of it besides its cells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PageRow {
    pub row: Row,
    /// Its stable key (`RowSource::row_key`).
    pub key: Option<u32>,
    /// The object it stands for (`RowSource::target`).
    pub target: Option<Target>,
    /// The columns whose cells are drawn dimmed (`RowSource::faint`): a SQL result's nulls;
    /// empty, one byte on the wire and no allocation, for every other table.
    pub faint: Vec<u32>,
}

/// What a client knows about an open tree without fetching rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TreeHead {
    /// The name later requests use.
    pub handle: Handle,
    pub columns: Vec<ColumnSpec>,
    /// Visible rows.
    pub row_count: u64,
    /// Per column, whether it sorts.
    pub sortable: Vec<bool>,
    /// The order of each level's children: `(column, descending)`.
    pub sort_order: Option<(u32, bool)>,
    /// The postcard of the tree's [`FromTreeSpec::Info`](super::FromTreeSpec::Info).
    pub info: Vec<u8>,
}

/// One visible row of a tree, with its place in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TreeRow {
    pub row: Row,
    /// 0 for the first level.
    pub depth: u32,
    pub expandable: bool,
    pub expanded: bool,
    /// The child indices from the root down to it: its key while the order stays.
    pub path: Vec<u32>,
    /// The object it stands for.
    pub target: Option<Target>,
}

/// A message with the id that pairs a reply with its request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Envelope<T> {
    /// Picked by the client; the reply carries its request's.
    pub id: u64,
    pub body: T,
}

/// `value` as postcard bytes.
pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, postcard::Error> {
    postcard::to_allocvec(value)
}

/// A value from postcard bytes (the whole of `bytes`: trailing bytes are an error).
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, postcard::Error> {
    match postcard::take_from_bytes(bytes)? {
        (value, []) => Ok(value),
        _ => Err(postcard::Error::DeserializeBadEncoding),
    }
}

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
}

/// The questions a client can ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AskKind {
    /// What the overview shows about the dump.
    DumpInfo,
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
    /// A question of `kind` (`body` is its postcard); answered [`Reply::Answer`].
    Ask { kind: AskKind, body: Vec<u8> },
    /// Index the dump at `source` and serve it from now on; answered with zero or more
    /// [`Reply::Progress`], then [`Reply::Opened`]. Served without a heap.
    OpenDump { source: DumpRef },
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
    /// The source was dropped.
    Closed,
    /// The postcard of the question's answer.
    Answer(Vec<u8>),
    /// A stage of building the index started (its name).
    Progress(String),
    /// The dump was opened and is served from now on.
    Opened(Box<DumpInfo>),
    /// Why the request could not be served.
    Failed(String),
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

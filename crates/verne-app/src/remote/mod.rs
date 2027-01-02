//! The app's data layer as messages, for a client that does not hold the index (the browser
//! build, where the index lives in a Web Worker). Nothing here uses GPUI's `App`, `Context` or
//! `Window`: the server side runs wherever the index is.
//!
//! The client sends [`Request`]s and the server answers each with one [`Reply`] (an
//! [`Request::OpenDump`] has [`Reply::Progress`] messages before it). On the wire
//! both travel in an [`Envelope`] with an id the client picks; the reply carries the id of its
//! request, so replies may be matched to requests in any order. Messages are `postcard`
//! ([`encode`], [`decode`]); specs, infos, questions and answers are nested postcard byte
//! strings, so the envelope does not change when a source or a question is added.
//!
//! The server opens the dump itself, since it holds the index: [`Request::OpenDump`] names
//! it with a [`DumpRef`] (a file path, a URL read with Range requests, or the file the user
//! picked, which the host hands the server beside the message). The server's opener turns
//! that into a source, then the server scans and indexes it in memory, sending a
//! [`Reply::Progress`] with the name of each stage as it starts (`scan` first), and answers
//! [`Reply::Opened`] with the dump's [`DumpInfo`]. From then on it serves that dump and every
//! source opened before is dropped; when the open fails ([`Reply::Failed`]: the opener refused,
//! the bytes are not a dump, or the dump has more objects than the server's limit, which on
//! wasm32 keeps the index within 4 GiB) it keeps what it had. This is the one request served
//! without a heap; all replies to it carry its id.
//!
//! A flat source ([`FromSpec`]) is opened with [`Request::OpenRows`]: its [`RowsKind`] and the
//! postcard of its spec (the view's query). The server builds it and answers
//! [`Reply::Rows`] with a [`RowsHead`]: the handle the later requests name it by, its columns,
//! row count, sort facts and the postcard of its [`FromSpec::Info`]. The client then pages
//! through it with [`Request::Fetch`] (rows `start..end`, clamped to the row count), each
//! [`PageRow`] carrying the row's cells, key and target, and finds a row again by its key with
//! [`Request::RowOfKey`]. A source that sorts itself (`owner_sorts` false) answers
//! [`Request::SortRows`] with the head of a new source; the old handle stays open. A source
//! whose owner sorts is opened again with another spec instead. [`Request::CloseRows`] drops
//! a source; a handle is never reused by the same server.
//!
//! A question with one answer ([`Ask`]) is sent as [`Request::Ask`]: its [`AskKind`] and its
//! postcard; the server answers [`Reply::Answer`] with the postcard of its answer.
//!
//! Anything the server cannot serve (no heap yet, an unknown handle, a message or a spec that
//! does not decode) is answered [`Reply::Failed`] with a short reason. When the server is
//! given a new heap, every open source is dropped.
//!
//! [`Request`]: proto::Request
//! [`Request::OpenRows`]: proto::Request::OpenRows
//! [`Request::Fetch`]: proto::Request::Fetch
//! [`Request::RowOfKey`]: proto::Request::RowOfKey
//! [`Request::SortRows`]: proto::Request::SortRows
//! [`Request::CloseRows`]: proto::Request::CloseRows
//! [`Request::Ask`]: proto::Request::Ask
//! [`Request::OpenDump`]: proto::Request::OpenDump
//! [`DumpRef`]: proto::DumpRef
//! [`DumpInfo`]: dump::DumpInfo
//! [`Reply`]: proto::Reply
//! [`Reply::Rows`]: proto::Reply::Rows
//! [`Reply::Answer`]: proto::Reply::Answer
//! [`Reply::Progress`]: proto::Reply::Progress
//! [`Reply::Opened`]: proto::Reply::Opened
//! [`Reply::Failed`]: proto::Reply::Failed
//! [`Envelope`]: proto::Envelope
//! [`RowsHead`]: proto::RowsHead
//! [`PageRow`]: proto::PageRow
//! [`encode`]: proto::encode
//! [`decode`]: proto::decode

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the client that calls this lands in the next change"
    )
)]

pub(crate) mod client;
pub(crate) mod dump;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod loopback;
pub(crate) mod proto;
#[cfg(target_family = "wasm")]
pub(crate) mod selftest;
mod server;
#[cfg(test)]
mod testheap;
#[cfg(target_family = "wasm")]
pub(crate) mod web;

use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::adapter::Heap;
use crate::ui::paged::RowSource;

use proto::{AskKind, RowsKind};

/// A flat source the server can build from a description of it.
pub(crate) trait FromSpec: RowSource + Sized {
    /// The kind a client names it by in [`Request::OpenRows`](proto::Request::OpenRows).
    const KIND: RowsKind;
    /// What to build (the view's query).
    type Spec: Serialize + DeserializeOwned + Send + 'static;
    /// Facts about the built rows a view reads without asking again.
    type Info: Serialize + DeserializeOwned + Clone + Send + Sync + 'static;
    /// Builds the rows `spec` describes over `heap`.
    fn build(heap: &Arc<Heap>, spec: &Self::Spec) -> Self;
    /// The facts the client keeps next to the rows' head.
    fn info(&self) -> Self::Info;
}

/// A question with one answer.
pub(crate) trait Ask: Serialize + DeserializeOwned + Send + 'static {
    /// The kind a client names it by in [`Request::Ask`](proto::Request::Ask).
    const KIND: AskKind;
    /// What the server answers.
    type Answer: Serialize + DeserializeOwned + Send + 'static;
    /// Answers the question over `heap`.
    fn answer(&self, heap: &Arc<Heap>) -> Self::Answer;
}

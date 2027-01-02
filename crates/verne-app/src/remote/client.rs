//! The client side of the protocol: sends [`Request`]s over a [`Transport`] and resolves each
//! call when its reply is delivered. No threads and no GPUI types, so it builds for the
//! browser too.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::channel::oneshot;

use super::dump::DumpInfo;
use super::proto::{
    DumpRef, Envelope, PageRow, Reply, Request, RowsHead, TreeHead, TreeRow, decode, encode,
};
use super::{Ask, FromSpec, FromTreeSpec};
use crate::records::Records;
use crate::ui::views::summary::DiffSpec;

/// Carries encoded `Envelope<Request>`s to the server; replies come back through
/// [`Client::deliver`].
pub(crate) trait Transport: Send + Sync + 'static {
    /// Err when the server is gone.
    fn send(&self, msg: Vec<u8>) -> Result<(), String>;
}

/// What a call hands each [`Reply::Progress`] to.
type OnProgress = Arc<Mutex<dyn FnMut(String) + Send>>;

/// A call waiting for its reply.
struct Pending {
    tx: oneshot::Sender<Reply>,
    /// `None` for a call that takes no progress.
    on_progress: Option<OnProgress>,
}

/// The calls waiting for a reply, by id; `None` once disconnected.
type Waiting = Option<HashMap<u64, Pending>>;

/// Talks to one server: pairs every reply with the call that waits for it.
pub(crate) struct Client {
    transport: Box<dyn Transport>,
    /// The id the next call gets.
    next: AtomicU64,
    waiting: Mutex<Waiting>,
}

fn gone() -> Reply {
    Reply::Failed("the server is gone".to_owned())
}

/// Why `reply` is not the one a request expects.
fn unexpected(reply: Reply) -> String {
    let name = match reply {
        Reply::Failed(e) => return e,
        Reply::Rows(_) => "rows",
        Reply::Page(_) => "a page",
        Reply::RowOfKey(_) => "a row of a key",
        Reply::Closed => "closed",
        Reply::Answer(_) => "an answer",
        Reply::Progress(_) => "progress",
        Reply::Opened(_) => "opened",
        Reply::Tree(_) => "a tree",
        Reply::TreePage(_) => "a page of a tree",
        Reply::TreeChanged { .. } => "a changed tree",
        Reply::Revealed { .. } => "revealed",
        Reply::QueryStarted(_) => "a started query",
        Reply::QueryStep(_) => "a query's step",
    };
    format!("unexpected reply: {name}")
}

impl Client {
    pub(crate) fn new(transport: impl Transport) -> Arc<Self> {
        Arc::new(Self {
            transport: Box::new(transport),
            next: AtomicU64::new(1),
            waiting: Mutex::new(Some(HashMap::new())),
        })
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `req`; resolves to its reply, or `Reply::Failed` when the server is gone.
    pub(crate) fn call(&self, req: Request) -> impl Future<Output = Reply> + Send + use<> {
        self.send(req, None)
    }

    /// [`Client::call`], handing each [`Reply::Progress`] for it to `on_progress`.
    fn send(
        &self,
        req: Request,
        on_progress: Option<OnProgress>,
    ) -> impl Future<Output = Reply> + Send + use<> {
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let queued = match self.waiting().as_mut() {
            Some(waiting) => {
                waiting.insert(id, Pending { tx, on_progress });
                None
            }
            None => Some((tx, gone())),
        };
        let failed = queued.or_else(|| {
            let sent = encode(&Envelope { id, body: req })
                .map_err(|e| format!("cannot encode the request: {e}"))
                .and_then(|msg| self.transport.send(msg));
            let e = sent.err()?;
            let pending = self.waiting().as_mut().and_then(|w| w.remove(&id))?;
            Some((pending.tx, Reply::Failed(e)))
        });
        if let Some((tx, reply)) = failed {
            // The receiver is still here, so this cannot fail.
            tx.send(reply).ok();
        }
        async move { rx.await.unwrap_or_else(|_| gone()) }
    }

    /// The transport hands every encoded `Envelope<Reply>` from the server here.
    pub(crate) fn deliver(&self, msg: &[u8]) {
        let (id, body) = match decode::<Envelope<Reply>>(msg) {
            Ok(env) => (env.id, env.body),
            Err(e) => match postcard::take_from_bytes::<u64>(msg) {
                Ok((id, _)) => (id, Reply::Failed(format!("undecodable reply: {e}"))),
                Err(_) => return,
            },
        };
        if let Reply::Progress(stage) = body {
            let on_progress = self
                .waiting()
                .as_ref()
                .and_then(|w| w.get(&id))
                .and_then(|p| p.on_progress.clone());
            // Called without the lock held, so it may call the client.
            if let Some(on_progress) = on_progress {
                (on_progress.lock().unwrap_or_else(PoisonError::into_inner))(stage);
            }
            return;
        }
        let pending = self.waiting().as_mut().and_then(|w| w.remove(&id));
        if let Some(pending) = pending {
            // The caller may have stopped waiting.
            pending.tx.send(body).ok();
        }
    }

    /// Every call waiting now, and every later one, resolves to `Reply::Failed`.
    pub(crate) fn disconnect(&self) {
        let waiting = self.waiting().take();
        for pending in waiting.into_iter().flat_map(HashMap::into_values) {
            pending.tx.send(gone()).ok();
        }
    }

    /// Opens the dump at `source` on the server, which serves it from then on (every open
    /// source of the dump before is dropped); `on_progress` hears each stage of the index
    /// build as it starts.
    #[cfg_attr(
        not(any(test, target_family = "wasm")),
        expect(dead_code, reason = "the native host of a remote open calls this")
    )]
    pub(crate) fn open_dump<P: FnMut(String) + Send + 'static>(
        &self,
        source: DumpRef,
        on_progress: P,
    ) -> impl Future<Output = Result<DumpInfo, String>> + Send + use<P> {
        let on_progress: OnProgress = Arc::new(Mutex::new(on_progress));
        let call = self.send(Request::OpenDump { source }, Some(on_progress));
        async move {
            match call.await {
                Reply::Opened(info) => Ok(*info),
                r => Err(unexpected(r)),
            }
        }
    }

    /// Typed: asks `q`.
    pub(crate) fn ask<Q: Ask>(
        &self,
        q: &Q,
    ) -> impl Future<Output = Result<Q::Answer, String>> + Send + use<Q> {
        let call = encode(q)
            .map_err(|e| format!("cannot encode the question: {e}"))
            .map(|body| {
                self.call(Request::Ask {
                    kind: Q::KIND,
                    body,
                })
            });
        async move {
            match call?.await {
                Reply::Answer(bytes) => {
                    decode(&bytes).map_err(|e| format!("undecodable answer: {e}"))
                }
                r => Err(unexpected(r)),
            }
        }
    }
}

/// An open source on the server. Dropping it sends `CloseRows` (the reply is ignored).
pub(crate) struct RemoteRows {
    client: Arc<Client>,
    head: RowsHead,
}

impl Drop for RemoteRows {
    fn drop(&mut self) {
        // The request is sent on the call; its reply is dropped with the future.
        drop(self.client.call(Request::CloseRows {
            rows: self.head.handle,
        }));
    }
}

impl RemoteRows {
    /// Opens the `S` that `spec` describes; fails early if the head's info does not decode as
    /// `S::Info`.
    pub(crate) fn open<S: FromSpec>(
        client: &Arc<Client>,
        spec: &S::Spec,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<S> {
        let client = Arc::clone(client);
        let call = encode(spec)
            .map_err(|e| format!("cannot encode the spec: {e}"))
            .map(|spec| {
                client.call(Request::OpenRows {
                    kind: S::KIND,
                    spec,
                })
            });
        async move {
            match call?.await {
                Reply::Rows(head) => {
                    let rows = Self { client, head };
                    // On failure `rows` drops here, which closes it.
                    rows.info::<S>().map(|_| rows)
                }
                r => Err(unexpected(r)),
            }
        }
    }

    pub(crate) fn head(&self) -> &RowsHead {
        &self.head
    }

    pub(crate) fn info<S: FromSpec>(&self) -> Result<S::Info, String> {
        decode(&self.head.info).map_err(|e| format!("undecodable info: {e}"))
    }

    pub(crate) fn fetch(
        &self,
        rows: Range<u64>,
    ) -> impl Future<Output = Result<Vec<PageRow>, String>> + Send + use<> {
        let call = self.client.call(Request::Fetch {
            rows: self.head.handle,
            start: rows.start,
            end: rows.end,
        });
        async move {
            match call.await {
                Reply::Page(page) => Ok(page),
                r => Err(unexpected(r)),
            }
        }
    }

    /// The same rows in another order, as a new open source.
    pub(crate) fn sorted(
        &self,
        col: usize,
        descending: bool,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<> {
        let client = Arc::clone(&self.client);
        let call = u32::try_from(col)
            .map_err(|_| format!("no column {col}"))
            .map(|col| {
                client.call(Request::SortRows {
                    rows: self.head.handle,
                    col,
                    descending,
                })
            });
        async move {
            match call?.await {
                Reply::Rows(head) => Ok(Self { client, head }),
                r => Err(unexpected(r)),
            }
        }
    }

    pub(crate) fn row_of_key(
        &self,
        key: u32,
    ) -> impl Future<Output = Result<Option<u64>, String>> + Send + use<> {
        let call = self.client.call(Request::RowOfKey {
            rows: self.head.handle,
            key,
        });
        async move {
            match call.await {
                Reply::RowOfKey(row) => Ok(row),
                r => Err(unexpected(r)),
            }
        }
    }
}

/// A SQL query running on the server. Dropping it before it ends sends `CloseRows`, which
/// stops it (the reply is ignored).
#[cfg(feature = "sql")]
#[cfg_attr(
    not(any(test, target_family = "wasm")),
    expect(dead_code, reason = "the SQL view runs its queries here")
)]
pub(crate) struct RemoteQuery {
    client: Arc<Client>,
    handle: super::proto::Handle,
    /// Set once the query ended or failed: its handle is then no longer a running query's.
    ended: bool,
}

/// What a finished query gives: its rows as an open source, and the facts of its end.
#[cfg(feature = "sql")]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the SQL view runs its queries here")
)]
pub(crate) struct FinishedQuery {
    pub rows: RemoteRows,
    pub seconds: f64,
    /// The row limit, when it cut the result.
    pub cut_at: Option<u64>,
    /// Bytes of the batches the server holds for it.
    pub held_bytes: u64,
}

#[cfg(feature = "sql")]
impl Drop for RemoteQuery {
    fn drop(&mut self) {
        if !self.ended {
            drop(self.client.call(Request::CloseRows { rows: self.handle }));
        }
    }
}

#[cfg(feature = "sql")]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the SQL view runs its queries here")
)]
impl RemoteQuery {
    /// Starts the query `text` on the server, keeping at most `max_rows` rows.
    pub(crate) fn start(
        client: &Arc<Client>,
        text: &str,
        max_rows: u64,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<> {
        let client = Arc::clone(client);
        let call = client.call(Request::StartQuery {
            text: text.to_owned(),
            max_rows,
        });
        async move {
            match call.await {
                Reply::QueryStarted(handle) => Ok(Self {
                    client,
                    handle,
                    ended: false,
                }),
                r => Err(unexpected(r)),
            }
        }
    }

    /// The handle the query, and its result once it ends, is named by.
    pub(crate) fn handle(&self) -> super::proto::Handle {
        self.handle
    }

    /// Steps the query until it ends, telling `on_rows` the rows so far after each step; its
    /// rows and the facts of its end, or its error. Dropping the future stops the query.
    pub(crate) fn finish<F: FnMut(u64) + Send + 'static>(
        mut self,
        mut on_rows: F,
    ) -> impl Future<Output = Result<FinishedQuery, String>> + Send + use<F> {
        use super::proto::QueryState;
        async move {
            loop {
                let step = match self
                    .client
                    .call(Request::StepQuery { query: self.handle })
                    .await
                {
                    Reply::QueryStep(step) => step,
                    r => return Err(unexpected(r)),
                };
                match step.state {
                    QueryState::Running => on_rows(step.rows),
                    QueryState::Failed(e) => {
                        // The server has let go of the handle.
                        self.ended = true;
                        drop(self);
                        return Err(e);
                    }
                    QueryState::Done(done) => {
                        self.ended = true;
                        on_rows(step.rows);
                        let rows = RemoteRows {
                            client: Arc::clone(&self.client),
                            head: done.head,
                        };
                        return Ok(FinishedQuery {
                            rows,
                            seconds: done.seconds,
                            cut_at: done.cut_at,
                            held_bytes: done.held_bytes,
                        });
                    }
                }
            }
        }
    }
}

/// An open tree on the server. Dropping it sends `CloseTree` (the reply is ignored).
///
/// Its calls are sent when made, so the server serves them in the order they were made.
pub(crate) struct RemoteTree {
    client: Arc<Client>,
    /// The head as opened.
    head: TreeHead,
}

impl Drop for RemoteTree {
    fn drop(&mut self) {
        // The request is sent on the call; its reply is dropped with the future.
        drop(self.client.call(Request::CloseTree {
            tree: self.head.handle,
        }));
    }
}

impl RemoteTree {
    /// Opens the `S` that `spec` describes; fails early if the head's info does not decode as
    /// `S::Info`.
    pub(crate) fn open<S: FromTreeSpec>(
        client: &Arc<Client>,
        spec: &S::Spec,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<S> {
        Self::open_with::<S>(client, encode(spec), |spec| Request::OpenTree {
            kind: S::KIND,
            spec,
        })
    }

    /// Opens the comparison that `spec` describes, over the server's baseline and heap.
    pub(crate) fn open_diff(
        client: &Arc<Client>,
        spec: &DiffSpec,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<> {
        Self::open_with::<Records>(client, encode(spec), |spec| Request::OpenDiff { spec })
    }

    /// Sends the request `ask` makes of `spec` (encoded); the reply opens an `S`.
    fn open_with<S: FromTreeSpec>(
        client: &Arc<Client>,
        spec: Result<Vec<u8>, postcard::Error>,
        ask: fn(Vec<u8>) -> Request,
    ) -> impl Future<Output = Result<Self, String>> + Send + use<S> {
        let client = Arc::clone(client);
        let call = spec
            .map_err(|e| format!("cannot encode the spec: {e}"))
            .map(|spec| client.call(ask(spec)));
        async move {
            match call?.await {
                Reply::Tree(head) => {
                    let tree = Self { client, head };
                    // On failure `tree` drops here, which closes it.
                    tree.info::<S>().map(|_| tree)
                }
                r => Err(unexpected(r)),
            }
        }
    }

    /// The head as opened (a sort answers a new one, which the caller keeps).
    pub(crate) fn head(&self) -> &TreeHead {
        &self.head
    }

    pub(crate) fn info<S: FromTreeSpec>(&self) -> Result<S::Info, String> {
        decode(&self.head.info).map_err(|e| format!("undecodable info: {e}"))
    }

    /// Visible rows `rows`.
    pub(crate) fn rows(
        &self,
        rows: Range<u64>,
    ) -> impl Future<Output = Result<Vec<TreeRow>, String>> + Send + use<> {
        let call = self.client.call(Request::TreeRows {
            tree: self.head.handle,
            start: rows.start,
            end: rows.end,
        });
        async move {
            match call.await {
                Reply::TreePage(page) => Ok(page),
                r => Err(unexpected(r)),
            }
        }
    }

    /// Expands or collapses visible row `row`; the new row count.
    pub(crate) fn toggle(
        &self,
        row: u64,
    ) -> impl Future<Output = Result<u64, String>> + Send + use<> {
        let call = self.client.call(Request::ToggleTree {
            tree: self.head.handle,
            row,
        });
        async move {
            match call.await {
                Reply::TreeChanged { row_count } => Ok(row_count),
                r => Err(unexpected(r)),
            }
        }
    }

    /// Orders every level by column `col`; the new head (same handle).
    pub(crate) fn sort(
        &self,
        col: usize,
        descending: bool,
    ) -> impl Future<Output = Result<TreeHead, String>> + Send + use<> {
        let call = u32::try_from(col)
            .map_err(|_| format!("no column {col}"))
            .map(|col| {
                self.client.call(Request::SortTree {
                    tree: self.head.handle,
                    col,
                    descending,
                })
            });
        async move {
            match call?.await {
                Reply::Tree(head) => Ok(head),
                r => Err(unexpected(r)),
            }
        }
    }

    /// Expands down to the node that stands for `object`; its row (`None` when the tree does
    /// not show it) and the row count.
    pub(crate) fn reveal(
        &self,
        object: u32,
    ) -> impl Future<Output = Result<(Option<u64>, u64), String>> + Send + use<> {
        let call = self.client.call(Request::RevealInTree {
            tree: self.head.handle,
            object,
        });
        async move {
            match call.await {
                Reply::Revealed { row, row_count } => Ok((row, row_count)),
                r => Err(unexpected(r)),
            }
        }
    }
}

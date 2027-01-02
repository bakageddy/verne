//! The client side of the protocol: sends [`Request`]s over a [`Transport`] and resolves each
//! call when its reply is delivered. No threads and no GPUI types, so it builds for the
//! browser too.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::channel::oneshot;

use super::proto::{Envelope, PageRow, Reply, Request, RowsHead, decode, encode};
use super::{Ask, FromSpec};

/// Carries encoded `Envelope<Request>`s to the server; replies come back through
/// [`Client::deliver`].
pub(crate) trait Transport: Send + Sync + 'static {
    /// Err when the server is gone.
    fn send(&self, msg: Vec<u8>) -> Result<(), String>;
}

/// The calls waiting for a reply, by id; `None` once disconnected.
type Waiting = Option<HashMap<u64, oneshot::Sender<Reply>>>;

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
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let queued = match self.waiting().as_mut() {
            Some(waiting) => {
                waiting.insert(id, tx);
                None
            }
            None => Some((tx, gone())),
        };
        let failed = queued.or_else(|| {
            let sent = encode(&Envelope { id, body: req })
                .map_err(|e| format!("cannot encode the request: {e}"))
                .and_then(|msg| self.transport.send(msg));
            let e = sent.err()?;
            let tx = self.waiting().as_mut().and_then(|w| w.remove(&id))?;
            Some((tx, Reply::Failed(e)))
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
        let tx = self.waiting().as_mut().and_then(|w| w.remove(&id));
        if let Some(tx) = tx {
            // The caller may have stopped waiting.
            tx.send(body).ok();
        }
    }

    /// Every call waiting now, and every later one, resolves to `Reply::Failed`.
    pub(crate) fn disconnect(&self) {
        let waiting = self.waiting().take();
        for tx in waiting.into_iter().flat_map(HashMap::into_values) {
            tx.send(gone()).ok();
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

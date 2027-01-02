//! The protocol between the page and a dedicated Web Worker, both running this module.
//!
//! The worker ([`serve`]) holds a [`Server`]; the page ([`connect`]) holds a [`Client`] whose
//! transport posts to the worker. Every message, either way, is a `Uint8Array` with one
//! encoded envelope, and its buffer is transferred. The worker posts the string `"ready"`
//! once it listens; the page queues what it sends until then.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use js_sys::{Array, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::{Closure, JsValue};
use web_sys::{
    DedicatedWorkerGlobalScope, ErrorEvent, Event, MessageEvent, Worker, WorkerOptions, WorkerType,
};

use super::client::{Client, Transport};
use super::server::Server;

/// What the worker posts once its handler is installed.
const READY: &str = "ready";

/// Whether this module runs in a dedicated Web Worker (and not on the page).
pub(crate) fn in_worker() -> bool {
    js_sys::global().is_instance_of::<DedicatedWorkerGlobalScope>()
}

/// The directory of the page's URL, without its final `/` (empty off a page).
pub(crate) fn site_dir() -> String {
    let href = web_sys::window()
        .and_then(|w| w.location().href().ok())
        .unwrap_or_default();
    let end = href.find(['?', '#']).unwrap_or(href.len());
    let path = &href[..end];
    path[..path.rfind('/').unwrap_or(0)].to_owned()
}

/// Posts `bytes` as a `Uint8Array`, handing its buffer over.
fn post(
    send: impl Fn(&JsValue, &JsValue) -> Result<(), JsValue>,
    bytes: &[u8],
) -> Result<(), String> {
    let arr = Uint8Array::from(bytes);
    send(&arr, &Array::of1(&arr.buffer())).map_err(|e| format!("cannot post a message: {e:?}"))
}

/// Posts one encoded reply from the worker to the page. A function, not a closure over the
/// scope: the server's callback must be `Send`, which a JS handle is not.
fn reply(bytes: Vec<u8>) {
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    if let Err(e) = post(|m, t| scope.post_message_with_transfer(m, t), &bytes) {
        web_sys::console::error_1(&e.into());
    }
}

/// The worker's role: answers every request the page posts, until the worker is terminated.
pub(crate) fn serve() {
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let mut server = Server::new();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let Ok(msg) = ev.data().dyn_into::<Uint8Array>() else {
            return;
        };
        server.handle_bytes(&msg.to_vec(), &mut reply);
    });
    scope.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The handler lives as long as the worker.
    on_message.forget();
    if let Err(e) = scope.post_message(&JsValue::from_str(READY)) {
        web_sys::console::error_1(&e);
    }
}

/// The page's side of one worker.
struct Conn {
    worker: Worker,
    /// Whether the worker said it listens.
    ready: bool,
    /// What was sent before it did.
    queue: Vec<Vec<u8>>,
}

thread_local! {
    /// The page's workers, by the key their transport holds. The JS handles stay on this
    /// thread (the module is single-threaded); transports only carry keys.
    static CONNS: RefCell<HashMap<u64, Conn>> = RefCell::new(HashMap::new());
    /// The key the next connection gets.
    static NEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Posts to the worker under its key. Dropping it (with the last `Arc` of its client)
/// terminates the worker.
struct ToWorker(u64);

impl Transport for ToWorker {
    fn send(&self, msg: Vec<u8>) -> Result<(), String> {
        let worker = CONNS.with_borrow_mut(|conns| match conns.get_mut(&self.0) {
            Some(c) if c.ready => Ok(Some(c.worker.clone())),
            Some(c) => {
                c.queue.push(msg.clone());
                Ok(None)
            }
            None => Err("the worker is gone".to_owned()),
        })?;
        match worker {
            Some(w) => post(|m, t| w.post_message_with_transfer(m, t), &msg),
            None => Ok(()),
        }
    }
}

impl Drop for ToWorker {
    fn drop(&mut self) {
        if let Some(c) = CONNS.with_borrow_mut(|conns| conns.remove(&self.0)) {
            c.worker.terminate();
        }
    }
}

/// The worker's message: `"ready"` flushes the queue, a `Uint8Array` is a reply.
fn on_message(key: u64, client: &Weak<Client>, ev: &MessageEvent) {
    let data = ev.data();
    if data.as_string().as_deref() == Some(READY) {
        let flushed = CONNS.with_borrow_mut(|conns| {
            let c = conns.get_mut(&key)?;
            c.ready = true;
            Some((c.worker.clone(), std::mem::take(&mut c.queue)))
        });
        let Some((worker, queue)) = flushed else {
            return;
        };
        for msg in queue {
            if post(|m, t| worker.post_message_with_transfer(m, t), &msg).is_err() {
                disconnect(key, client);
                return;
            }
        }
    } else if let Ok(bytes) = data.dyn_into::<Uint8Array>()
        && let Some(client) = client.upgrade()
    {
        client.deliver(&bytes.to_vec());
    }
}

/// The worker failed: it is dropped and every call fails.
fn disconnect(key: u64, client: &Weak<Client>) {
    if let Some(c) = CONNS.with_borrow_mut(|conns| conns.remove(&key)) {
        c.worker.terminate();
    }
    if let Some(client) = client.upgrade() {
        client.disconnect();
    }
}

/// The page's role: starts a worker from `worker.js` next to the page and returns a client
/// of the server in it. If the worker cannot start, the client is disconnected.
pub(crate) fn connect() -> Arc<Client> {
    let key = NEXT.get();
    NEXT.set(key + 1);
    let client = Client::new(ToWorker(key));
    let opts = WorkerOptions::new();
    opts.set_type(WorkerType::Module);
    let worker = match Worker::new_with_options(&format!("{}/worker.js", site_dir()), &opts) {
        Ok(w) => w,
        Err(e) => {
            web_sys::console::error_2(&"cannot start the worker:".into(), &e);
            client.disconnect();
            return client;
        }
    };
    let weak = Arc::downgrade(&client);
    let on_msg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        on_message(key, &weak, &ev);
    });
    let weak = Arc::downgrade(&client);
    let on_err = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
        // A script error is an `ErrorEvent`; a worker that fails to load sends a plain event.
        let why = ev
            .dyn_ref::<ErrorEvent>()
            .map_or_else(|| "it did not load".to_owned(), ErrorEvent::message);
        web_sys::console::error_2(&"the worker failed:".into(), &why.into());
        disconnect(key, &weak);
    });
    worker.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
    worker.set_onerror(Some(on_err.as_ref().unchecked_ref()));
    // The handlers live as long as the page; once the connection is gone they do nothing.
    on_msg.forget();
    on_err.forget();
    CONNS.with_borrow_mut(|conns| {
        conns.insert(
            key,
            Conn {
                worker,
                ready: false,
                queue: Vec::new(),
            },
        );
    });
    client
}

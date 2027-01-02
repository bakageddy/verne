//! The protocol between the page and a dedicated Web Worker, both running this module.
//!
//! The worker ([`serve`]) holds a [`Server`]; the page ([`connect`]) holds a [`Client`] whose
//! transport posts to the worker. Every message, either way, is a `Uint8Array` with one
//! encoded envelope, and its buffer is transferred; a request that opens the file the user
//! picked is an object `{ bytes, file }` instead. The worker posts the string `"ready"` once
//! it listens (the page queues what it sends until then), and `"panic: ..."` when it panics.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};

use futures::channel::mpsc;
use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::{Closure, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    DedicatedWorkerGlobalScope, ErrorEvent, Event, File, HtmlInputElement, MessageEvent, Response,
    Worker, WorkerOptions, WorkerType,
};

use super::client::{Client, Transport};
use super::dump::DumpInfo;
use super::proto::DumpRef;
use super::server::Server;
use super::web_source;

/// What the worker posts once its handler is installed.
const READY: &str = "ready";

/// What leads the message the worker posts when it panics.
const PANIC: &str = "panic: ";

/// The id of the page's `<input type=file>` that dumps are picked with (`index.html`).
const PICKER: &str = "verne-pick";

/// The properties of a message that carries a picked file.
const BYTES: &str = "bytes";
const FILE: &str = "file";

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

/// The name of the dump the site serves: `None` unless `dump.json` next to the page answers
/// with a dump's facts.
pub(crate) async fn served_dump() -> Option<String> {
    let window = web_sys::window()?;
    let url = format!("{}/dump.json", site_dir());
    let resp = JsFuture::from(window.fetch_with_str(&url)).await.ok()?;
    let resp = resp.dyn_into::<Response>().ok()?;
    if !resp.ok() {
        return None;
    }
    let text = JsFuture::from(resp.text().ok()?).await.ok()?.as_string()?;
    let v = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    v.get("bytes")?;
    Some(
        v.get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("dump")
            .to_owned(),
    )
}

/// Posts `bytes` as a `Uint8Array`, handing its buffer over; with a `file`, as the object
/// `{ bytes, file }`.
fn post(
    send: impl Fn(&JsValue, &JsValue) -> Result<(), JsValue>,
    bytes: &[u8],
    file: Option<&File>,
) -> Result<(), String> {
    let arr = Uint8Array::from(bytes);
    let msg: JsValue = match file {
        None => arr.clone().into(),
        Some(file) => {
            let obj = Object::new();
            Reflect::set(&obj, &BYTES.into(), &arr)
                .and_then(|_| Reflect::set(&obj, &FILE.into(), file))
                .map_err(|e| format!("cannot build a message: {e:?}"))?;
            obj.into()
        }
    };
    send(&msg, &Array::of1(&arr.buffer())).map_err(|e| format!("cannot post a message: {e:?}"))
}

/// Posts one encoded reply from the worker to the page. A function, not a closure over the
/// scope: the server's callback must be `Send`, which a JS handle is not.
fn reply(bytes: Vec<u8>) {
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    if let Err(e) = post(|m, t| scope.post_message_with_transfer(m, t), &bytes, None) {
        web_sys::console::error_1(&e.into());
    }
}

thread_local! {
    /// In the worker: the file that came with the request being handled, for the opener.
    static PICKED: RefCell<Option<File>> = const { RefCell::new(None) };
}

/// The worker's opener: a URL or the picked file; paths are refused.
fn open(source: &DumpRef) -> Result<Arc<dyn verne_store::DumpSource>, String> {
    match source {
        DumpRef::Url(url) => web_source::open_url(url),
        DumpRef::Picked => PICKED
            .take()
            .ok_or_else(|| "no file came with the request".to_owned())
            .and_then(web_source::open_file),
        DumpRef::Path(p) => Err(format!("the browser cannot open the path {p}")),
    }
}

/// Writes a panic to the worker's console and posts it to the page, before the module traps.
fn report_panic(info: &std::panic::PanicHookInfo<'_>) {
    let msg = format!("{PANIC}{info}");
    web_sys::console::error_1(&msg.as_str().into());
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    // Nothing more can be done if this fails too.
    scope.post_message(&msg.into()).ok();
}

/// The request bytes of a worker message, keeping a file that came with them in [`PICKED`].
fn request_bytes(data: JsValue) -> Option<Vec<u8>> {
    if let Some(arr) = data.dyn_ref::<Uint8Array>() {
        return Some(arr.to_vec());
    }
    let bytes = Reflect::get(&data, &BYTES.into())
        .ok()?
        .dyn_into::<Uint8Array>()
        .ok()?;
    let file = Reflect::get(&data, &FILE.into())
        .ok()
        .and_then(|f| f.dyn_into::<File>().ok());
    PICKED.set(file);
    Some(bytes.to_vec())
}

/// The worker's role: answers every request the page posts, until the worker is terminated.
pub(crate) fn serve() {
    std::panic::set_hook(Box::new(report_panic));
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let mut server = Server::with_opener(Box::new(open));
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let Some(msg) = request_bytes(ev.data()) else {
            return;
        };
        server.handle_bytes(&msg, &mut reply);
        // A file the opener did not take belongs to no later request.
        PICKED.set(None);
    });
    scope.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The handler lives as long as the worker.
    on_message.forget();
    if let Err(e) = scope.post_message(&JsValue::from_str(READY)) {
        web_sys::console::error_1(&e);
    }
}

/// A request for the worker and the picked file that goes with it.
type Outgoing = (Vec<u8>, Option<File>);

/// The page's side of one worker.
struct Conn {
    worker: Worker,
    /// The page's client of the worker's server.
    client: Weak<Client>,
    /// Whether the worker said it listens.
    ready: bool,
    /// What was sent before it did.
    queue: Vec<Outgoing>,
}

thread_local! {
    /// The page's workers, by the key their transport holds. The JS handles stay on this
    /// thread (the module is single-threaded); transports only carry keys.
    static CONNS: RefCell<HashMap<u64, Conn>> = RefCell::new(HashMap::new());
    /// The key the next connection gets.
    static NEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// On the page: the file the next request sent carries ([`open_picked`]).
    static ATTACH: RefCell<Option<File>> = const { RefCell::new(None) };
}

/// Posts to the worker under its key. Dropping it (with the last `Arc` of its client)
/// terminates the worker.
struct ToWorker(u64);

impl Transport for ToWorker {
    fn send(&self, msg: Vec<u8>) -> Result<(), String> {
        let out = (msg, ATTACH.take());
        let now = CONNS.with_borrow_mut(move |conns| match conns.get_mut(&self.0) {
            Some(c) if c.ready => Ok(Some((c.worker.clone(), out))),
            Some(c) => {
                c.queue.push(out);
                Ok(None)
            }
            None => Err("the worker is gone".to_owned()),
        })?;
        match now {
            Some((w, (msg, file))) => post(
                |m, t| w.post_message_with_transfer(m, t),
                &msg,
                file.as_ref(),
            ),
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

/// The worker's message: `"ready"` flushes the queue, `"panic: ..."` disconnects, a
/// `Uint8Array` is a reply.
fn on_message(key: u64, client: &Weak<Client>, ev: &MessageEvent) {
    let data = ev.data();
    let text = data.as_string();
    if let Some(panic) = text.as_deref().filter(|t| t.starts_with(PANIC)) {
        web_sys::console::error_2(&"the worker panicked:".into(), &panic.into());
        disconnect(key, client);
    } else if text.as_deref() == Some(READY) {
        let flushed = CONNS.with_borrow_mut(|conns| {
            let c = conns.get_mut(&key)?;
            c.ready = true;
            Some((c.worker.clone(), std::mem::take(&mut c.queue)))
        });
        let Some((worker, queue)) = flushed else {
            return;
        };
        for (msg, file) in queue {
            if post(
                |m, t| worker.post_message_with_transfer(m, t),
                &msg,
                file.as_ref(),
            )
            .is_err()
            {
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

/// Ends every worker the page started; their clients fail every call from then on.
pub(crate) fn end_all() {
    for c in CONNS.take().into_values() {
        c.worker.terminate();
        if let Some(client) = c.client.upgrade() {
            client.disconnect();
        }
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
                client: Arc::downgrade(&client),
                ready: false,
                queue: Vec::new(),
            },
        );
    });
    client
}

/// The page's `<input type=file>` that dumps are picked with.
pub(crate) fn picker() -> Option<HtmlInputElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id(PICKER)?
        .dyn_into()
        .ok()
}

/// The files set in the page's picker: one already set (before the app started), then each
/// one set from now on. The input is cleared after each, so that the same file can be set
/// again.
pub(crate) fn picked_files() -> Option<mpsc::UnboundedReceiver<File>> {
    let input = picker()?;
    let (tx, rx) = mpsc::unbounded();
    let take = move |el: &HtmlInputElement| {
        if let Some(file) = el.files().and_then(|files| files.get(0)) {
            tx.unbounded_send(file).ok();
        }
        el.set_value("");
    };
    take(&input);
    let el = input.clone();
    let on_change = Closure::<dyn FnMut()>::new(move || take(&el));
    input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
    // The handler lives as long as the page.
    on_change.forget();
    Some(rx)
}

/// Opens the picked `file` on the client's server ([`Client::open_dump`] with
/// [`DumpRef::Picked`], the file posted beside the request).
pub(crate) fn open_picked<P: FnMut(String) + Send + 'static>(
    client: &Client,
    file: File,
    on_progress: P,
) -> impl Future<Output = Result<DumpInfo, String>> + use<P> {
    // The page is one thread: the request below is the next one sent, and takes the file.
    ATTACH.set(Some(file));
    let opened = client.open_dump(DumpRef::Picked, on_progress);
    // If sending failed before the transport took it, the file goes to no later request.
    ATTACH.set(None);
    opened
}

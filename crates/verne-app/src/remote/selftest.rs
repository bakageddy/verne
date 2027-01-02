//! The browser's self-test (`?selftest` in the page's URL): instead of the interface, the page
//! starts the worker, sends it requests, and publishes what came back as a JSON string in
//! `window.__verne_selftest` (and on the console).
//!
//! - With a dump served next to the page (`dump.json` answers), it opens `dump` by URL and
//!   reports what [`probe`](super::probe::probe) does: `{"ok": true, "source": "url", ...}`.
//! - `?selftest=picked` adds an `<input type=file>` to the page, waits for a file and reports
//!   the same of it (`"source": "picked"`).
//! - Otherwise, or with `?selftest=plumbing`, it checks the plumbing only:
//!   `{"ok": true, "replies": [...]}`.
//!
//! Any failure is `{"ok": false, "error": "..."}`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{Either, join, select};
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{File, HtmlInputElement, Response};

use super::client::Client;
use super::dump::GetDumpInfo;
use super::probe::probe;
use super::proto::{AskKind, DumpRef, Reply, Request, encode};
use super::web;

/// How long the worker has to answer the plumbing check.
const LIMIT: Duration = Duration::from_secs(10);

/// How long the worker has to open a dump and answer about it.
const DUMP_LIMIT: Duration = Duration::from_secs(300);

/// The property of `window` the result is published in.
const RESULT: &str = "__verne_selftest";

/// The value of `selftest` in the page's query, if it has one (`""` for a bare `selftest`).
fn mode() -> Option<String> {
    let query = web_sys::window().and_then(|w| w.location().search().ok())?;
    query
        .trim_start_matches('?')
        .split('&')
        .find_map(|kv| match kv.split_once('=') {
            Some(("selftest", v)) => Some(v.to_owned()),
            None if kv == "selftest" => Some(String::new()),
            _ => None,
        })
}

/// Whether the page's URL asks for the self-test.
pub(crate) fn requested() -> bool {
    mode().is_some()
}

/// Starts the self-test on the page's event loop.
pub(crate) fn start() {
    wasm_bindgen_futures::spawn_local(async {
        let result = match mode().as_deref() {
            Some("picked") => picked().await,
            Some("plumbing") => plumbing().await,
            _ if served_dump().await => by_url().await,
            _ => plumbing().await,
        };
        let json = match result {
            Ok(v) => v,
            Err(error) => serde_json::json!({ "ok": false, "error": error }),
        }
        .to_string();
        web_sys::console::log_2(&"verne selftest:".into(), &json.as_str().into());
        if let Some(w) = web_sys::window() {
            // Only fails on a frozen `window`.
            js_sys::Reflect::set(&w, &RESULT.into(), &json.into()).ok();
        }
    });
}

/// A reply in a few words.
fn describe(reply: &Reply) -> String {
    match reply {
        Reply::Failed(e) => format!("failed: {e}"),
        Reply::Rows(head) => format!("rows: handle {}, {} rows", head.handle, head.row_count),
        Reply::Page(page) => format!("page: {} rows", page.len()),
        Reply::RowOfKey(row) => format!("row of key: {row:?}"),
        Reply::Closed => "closed".to_owned(),
        Reply::Answer(a) => format!("answer: {} bytes", a.len()),
        Reply::Progress(stage) => format!("progress: {stage}"),
        Reply::Opened(info) => format!("opened: {} objects", info.counts.objects),
        Reply::Tree(head) => format!("tree: handle {}, {} rows", head.handle, head.row_count),
        Reply::TreePage(page) => format!("tree page: {} rows", page.len()),
        Reply::TreeChanged { row_count } => format!("tree changed: {row_count} rows"),
        Reply::Revealed { row, row_count } => format!("revealed: {row:?} of {row_count}"),
    }
}

/// `fut`, or an error once `limit` has passed.
async fn within<T>(
    limit: Duration,
    fut: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    match select(fut.boxed_local(), sleep(limit).boxed_local()).await {
        Either::Left((r, _)) => r,
        Either::Right(((), _)) => Err(format!(
            "the worker did not answer within {} s",
            limit.as_secs()
        )),
    }
}

/// Sends a request that needs a heap and a question, and waits for both replies.
async fn plumbing() -> Result<Value, String> {
    let client = web::connect();
    let body = encode(&GetDumpInfo).map_err(|e| format!("cannot encode the question: {e}"))?;
    let fetch = client.call(Request::Fetch {
        rows: 0,
        start: 0,
        end: 1,
    });
    let ask = client.call(Request::Ask {
        kind: AskKind::DumpInfo,
        body,
    });
    let (fetch, ask) = within(LIMIT, join(fetch, ask).map(Ok)).await?;
    let gone = [&fetch, &ask].into_iter().find_map(|r| match r {
        Reply::Failed(e) if e.contains("gone") => Some(e.clone()),
        _ => None,
    });
    match gone {
        Some(e) => Err(e),
        None => Ok(serde_json::json!({
            "ok": true,
            "replies": [describe(&fetch), describe(&ask)],
        })),
    }
}

/// Whether `dump.json` next to the page answers with a dump's facts.
async fn served_dump() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let url = format!("{}/dump.json", web::site_dir());
    let Ok(resp) = JsFuture::from(window.fetch_with_str(&url)).await else {
        return false;
    };
    let Ok(resp) = resp.dyn_into::<Response>() else {
        return false;
    };
    if !resp.ok() {
        return false;
    }
    let Ok(text) = resp.text() else {
        return false;
    };
    let text = JsFuture::from(text).await.ok().and_then(|t| t.as_string());
    text.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v.get("bytes").is_some())
}

/// Opens the served dump by its URL.
async fn by_url() -> Result<Value, String> {
    let client = web::connect();
    let url = format!("{}/dump", web::site_dir());
    let opened = probe(&client, "url", |stages| {
        client.open_dump(DumpRef::Url(url), stages)
    });
    within(DUMP_LIMIT, opened).await
}

/// Waits for a file set in a new `<input type=file>`, and opens it.
async fn picked() -> Result<Value, String> {
    let file = pick().await?;
    let client: Arc<Client> = web::connect();
    let opened = probe(&client, "picked", |stages| {
        web::open_picked(&client, file, stages)
    });
    within(DUMP_LIMIT, opened).await
}

/// Adds an `<input type=file>` to the page and resolves to the first file set in it.
async fn pick() -> Result<File, String> {
    let document = web_sys::window()
        .and_then(|w| w.document())
        .ok_or("no document")?;
    let input = document
        .create_element("input")
        .map_err(|e| format!("cannot create an input: {e:?}"))?
        .dyn_into::<HtmlInputElement>()
        .map_err(|_| "the input is no input element")?;
    input.set_type("file");
    let changed = js_sys::Promise::new(&mut |resolve, _| input.set_onchange(Some(&resolve)));
    document
        .body()
        .ok_or("the page has no body")?
        .append_child(&input)
        .map_err(|e| format!("cannot add the input: {e:?}"))?;
    JsFuture::from(changed)
        .await
        .map_err(|e| format!("no file was set: {e:?}"))?;
    input.set_onchange(None);
    input
        .files()
        .and_then(|files| files.get(0))
        .ok_or_else(|| "the input has no file".to_owned())
}

/// Resolves after `d` (the page's `setTimeout`).
async fn sleep(d: Duration) {
    let ms = i32::try_from(d.as_millis()).unwrap_or(i32::MAX);
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let set = web_sys::window()
            .map(|w| w.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms));
        if !matches!(set, Some(Ok(_))) {
            // No timer: resolve at once rather than wait forever.
            resolve.call0(&JsValue::NULL).ok();
        }
    });
    let _: Result<JsValue, JsValue> = JsFuture::from(promise).await;
}

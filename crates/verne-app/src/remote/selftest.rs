//! The browser's plumbing check (`?selftest` in the page's URL): instead of the interface, the
//! page starts the worker, sends it requests, and publishes what came back as a JSON string in
//! `window.__verne_selftest` (and on the console):
//! `{"ok": true, "replies": [...]}`, or `{"ok": false, "error": "..."}`.

use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{Either, join, select};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;

use super::dump::GetDumpInfo;
use super::proto::{AskKind, Reply, Request, encode};
use super::web;

/// How long the worker has to answer everything.
const LIMIT: Duration = Duration::from_secs(10);

/// The property of `window` the result is published in.
const RESULT: &str = "__verne_selftest";

/// Whether the page's URL asks for the self-test.
pub(crate) fn requested() -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .is_some_and(|q| q.contains("selftest"))
}

/// Starts the self-test on the page's event loop.
pub(crate) fn start() {
    wasm_bindgen_futures::spawn_local(async {
        let result = run().await;
        let json = match result {
            Ok(replies) => serde_json::json!({ "ok": true, "replies": replies }),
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

/// Sends a request that needs a heap and a question, and waits for both replies.
async fn run() -> Result<Vec<String>, String> {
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
    let replies = join(fetch, ask).boxed_local();
    match select(replies, sleep(LIMIT).boxed_local()).await {
        Either::Left(((fetch, ask), _)) => {
            let gone = [&fetch, &ask].into_iter().find_map(|r| match r {
                Reply::Failed(e) if e.contains("gone") => Some(e.clone()),
                _ => None,
            });
            match gone {
                Some(e) => Err(e),
                None => Ok(vec![describe(&fetch), describe(&ask)]),
            }
        }
        Either::Right(((), _)) => Err(format!(
            "the worker did not answer within {} s",
            LIMIT.as_secs()
        )),
    }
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

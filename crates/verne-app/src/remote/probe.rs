//! Opens a dump through a client and reports what the overview and the histogram's first page
//! show, as JSON: the browser's self-test and the native test it is compared with run this.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use web_time::Instant;

use super::client::{Client, RemoteRows};
use super::dump::{DumpInfo, GetDumpInfo, GetServerMemory};
use crate::sources::{HistQuery, Histogram};

/// What hears each stage of the open.
pub(crate) type Stages = Box<dyn FnMut(String) + Send>;

/// The rows of the histogram fetched, and how many of them are reported.
const PAGE_ROWS: u64 = 64;
const REPORTED_ROWS: usize = 5;

/// Opens the dump with `open` (handed what hears the stages), asks for its info and the
/// server's memory, and fetches the first page of the class histogram:
/// `{"ok": true, "source", "stages", "objects", "classes", "total_bytes", "has_full",
/// "hist_rows", "first", "seconds": {"open", "first_page"}, "server_memory"}`.
pub(crate) async fn probe<O, F>(
    client: &Arc<Client>,
    source: &str,
    open: O,
) -> Result<Value, String>
where
    O: FnOnce(Stages) -> F,
    F: Future<Output = Result<DumpInfo, String>>,
{
    let stages = Arc::new(Mutex::new(Vec::<String>::new()));
    let heard = Arc::clone(&stages);
    let opened = Instant::now();
    open(Box::new(move |stage| {
        heard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(stage);
    }))
    .await?;
    let open_s = opened.elapsed().as_secs_f64();
    let info = client.ask(&GetDumpInfo).await?;
    let memory = client.ask(&GetServerMemory).await?;
    let paged = Instant::now();
    let rows = RemoteRows::open::<Histogram>(client, &HistQuery::default()).await?;
    let page = rows.fetch(0..PAGE_ROWS).await?;
    let first_page_s = paged.elapsed().as_secs_f64();
    let first: Vec<Vec<String>> = page
        .iter()
        .take(REPORTED_ROWS)
        .map(|r| r.row.cells.iter().map(ToString::to_string).collect())
        .collect();
    let stages = std::mem::take(&mut *stages.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(json!({
        "ok": true,
        "source": source,
        "stages": stages,
        "objects": info.counts.objects,
        "classes": info.counts.classes,
        "total_bytes": info.counts.total_bytes,
        "has_full": info.has_full,
        "hist_rows": rows.head().row_count,
        "first": first,
        "seconds": { "open": open_s, "first_page": first_page_s },
        "server_memory": memory,
    }))
}

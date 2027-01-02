//! Opens a dump through a client and reports what the overview and the histogram's first page
//! show, and what a few SQL queries give, as JSON: the browser's self-test and the native test
//! it is compared with run this.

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

/// The SQL queries asked, by what they exercise: a scan with a filter, an aggregate with
/// `GROUP BY` and `ORDER BY`, a join, string functions, a function of the schema and a table
/// the passes over the dump produce.
#[cfg(feature = "sql")]
const QUERIES: [(&str, &str); 6] = [
    ("filter", "SELECT id FROM objects WHERE shallow_size >= 32"),
    (
        "aggregate",
        "SELECT class_id, count(*) AS n, sum(shallow_size) AS bytes FROM objects \
         GROUP BY class_id ORDER BY bytes DESC, class_id",
    ),
    (
        "join",
        "SELECT r.src_id, o.id FROM refs r JOIN objects o ON o.id = r.dst_id \
         WHERE o.shallow_size >= 32",
    ),
    (
        "string",
        "SELECT lower(name) FROM classes WHERE starts_with(name, 'java.') \
         AND length(name) > 12",
    ),
    (
        "function",
        "SELECT id FROM objects WHERE class_name(class_id) LIKE 'java.lang.%'",
    ),
    ("strings", "SELECT id, length FROM strings"),
];

/// Runs each of [`QUERIES`] to its end through the protocol's query requests:
/// `[{"kind", "rows", "seconds"}]`, with `"error"` in place of `"rows"` for a query that
/// failed (a large dump's join can pass the worker's memory budget).
#[cfg(feature = "sql")]
async fn sql(client: &Arc<Client>) -> Value {
    let mut out = Vec::new();
    for (kind, sql) in QUERIES {
        let asked = Instant::now();
        let counted = count(client, sql).await;
        let seconds = asked.elapsed().as_secs_f64();
        out.push(match counted {
            Ok(rows) => json!({ "kind": kind, "rows": rows, "seconds": seconds }),
            Err(error) => json!({ "kind": kind, "error": error, "seconds": seconds }),
        });
    }
    Value::Array(out)
}

/// The rows `sql` gives, counted by the server (`SELECT count(*) FROM (query)`: one row, so a
/// limit of one cannot cut it, and the worker holds no more than that row).
#[cfg(feature = "sql")]
async fn count(client: &Arc<Client>, sql: &str) -> Result<u64, String> {
    use super::client::RemoteQuery;

    let text = format!("SELECT count(*) FROM ({sql})");
    let done = RemoteQuery::start(client, &text, 1)
        .await?
        .finish(|_| {})
        .await?;
    let page = done.rows.fetch(0..1).await?;
    // The count's cell is grouped for display ("1,234").
    page.first()
        .and_then(|r| r.row.cells.first())
        .map(|c| c.to_string().replace(',', ""))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("no count in {page:?}"))
}

/// Opens the dump with `open` (handed what hears the stages), asks for its info and the
/// server's memory, and fetches the first page of the class histogram:
/// `{"ok", "source", "stages", "objects", "classes", "total_bytes", "has_full",
/// "hist_rows", "first", "seconds": {"open", "first_page"}, "server_memory", "sql"}` (`"sql"`
/// with the `sql` feature: what [`QUERIES`] give).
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
    #[cfg(feature = "sql")]
    let sql = sql(client).await;
    #[cfg(not(feature = "sql"))]
    let sql = Value::Null;
    // A query that failed fails the probe, with everything else still reported.
    let ok = sql
        .as_array()
        .is_none_or(|queries| queries.iter().all(|q| q.get("error").is_none()));
    Ok(json!({
        "ok": ok,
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
        "sql": sql,
    }))
}

//! `verne sql`: one SQL query over a dump's index, for agents and scripts.
//!
//! Builds the graph stage if there is no index (and the full stage with `--full`), runs the
//! query (from the argument, `--file`, or stdin), and writes the rows as they come. A result
//! cut at `--limit` says so (on stderr, and in the JSON document). Errors are JSON on stderr
//! with `--format json` or `ndjson`; a wrong query exits with code 2, and a query that needs
//! the full stage on a graph-stage index with code 5.
//!
//! `--attach <name>=<other.hprof>` adds another dump's tables under the schema `<name>` and its
//! functions as `<name>_<function>`; both dumps are used at the same stage.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use serde_json::json;
use verne_index::disk::{PlacementPolicy, StoredIndex};
use verne_sql::format::{Format as SqlFormat, Writer};
use verne_sql::{Options, Query, Sql};
use verne_store::config::StorageMode;
use verne_store::index::Stage;

use super::{Common, Context, Dump, exit};
use crate::output;

/// `--format` of `verne sql`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    /// Aligned columns for people.
    Table,
    /// One JSON document (`docs/cli-json.md`): columns, rows (objects), the row count.
    Json,
    /// One JSON object per row.
    Ndjson,
    /// Comma-separated values with a header line.
    Csv,
}

/// Rows printed when `--limit` is not given.
pub(crate) const DEFAULT_LIMIT: u64 = 1000;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Path to the `.hprof` file (read only).
    dump: PathBuf,
    /// The query; `-` (or nothing, with stdin not a terminal) reads it from stdin. `verne
    /// schema` lists the tables, columns and functions.
    query: Option<String>,
    /// Read the query from this file.
    #[arg(long, value_name = "PATH", conflicts_with = "query")]
    file: Option<PathBuf>,
    /// Output format (default: table on a terminal, json otherwise).
    #[arg(long, value_enum)]
    format: Option<Format>,
    /// Print at most this many rows (0: all of them). A cut result says so.
    #[arg(long, default_value_t = DEFAULT_LIMIT)]
    limit: u64,
    /// Stop the query after this many seconds.
    #[arg(long, value_name = "SECONDS", value_parser = parse_seconds)]
    timeout: Option<Duration>,
    /// Attach another dump as NAME (repeatable): its tables become `NAME.objects`,
    /// `NAME.classes` and so on, its functions `NAME_class_name(id)`, `NAME_dominated(id)` and
    /// so on (`verne schema` explains). Its index is built to the main dump's stage; if one of the
    /// two has the full stage, both are used with it.
    #[arg(long, value_name = "NAME=DUMP", value_parser = parse_attach)]
    attach: Vec<(String, PathBuf)>,
    /// Build the full stage first if the index lacks it (dominators, retained sizes,
    /// reachability).
    #[arg(long)]
    full: bool,
    /// Worker threads (default: the config file, else one per physical core).
    #[arg(long)]
    threads: Option<usize>,
    /// Read the dump with positional reads instead of mapping it (for dumps on network file
    /// systems; `mmap = false` in the config file does the same).
    #[arg(long)]
    no_mmap: bool,
    #[arg(
        long,
        value_name = "DIR",
        help = "Root folder of the indexes (default: VERNE_INDEX_DIR, else the config file, \
                else the OS cache directory)"
    )]
    index_dir: Option<PathBuf>,
    #[arg(long, value_name = "auto|memory|file", help = super::STORAGE_HELP)]
    storage: Option<StorageMode>,
}

fn parse_seconds(s: &str) -> Result<Duration, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if v > 0.0 && v.is_finite() {
        Ok(Duration::from_secs_f64(v))
    } else {
        Err("must be a positive number of seconds".to_owned())
    }
}

fn parse_attach(s: &str) -> Result<(String, PathBuf), String> {
    match s.split_once('=') {
        Some((name, path)) if !name.is_empty() && !path.is_empty() => {
            Ok((name.to_owned(), PathBuf::from(path)))
        }
        _ => Err("expected NAME=PATH, as in base=older.hprof".to_owned()),
    }
}

impl Args {
    fn format(&self) -> Format {
        self.format.unwrap_or(if output::stdout_is_terminal() {
            Format::Table
        } else {
            Format::Json
        })
    }

    fn query_text(&self) -> anyhow::Result<String> {
        let text = match (&self.file, self.query.as_deref()) {
            (Some(f), _) => std::fs::read_to_string(f)
                .with_context(|| format!("reading the query from {}", f.display()))?,
            (None, Some(q)) if q != "-" => q.to_owned(),
            (None, q) => {
                if q.is_none() && output::stdin_is_terminal() {
                    anyhow::bail!(
                        "no query: give it as an argument, with --file, or on stdin (see \
                         `verne schema` for the tables)"
                    );
                }
                let mut s = String::new();
                std::io::stdin()
                    .read_to_string(&mut s)
                    .context("reading the query from stdin")?;
                s
            }
        };
        let text = text.trim().trim_end_matches(';').trim().to_owned();
        if text.is_empty() {
            anyhow::bail!("the query is empty");
        }
        Ok(text)
    }
}

/// Runs the command and prints its error, JSON when the output is; returns the exit code.
pub(crate) fn main(args: &Args) -> ExitCode {
    let format = args.format();
    match run(args, format) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let code = code(&e);
            if matches!(format, Format::Json | Format::Ndjson) {
                let kind = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<verne_sql::Error>())
                    .map_or("failure", verne_sql::Error::kind);
                output::error_json(&json!({
                    "kind": kind,
                    "message": format!("{e:#}"),
                    "exit_code": code,
                }));
            } else {
                output::error(&e);
            }
            ExitCode::from(code)
        }
    }
}

/// Exit code 5 for a query that needs the full stage, 2 for a query that is wrong (an
/// unknown name, a syntax or type error), else as the other commands.
fn code(e: &anyhow::Error) -> u8 {
    match e.chain().find_map(|c| c.downcast_ref::<verne_sql::Error>()) {
        Some(verne_sql::Error::NeedsFull { .. }) => exit::NEEDS_FULL,
        Some(verne_sql::Error::Sql { .. }) => exit::USAGE,
        _ => super::exit_code(e),
    }
}

fn run(a: &Args, format: Format) -> anyhow::Result<()> {
    let sql_text = a.query_text()?;
    let ctx = Context::new(Common {
        index_dir: a.index_dir.as_deref(),
        format: None,
        storage: a.storage,
    })?;
    let dump = Dump::open(&ctx, &a.dump, a.no_mmap)?;
    let threads = ctx.threads(a.threads);
    let want = if a.full { Stage::Full } else { Stage::Graph };
    let mut report = dump.ensure(want, false, threads, PlacementPolicy::Auto)?;
    // The other dumps at the main dump's stage, and the main one at theirs if one has more.
    let mut others = Vec::with_capacity(a.attach.len());
    for (name, path) in &a.attach {
        let other = Dump::open(&ctx, path, a.no_mmap)?;
        let r = other.ensure(report.stage, false, threads, PlacementPolicy::Auto)?;
        if r.stage == Stage::Full && report.stage != Stage::Full {
            report = dump.ensure(Stage::Full, false, threads, PlacementPolicy::Auto)?;
        }
        others.push((name, other, r.dir));
    }
    let index = Arc::new(StoredIndex::open(&report.dir)?);
    // The session reads object contents through the source the index was checked against.
    let Dump { path, src, .. } = dump;
    let mut sql = open(&ctx, index, Arc::new(src), a.threads)?;
    let mut attached = Vec::with_capacity(others.len());
    for (name, other, dir) in others {
        let index = Arc::new(StoredIndex::open(&dir)?);
        let Dump { path, src, .. } = other;
        sql.attach(name, index, Some(Arc::new(src)))?;
        attached.push(json!({
            "name": name,
            "dump": path.display().to_string(),
        }));
    }
    for (row, (_, stage)) in attached.iter_mut().zip(sql.attached()) {
        row["stage"] = json!(stage.name());
    }
    let limit = (a.limit > 0).then_some(a.limit);
    let q = Query {
        max_rows: limit,
        timeout: a.timeout,
    };
    let fmt = match format {
        Format::Table => SqlFormat::Table,
        Format::Json => SqlFormat::Json,
        Format::Ndjson => SqlFormat::Ndjson,
        Format::Csv => SqlFormat::Csv,
    };
    let mut writer = Writer::new(fmt, output::stdout())
        .with_field("dump", json!(path.display().to_string()))
        .with_field("stage", json!(sql.stage().name()));
    if !attached.is_empty() {
        writer = writer.with_field("attached", json!(attached));
    }
    let outcome = sql.run(&sql_text, &q, &mut writer)?;
    writer.finish(&outcome, limit)?;
    if outcome.truncated {
        output::note(&format!(
            "note: showing the first {} rows; the result has more (--limit N shows more, \
             --limit 0 all)",
            outcome.rows
        ));
    } else if format == Format::Table {
        output::note(&format!(
            "({} row{})",
            outcome.rows,
            if outcome.rows == 1 { "" } else { "s" }
        ));
    }
    Ok(())
}

/// A session over `index` (and its dump, for object contents) with the configured threads
/// and memory budget; spill files go under the index root.
fn open(
    ctx: &Context,
    index: Arc<StoredIndex>,
    dump: Arc<dyn verne_store::DumpSource>,
    threads: Option<usize>,
) -> anyhow::Result<Sql> {
    let budget = ctx.config.memory_budget.resolve();
    let mut opts = Options::new(scratch_dir(ctx.root.dir()));
    opts.dump = Some(dump);
    opts.threads = ctx.threads(threads);
    opts.memory_limit = (budget != u64::MAX).then_some(budget);
    Ok(Sql::open(index, &opts)?)
}

/// Where sessions spill: `sql-scratch` in the index root (not an index folder name, so
/// `verne cache` leaves it alone).
fn scratch_dir(root: &Path) -> PathBuf {
    root.join("sql-scratch")
}

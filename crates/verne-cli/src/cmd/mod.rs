//! The stable commands: `index`, `info`, `histogram`, `report`, `inspect`, `refs`, `path`,
//! `dominators`, `instances`, `threads`, `cache`, `config`, with the `sql` feature `sql` and
//! `schema`, and with the `web` feature `serve`. Their JSON is documented in `docs/cli-json.md`.
//!
//! Each command resolves the configuration and the index root the same way ([`Context`]),
//! prints its result on stdout in the chosen [`Format`], and reports failures through
//! [`CliError`] kinds that map to stable exit codes ([`exit_code`]).

pub(crate) mod big_drops;
pub(crate) mod cache;
pub(crate) mod collection;
pub(crate) mod collections;
pub(crate) mod config;
pub(crate) mod diff;
pub(crate) mod dominators;
pub(crate) mod histogram;
pub(crate) mod immediate;
pub(crate) mod index;
pub(crate) mod info;
pub(crate) mod inspect;
pub(crate) mod instances;
pub(crate) mod loaders;
pub(crate) mod path;
pub(crate) mod refs;
pub(crate) mod report;
pub(crate) mod retained;
pub(crate) mod roots;
#[cfg(feature = "sql")]
pub(crate) mod schema;
pub(crate) mod select;
#[cfg(feature = "web")]
pub(crate) mod serve;
#[cfg(feature = "sql")]
pub(crate) mod sql;
pub(crate) mod strings;
pub(crate) mod sysprops;
pub(crate) mod threads;
pub(crate) mod top;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::fmt::Write as _;

use anyhow::Context as _;
use verne_engine::{Query, Session};
use verne_index::disk::{BuildOptions, BuildReport, PlacementPolicy, StoredIndex, ensure_index};
use verne_index::{FrontOptions, IndexOptions};
use verne_store::config::{Config, FILE_BACKED_ABOVE, StorageMode};
use verne_store::index::{IndexRoot, Stage};
use verne_store::{DumpSource as _, FileSource, Fingerprint, Placement, ReadMode};

use crate::output::{self, Format, OutputFormat, RowFormat};

/// Exit codes. Documented in `verne --help`; never renumbered. `OK` and `USAGE` are set by
/// `ExitCode::SUCCESS` and by the argument parser; they are here to keep the list whole.
#[allow(dead_code)]
pub(crate) mod exit {
    /// Success.
    pub(crate) const OK: u8 = 0;
    /// Any other failure: unreadable or malformed dump, I/O error, bad configuration.
    pub(crate) const FAILURE: u8 = 1;
    /// Wrong usage (unknown flag, missing argument); set by the argument parser.
    pub(crate) const USAGE: u8 = 2;
    /// The dump changed while it was being indexed; the index was discarded. Also the exit
    /// code of the `SIGBUS` handler for a mapped dump truncated while read
    /// (`verne_store::sigbus::DUMP_CHANGED_EXIT`).
    pub(crate) const DUMP_CHANGED: u8 = 3;
    /// The index is being written by another process.
    pub(crate) const LOCKED: u8 = 4;
    /// The command needs the full stage and the index does not have it.
    pub(crate) const NEEDS_FULL: u8 = 5;
}

// The truncation handler of a mapped dump exits with the same code.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const _: () = assert!(verne_store::sigbus::DUMP_CHANGED_EXIT == exit::DUMP_CHANGED as i32);

/// The text for `--help`.
pub(crate) const EXIT_CODES_HELP: &str = "\
Exit codes:
  0  success
  1  failure (unreadable or malformed dump, I/O error, bad configuration)
  2  wrong usage
  3  the dump changed (or was truncated) while it was being read; no index was kept
  4  the index is being written by another process
  5  the command needs the full stage (run `verne index --full <dump>`)

Results go to stdout (--format table|json; table on a terminal, json otherwise),
diagnostics to stderr. The index folder is --index-dir, else VERNE_INDEX_DIR, else
index_dir in the config file (VERNE_CONFIG, else the OS config directory), else
the OS cache directory. Dumps are memory-mapped unless --no-mmap or mmap = false
in the config file. Dumps over 2 GiB are indexed file-backed (little memory, slower)
unless --storage memory; storage in the config file sets the default.";

/// The help of `--storage`, shared by the common options and `verne sql`'s own.
pub(crate) const STORAGE_HELP: &str = "Where an index build keeps its scratch arrays: auto \
    (the default) builds dumps over 2 GiB file-backed, which needs little memory but is slower \
    (default: the config file's storage, else auto)";

/// Failures with their own exit code.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    #[error("{0} needs the full stage; run `verne index --full {1}` first, or pass --full")]
    NeedsFull(&'static str, String),
    #[error("not an object: {0:?} (give a decimal object id or a 0x address)")]
    BadObject(String),
    /// Options that do not go together (exit code 2, as the argument parser's errors).
    #[error("{0}")]
    Usage(String),
}

/// The exit code for an error: the first known kind in its chain.
pub(crate) fn exit_code(err: &anyhow::Error) -> u8 {
    for cause in err.chain() {
        if let Some(e) = cause.downcast_ref::<verne_index::IndexError>() {
            match e {
                verne_index::IndexError::DumpModified { .. }
                | verne_index::IndexError::DumpChanged => {
                    return exit::DUMP_CHANGED;
                }
                verne_index::IndexError::Stored(verne_store::index::IndexError::Locked {
                    ..
                }) => return exit::LOCKED,
                _ => {}
            }
        }
        if let Some(verne_store::index::IndexError::Locked { .. }) =
            cause.downcast_ref::<verne_store::index::IndexError>()
        {
            return exit::LOCKED;
        }
        if let Some(CliError::NeedsFull(..)) = cause.downcast_ref::<CliError>() {
            return exit::NEEDS_FULL;
        }
        if let Some(verne_engine::QueryError::NoFullStage) =
            cause.downcast_ref::<verne_engine::QueryError>()
        {
            return exit::NEEDS_FULL;
        }
        if let Some(CliError::Usage(_)) = cause.downcast_ref::<CliError>() {
            return exit::USAGE;
        }
        if let Some(verne_engine::QueryError::BadPattern { .. }) =
            cause.downcast_ref::<verne_engine::QueryError>()
        {
            return exit::USAGE;
        }
    }
    exit::FAILURE
}

/// Options every command shares.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Common<'a> {
    pub(crate) index_dir: Option<&'a Path>,
    pub(crate) format: Option<OutputFormat>,
    /// `--storage`.
    pub(crate) storage: Option<StorageMode>,
}

/// What a command prints: rows (a list, in any `--format`) or one document (`table` or
/// `json` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Rows,
    /// The command's name, for the message that rejects `ndjson` and `csv`.
    Document(&'static str),
}

/// The resolved configuration of one command run.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) config: Config,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) root: IndexRoot,
    /// The document's format (`json` when only the rows are asked for).
    pub(crate) format: Format,
    /// The rows alone instead of the document (`--format ndjson` or `csv`).
    pub(crate) rows: Option<RowFormat>,
    /// `--no-mmap` of the commands that open their dump through [`Opened::open`].
    pub(crate) no_mmap: bool,
    /// Where index builds keep their scratch arrays: `--storage`, else the config file's.
    pub(crate) storage: StorageMode,
}

impl Context {
    pub(crate) fn new(common: Common<'_>) -> anyhow::Result<Self> {
        let config_path = verne_store::config::config_path();
        let config = match &config_path {
            Some(p) => Config::load_from(p)?,
            None => Config::default(),
        };
        let root = IndexRoot::resolve(common.index_dir, &config)?;
        let (format, rows) = match common.format {
            Some(f) => f.split(),
            None => (Format::resolve(None), None),
        };
        Ok(Self {
            storage: common.storage.unwrap_or_else(|| config.storage()),
            config,
            config_path,
            root,
            format,
            rows,
            no_mmap: false,
        })
    }

    /// Fails (exit code 2) when the rows alone are asked of a command that prints a document.
    pub(crate) fn check(self, shape: Shape) -> anyhow::Result<Self> {
        match (shape, self.rows) {
            (Shape::Document(what), Some(_)) => Err(CliError::Usage(format!(
                "`verne {what}` prints one document, not rows: --format table or json"
            ))
            .into()),
            _ => Ok(self),
        }
    }

    /// Prints a list command's JSON document, or with `--format ndjson` or `csv` its rows
    /// alone: the array at `rows` in the document. (The table is each command's own.)
    pub(crate) fn list_json<T: serde::Serialize + ?Sized>(
        &self,
        doc: &T,
        rows: &[&str],
    ) -> anyhow::Result<()> {
        match self.rows {
            Some(f) => output::rows(f, doc, rows),
            None => output::serialize(doc),
        }
    }

    /// How to read dumps: positional with `--no-mmap` or `mmap = false`, else mapped.
    pub(crate) fn read_mode(&self, no_mmap: bool) -> ReadMode {
        if no_mmap {
            ReadMode::Positional
        } else {
            self.config.read_mode()
        }
    }

    /// Worker threads: the flag, else the config file, else one per physical core.
    pub(crate) fn threads(&self, flag: Option<usize>) -> usize {
        flag.filter(|&t| t > 0)
            .unwrap_or_else(|| self.config.threads())
    }
}

/// A dump opened for reading, with its index folder.
#[derive(Debug)]
pub(crate) struct Dump {
    pub(crate) path: PathBuf,
    pub(crate) src: FileSource,
    pub(crate) fingerprint: Fingerprint,
    pub(crate) dir: PathBuf,
    /// Where a build of this dump keeps its scratch arrays.
    pub(crate) scratch: Placement,
    /// Whether it was the `auto` rule, not an explicit `file`, that chose file-backed: such a
    /// build says why it is slower and how to build in memory.
    auto_file: bool,
}

impl Dump {
    /// Opens the dump at `path`, mapped unless `no_mmap` or the configuration says otherwise.
    pub(crate) fn open(ctx: &Context, path: &Path, no_mmap: bool) -> anyhow::Result<Self> {
        let src = FileSource::open_with(path, ctx.read_mode(no_mmap))?;
        let fingerprint =
            Fingerprint::of_file(&src).with_context(|| format!("reading {}", path.display()))?;
        let dir = ctx.root.folder(&fingerprint);
        let scratch = ctx.storage.placement(src.len());
        Ok(Self {
            path: path.to_path_buf(),
            src,
            fingerprint,
            dir,
            scratch,
            auto_file: ctx.storage == StorageMode::Auto && scratch == Placement::File,
        })
    }

    /// Builds what is missing of the index up to `want` (see [`ensure_index`]).
    pub(crate) fn ensure(
        &self,
        want: Stage,
        force: bool,
        threads: usize,
        placement: PlacementPolicy,
    ) -> anyhow::Result<BuildReport> {
        let opts = BuildOptions {
            index: IndexOptions {
                front: FrontOptions {
                    threads,
                    ..FrontOptions::default()
                },
                ..IndexOptions::default()
            },
            placement,
            scratch: self.scratch,
            ..BuildOptions::default()
        };
        let mut announced = false;
        let report = ensure_index(
            &self.src,
            &self.path,
            &self.fingerprint,
            &self.dir,
            want,
            force,
            &opts,
            &mut |stage| {
                if !announced {
                    output::progress(&format!("indexing {}", self.path.display()));
                    if self.auto_file {
                        output::progress(&file_backed_notice());
                    }
                    announced = true;
                }
                output::progress(&format!("  {stage}"));
            },
        )
        .with_context(|| format!("indexing {}", self.path.display()))?;
        if let Some(why) = &report.rebuilt {
            output::note(&format!("note: rebuilt an unusable index ({why})"));
        }
        Ok(report)
    }
}

/// The line after `indexing <path>` when the `auto` rule chose a file-backed build.
fn file_backed_notice() -> String {
    format!(
        "  file-backed, the dump is over {}: needs little memory, slower \
         (--storage memory to build in memory)",
        output::bytes(FILE_BACKED_ABOVE)
    )
}

/// A dump with its index opened for a query: the CLI's side (building or reusing the index,
/// progress, exit codes) around the engine's [`Session`], through which every query runs, as
/// the app's do.
#[derive(Debug)]
pub(crate) struct Opened {
    pub(crate) session: Session,
}

/// Which stage a query needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    /// Works on the graph stage (and uses the full stage when it is there).
    Graph,
    /// Needs the full stage: builds it when `build` (the `--full` flag), else fails with exit
    /// code 5. `what` names the query for the message.
    Full { what: &'static str, build: bool },
}

impl Opened {
    /// Opens `path`'s index, building the graph stage if there is none (and the full stage when
    /// asked to). Leaked: a command runs once per process, and freeing the decoded tables and
    /// unmapping the arrays at exit cost about as much as the query itself.
    pub(crate) fn open(
        ctx: &Context,
        path: &Path,
        needs: Needs,
        threads: Option<usize>,
    ) -> anyhow::Result<&'static Self> {
        let dump = Dump::open(ctx, path, ctx.no_mmap)?;
        let want = match needs {
            Needs::Full { build: true, .. } => Stage::Full,
            _ => Stage::Graph,
        };
        let report = dump.ensure(want, false, ctx.threads(threads), PlacementPolicy::Auto)?;
        let index = StoredIndex::open(&report.dir)?;
        if let Needs::Full { what, .. } = needs
            && index.stage() < Stage::Full
        {
            return Err(CliError::NeedsFull(what, path.display().to_string()).into());
        }
        // The session reads objects through the source the index was checked against.
        let session = Session::stored(index, Arc::new(dump.src))?;
        Ok(Box::leak(Box::new(Self { session })))
    }

    /// The index folder the session is over.
    pub(crate) fn index(&self) -> &StoredIndex {
        self.session
            .stored_index()
            .expect("a command's session is over an index folder")
    }

    pub(crate) fn stage(&self) -> &'static str {
        self.index().stage().name()
    }

    /// Runs `f` over the views of one query ([`Session::with`]).
    pub(crate) fn with<R>(
        &self,
        f: impl FnOnce(&Query<'_, '_>) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        self.session.with(f)?
    }

    /// Runs `f` over the views of one query on this dump and one on `other`
    /// ([`Session::with_pair`]).
    pub(crate) fn with_pair<R>(
        &'static self,
        other: &'static Self,
        f: impl FnOnce(&Query<'_, 'static>, &Query<'_, 'static>) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        self.session.with_pair(&other.session, f)?
    }
}

/// A `--limit`: 0 means no limit.
pub(crate) fn limit(n: usize) -> usize {
    if n == 0 { usize::MAX } else { n }
}

/// An optional `--limit`: 0, like none, means no limit.
pub(crate) fn limit_opt(n: Option<usize>) -> Option<usize> {
    n.filter(|&n| n > 0)
}

/// An object named on the command line: a decimal id, or a `0x` address.
pub(crate) fn object_id(view: &verne_index::HeapView<'_>, arg: &str) -> anyhow::Result<u32> {
    let bad = || CliError::BadObject(arg.to_owned());
    let id = if let Some(hex) = arg.strip_prefix("0x").or_else(|| arg.strip_prefix("0X")) {
        let a = u64::from_str_radix(hex, 16).map_err(|_| bad())?;
        view.address_index
            .raw_id(a)
            .ok_or(verne_engine::QueryError::NoAddress(a))?
    } else {
        arg.parse::<u32>().map_err(|_| bad())?
    };
    if id >= view.objects {
        return Err(verne_engine::QueryError::NoObject(id).into());
    }
    Ok(id)
}

/// The JSON document of a query: its format name, the dump, the stage used, then the result's
/// own fields.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Envelope<'a, T: serde::Serialize> {
    pub(crate) format: &'static str,
    pub(crate) dump: &'a Path,
    pub(crate) stage: &'static str,
    #[serde(flatten)]
    pub(crate) result: &'a T,
}

/// `--filter` and `--min-retained` of the lists of objects (`dominators`, `instances`), as the
/// histogram has them.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct RowFilterArgs {
    /// Only rows whose class name (for groups, the group's name) matches this regular
    /// expression (anywhere in the name).
    #[arg(long, value_name = "REGEX")]
    pub(crate) filter: Option<String>,
    /// Only rows retaining at least this many bytes.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_retained: u64,
}

impl RowFilterArgs {
    /// The compiled pattern (a usage error when it is not a regular expression).
    pub(crate) fn pattern(&self) -> anyhow::Result<Option<verne_engine::Pattern>> {
        Ok(self
            .filter
            .as_deref()
            .map(verne_engine::Pattern::find)
            .transpose()?)
    }
}

/// A list's result with the filter it was listed with.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Filtered<'a, T: serde::Serialize> {
    #[serde(flatten)]
    pub(crate) result: &'a T,
    pub(crate) filter: Option<&'a str>,
    pub(crate) min_retained: u64,
}

/// A list's result with `more`: whether rows follow the ones shown.
#[derive(Debug, serde::Serialize)]
pub(crate) struct More<'a, T: serde::Serialize> {
    #[serde(flatten)]
    pub(crate) result: &'a T,
    pub(crate) more: bool,
}

/// An object in one line: `java.lang.String @ 0x7f001020 (id 123) "text"`.
pub(crate) fn brief(b: &verne_engine::ObjectBrief<'_>) -> String {
    let mut s = match b.describes {
        Some(d) => format!("class {d} @ 0x{:x} (id {})", b.address, b.id),
        None => format!("{} @ 0x{:x} (id {})", b.class, b.address, b.id),
    };
    if let Some(t) = &b.string {
        let _ = write!(s, " {:?}", t.text);
        if !t.complete {
            s.push_str("...");
        }
    }
    s
}

/// A field's or element's value in one line.
pub(crate) fn value(v: &verne_engine::ValueView<'_>) -> String {
    use verne_engine::ValueView;
    use verne_hprof::Value;
    match v {
        ValueView::Null => "null".to_owned(),
        ValueView::Object(b) => brief(b),
        ValueView::Unresolved(a) => format!("0x{a:x} (not in the dump)"),
        ValueView::Primitive(p) => match *p {
            Value::Char(c) => format!("'{}' ({c})", verne_engine::CharText(c)),
            Value::Object(a) => format!("0x{a:x}"),
            Value::Boolean(b) => b.to_string(),
            Value::Float(f) => format!("{f:?}"),
            Value::Double(d) => format!("{d:?}"),
            Value::Byte(b) => b.to_string(),
            Value::Short(x) => x.to_string(),
            Value::Int(x) => x.to_string(),
            Value::Long(x) => x.to_string(),
        },
    }
}

/// Milliseconds since the Unix epoch as a UTC date and time: `2026-11-22T23:56:02.123Z`.
pub(crate) fn utc_date(ms: u64) -> String {
    let secs = ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX / 2);
    let rem = secs % 86_400;
    // Days to a civil date (proleptic Gregorian), after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        ms % 1000
    )
}

/// Milliseconds since the Unix epoch of a time, 0 before it.
pub(crate) fn unix_ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How long ago `t` was, roughly: `5 s`, `3 min`, `2 h`, `4 d`.
pub(crate) fn age(t: std::time::SystemTime) -> String {
    let s = std::time::SystemTime::now()
        .duration_since(t)
        .map_or(0, |d| d.as_secs());
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86_400 => format!("{} h", s / 3600),
        _ => format!("{} d", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_are_utc() {
        assert_eq!(super::utc_date(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(super::utc_date(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(
            super::utc_date(1_795_392_962_123),
            "2026-11-23T00:16:02.123Z"
        );
    }
}

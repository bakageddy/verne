//! The stable commands: `index`, `info`, `histogram`, `cache`, `config`.
//!
//! Each command resolves the configuration and the index root the same way ([`Context`]),
//! prints its result on stdout in the chosen [`Format`], and reports failures through
//! [`CliError`] kinds that map to stable exit codes ([`exit_code`]).

pub(crate) mod cache;
pub(crate) mod config;
pub(crate) mod histogram;
pub(crate) mod index;
pub(crate) mod info;

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use verne_index::disk::{BuildOptions, BuildReport, PlacementPolicy, ensure_index};
use verne_index::{FrontOptions, IndexOptions};
use verne_store::config::Config;
use verne_store::index::{IndexRoot, Stage};
use verne_store::{FileSource, Fingerprint};

use crate::output::{self, Format};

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
    /// The dump changed while it was being indexed; the index was discarded.
    pub(crate) const DUMP_CHANGED: u8 = 3;
    /// The index is being written by another process.
    pub(crate) const LOCKED: u8 = 4;
    /// The command needs the full stage and the index does not have it.
    pub(crate) const NEEDS_FULL: u8 = 5;
}

/// The text for `--help`.
pub(crate) const EXIT_CODES_HELP: &str = "\
Exit codes:
  0  success
  1  failure (unreadable or malformed dump, I/O error, bad configuration)
  2  wrong usage
  3  the dump changed while it was being indexed; the index was discarded
  4  the index is being written by another process
  5  the command needs the full stage (run `verne index --full <dump>`)

Results go to stdout (--format table|json; table on a terminal, json otherwise),
diagnostics to stderr. The index folder is --index-dir, else VERNE_INDEX_DIR, else
index_dir in the config file (VERNE_CONFIG, else the OS config directory), else
the OS cache directory.";

/// Failures with their own exit code.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    #[error("{0} needs the full stage; run `verne index --full {1}` first")]
    NeedsFull(&'static str, String),
}

/// The exit code for an error: the first known kind in its chain.
pub(crate) fn exit_code(err: &anyhow::Error) -> u8 {
    for cause in err.chain() {
        if let Some(e) = cause.downcast_ref::<verne_index::IndexError>() {
            match e {
                verne_index::IndexError::DumpModified { .. } => return exit::DUMP_CHANGED,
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
    }
    exit::FAILURE
}

/// Options every command shares.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Common<'a> {
    pub(crate) index_dir: Option<&'a Path>,
    pub(crate) format: Option<Format>,
}

/// The resolved configuration of one command run.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) config: Config,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) root: IndexRoot,
    pub(crate) format: Format,
}

impl Context {
    pub(crate) fn new(common: Common<'_>) -> anyhow::Result<Self> {
        let config_path = verne_store::config::config_path();
        let config = match &config_path {
            Some(p) => Config::load_from(p)?,
            None => Config::default(),
        };
        let root = IndexRoot::resolve(common.index_dir, &config)?;
        Ok(Self {
            config,
            config_path,
            root,
            format: Format::resolve(common.format),
        })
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
}

impl Dump {
    pub(crate) fn open(ctx: &Context, path: &Path) -> anyhow::Result<Self> {
        let src = FileSource::open(path)?;
        let fingerprint =
            Fingerprint::of_file(&src).with_context(|| format!("reading {}", path.display()))?;
        let dir = ctx.root.folder(&fingerprint);
        Ok(Self {
            path: path.to_path_buf(),
            src,
            fingerprint,
            dir,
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

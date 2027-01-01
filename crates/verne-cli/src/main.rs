//! `verne`: heap dump analysis from the command line.
//!
//! Rules for this crate:
//! - Never interactive. Results go to stdout, diagnostics to stderr, exit codes are stable.
//! - This is the only crate that prints; all output goes through one output module.

mod cmd;
mod debug_graph;
mod debug_index;
mod debug_report;
mod debug_scan;
mod output;
mod rss;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::cmd::{Common, Context};
use crate::output::Format;

#[derive(Debug, Parser)]
#[command(
    name = "verne",
    version,
    about = "Heap dump analysis for people and agents",
    after_help = cmd::EXIT_CODES_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Options of every stable command.
#[derive(Debug, Args)]
struct CommonArgs {
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        help = "Root folder of the indexes (default: VERNE_INDEX_DIR, else the config file, \
                else the OS cache directory)"
    )]
    index_dir: Option<PathBuf>,
    /// Output format (default: table on a terminal, json otherwise).
    #[arg(long, global = true, value_enum)]
    format: Option<Format>,
}

impl CommonArgs {
    fn context(&self) -> anyhow::Result<Context> {
        Context::new(Common {
            index_dir: self.index_dir.as_deref(),
            format: self.format,
        })
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Build a dump's index: the graph stage, or with --full also dominators and retained
    /// sizes. What exists is reused; a second run does nothing.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Index {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Also build the full stage (dominators, retained sizes, inbound references).
        #[arg(long)]
        full: bool,
        /// Rebuild from the dump even if an index exists.
        #[arg(long)]
        force: bool,
        /// Worker threads (default: the config file, else one per physical core).
        #[arg(long)]
        threads: Option<usize>,
        /// Where the arrays are built (for measurements).
        #[arg(long, value_enum, default_value_t = Placement::Auto, hide = true)]
        placement: Placement,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Show a dump's header and counts and the state of its index (none, graph, full).
    /// Builds nothing.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Info {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Objects and bytes per class. Builds the graph stage if there is no index. With the
    /// graph stage only, every object is counted, unreachable ones included; with the full
    /// stage, reachable objects only (as Eclipse MAT) and each class's retained size.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Histogram {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many classes.
        #[arg(long)]
        limit: Option<usize>,
        /// Order of the classes, largest first.
        #[arg(long, value_enum, default_value_t = cmd::histogram::Sort::Shallow)]
        sort: cmd::histogram::Sort,
        /// Worker threads, if the index has to be built.
        #[arg(long)]
        threads: Option<usize>,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// The indexes in the index root.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// The configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Developer tools: measurements and internals.
    #[command(subcommand)]
    Debug(DebugCommand),
}

#[derive(Debug, Subcommand)]
enum CacheCommand {
    /// List the indexes, least recently used first.
    Ls {
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Remove indexes by name (the folder name shown by `verne cache ls`).
    Rm {
        names: Vec<String>,
        /// Remove every index.
        #[arg(long, conflicts_with = "names")]
        all: bool,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Remove least recently used indexes until the root holds at most --max-size.
    Gc {
        /// Size limit, such as `20GiB` or `500MB`.
        #[arg(long, value_parser = parse_size)]
        max_size: u64,
        #[command(flatten)]
        common: CommonArgs,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the config file's path (it may not exist).
    Path {
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Print the effective settings and where each comes from.
    Show {
        #[command(flatten)]
        common: CommonArgs,
    },
}

/// `--placement` of `verne index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Placement {
    Auto,
    Ram,
    File,
}

fn parse_size(s: &str) -> Result<u64, String> {
    verne_store::config::parse_size(s).ok_or_else(|| format!("not a size: {s:?}"))
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Scan the top-level records and run pass-1 statistics; print one JSON object.
    Scan {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads for pass 1 (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
    },
    /// Run the index front end (scan, pass 1, pass 2) and print counts and timings as JSON.
    Graph {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Write the raw graph (`degree.u32`, `targets.u32`, `shallow.u32`, `roots.u32`,
        /// `thread_locals.u32`, `meta.json`) into this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Read window per worker, in bytes.
        #[arg(long, default_value_t = verne_index::DEFAULT_WINDOW)]
        window: u64,
        /// Bytes of finished edges held for a slower earlier unit before workers pause.
        #[arg(long, default_value_t = verne_index::DEFAULT_PENDING_LIMIT)]
        pending_limit: u64,
    },
    /// Run the whole in-memory index pipeline (front end, dominators, retained sizes) and
    /// print timings, memory, counts and the largest retained objects and threads as JSON.
    Index {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
    },
    /// Build the index in memory and print the leak report: suspects, where their memory
    /// accumulates and what keeps it alive, threads, and the top consumers.
    Report {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// A suspect retains at least this share of the reachable heap, in percent.
        #[arg(long, default_value_t = 10.0, value_parser = parse_percent)]
        threshold: f64,
        /// `text` for a person, `json` for scripts and agents (see docs/report-json.md).
        #[arg(long, value_enum, default_value_t = debug_report::Format::Text)]
        format: debug_report::Format,
        /// Threads shown with their stack and the objects each frame holds.
        #[arg(long, default_value_t = 5)]
        threads: usize,
    },
}

/// A percentage above 0 and at most 100.
fn parse_percent(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if v > 0.0 && v <= 100.0 {
        Ok(v)
    } else {
        Err("must be above 0 and at most 100".to_owned())
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Index {
            dump,
            full,
            force,
            threads,
            placement,
            common,
        } => common.context().and_then(|ctx| {
            cmd::index::run(
                &ctx,
                &cmd::index::Args {
                    dump: &dump,
                    full,
                    force,
                    threads,
                    placement: match placement {
                        Placement::Auto => verne_index::disk::PlacementPolicy::Auto,
                        Placement::Ram => verne_index::disk::PlacementPolicy::Ram,
                        Placement::File => verne_index::disk::PlacementPolicy::File,
                    },
                },
            )
        }),
        Command::Info { dump, common } => {
            common.context().and_then(|ctx| cmd::info::run(&ctx, &dump))
        }
        Command::Histogram {
            dump,
            limit,
            sort,
            threads,
            common,
        } => common.context().and_then(|ctx| {
            cmd::histogram::run(
                &ctx,
                &cmd::histogram::Args {
                    dump: &dump,
                    limit,
                    sort,
                    threads,
                },
            )
        }),
        Command::Cache(CacheCommand::Ls { common }) => {
            common.context().and_then(|ctx| cmd::cache::ls(&ctx))
        }
        Command::Cache(CacheCommand::Rm { names, all, common }) => common
            .context()
            .and_then(|ctx| cmd::cache::rm(&ctx, &names, all)),
        Command::Cache(CacheCommand::Gc { max_size, common }) => common
            .context()
            .and_then(|ctx| cmd::cache::gc(&ctx, max_size)),
        Command::Config(ConfigCommand::Path { common }) => {
            common.context().and_then(|ctx| cmd::config::path(&ctx))
        }
        Command::Config(ConfigCommand::Show { common }) => {
            common.context().and_then(|ctx| cmd::config::show(&ctx))
        }
        Command::Debug(DebugCommand::Scan { dump, threads }) => debug_scan::run(&dump, threads),
        Command::Debug(DebugCommand::Graph {
            dump,
            threads,
            out,
            window,
            pending_limit,
        }) => debug_graph::run(&debug_graph::Args {
            dump: &dump,
            threads,
            out: out.as_deref(),
            window,
            pending_limit,
        }),
        Command::Debug(DebugCommand::Index { dump, threads }) => debug_index::run(&dump, threads),
        Command::Debug(DebugCommand::Report {
            dump,
            threshold,
            format,
            threads,
        }) => debug_report::run(&debug_report::Args {
            dump: &dump,
            threshold,
            format,
            threads,
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            output::error(&e);
            ExitCode::from(cmd::exit_code(&e))
        }
    }
}

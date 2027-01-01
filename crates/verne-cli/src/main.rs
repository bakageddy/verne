//! `verne`: heap dump analysis from the command line.
//!
//! Rules for this crate:
//! - Never interactive. Results go to stdout, diagnostics to stderr, exit codes are stable.
//! - This is the only crate that prints; all output goes through one output module.

mod debug_graph;
mod debug_index;
mod debug_report;
mod debug_scan;
mod output;
mod rss;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "verne",
    version,
    about = "Heap dump analysis for people and agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Developer tools: measurements and internals.
    #[command(subcommand)]
    Debug(DebugCommand),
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

/// Exit code for a failed command (usage errors exit with 2, from clap).
const EXIT_FAILURE: u8 = 1;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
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
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

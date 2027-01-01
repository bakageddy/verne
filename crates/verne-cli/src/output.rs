//! The only place in the workspace that prints. Results go to stdout, diagnostics to stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::io::Write;

/// Prints one JSON value on stdout, followed by a newline.
pub(crate) fn json(value: &serde_json::Value) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

/// Prints an error and its causes on stderr.
pub(crate) fn error(err: &anyhow::Error) {
    eprintln!("error: {err:#}");
}

/// Prints any serializable value as JSON on stdout, followed by a newline (written as it is
/// serialized: no intermediate `serde_json::Value`).
pub(crate) fn serialize<T: serde::Serialize + ?Sized>(value: &T) -> anyhow::Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

/// Prints text on stdout as it is formatted.
pub(crate) fn text(value: &dyn std::fmt::Display) -> anyhow::Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    write!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

/// Prints a diagnostic line on stderr.
pub(crate) fn note(line: &dyn std::fmt::Display) {
    eprintln!("{line}");
}

//! The app's only writes to stdout and stderr: the self-check's JSON and diagnostics.
#![allow(clippy::print_stdout, clippy::print_stderr)] // this module is the one place allowed

/// One line on stderr.
pub(crate) fn err(line: &str) {
    eprintln!("{line}");
}

/// The self-check's result on stdout.
pub(crate) fn json(value: &serde_json::Value) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("verne-app: cannot print the result: {e}"),
    }
}

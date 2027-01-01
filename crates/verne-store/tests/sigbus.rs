//! The `SIGBUS` handler of mapped dumps, in child processes of this test binary: a truncated
//! dump ends the process with a message and exit code 3; a fault elsewhere keeps its default.
//!
//! An integration test, not a unit test: spawning a process duplicates every open file of the
//! parent until the child execs, which would hold the index lock files of concurrent unit tests.

#![cfg(target_os = "linux")]
#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};

use verne_store::sigbus::DUMP_CHANGED_EXIT;
use verne_store::{DumpSource, FileSource};

/// Environment variable that makes [`child`] run: the case to run and the file to use.
const CHILD_ENV: &str = "VERNE_SIGBUS_CHILD";

/// Runs this test binary again on [`child`] alone with `case`; its status and stderr.
fn run_child(case: &str, file: &Path) -> (ExitStatus, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, format!("{case}:{}", file.display()))
        .output()
        .unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Not a test by itself: the child process of the tests below (does nothing without
/// [`CHILD_ENV`]).
#[test]
fn child() {
    let Some(arg) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let arg = arg.into_string().unwrap();
    let (case, path) = arg.split_once(':').unwrap();
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&vec![7u8; 1 << 20]).unwrap();
    f.sync_all().unwrap();
    // Keeps the foreign mapping alive to the end of the child.
    let foreign;
    let bytes: &[u8] = if case == "dump" {
        let src = Box::leak(Box::new(FileSource::open(path).unwrap()));
        src.as_slice().unwrap()
    } else {
        // A mapping that is not a dump: the handler must leave its fault alone. A dump is
        // mapped too, so the handler is installed.
        let other = format!("{path}.dump");
        std::fs::write(&other, [1u8; 4096]).unwrap();
        let src = Box::leak(Box::new(FileSource::open(&other).unwrap()));
        assert!(src.is_mapped());
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: a test file of this process, truncated below on purpose.
        foreign = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        &foreign
    };
    assert_eq!(bytes.len(), 1 << 20);
    assert_eq!(bytes[(1 << 20) - 1], 7);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(4096)
        .unwrap();
    // The first page is still there; the last one is gone.
    let first = std::hint::black_box(bytes[0]);
    let last = std::hint::black_box(bytes[(1 << 20) - 1]);
    // Not reached: the read above faults.
    std::process::exit(i32::from(first) + i32::from(last));
}

#[test]
fn truncated_dump_exits_with_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let (status, stderr) = run_child("dump", &dir.path().join("dump.hprof"));
    assert_eq!(status.code(), Some(DUMP_CHANGED_EXIT), "{stderr}");
    assert!(
        stderr.contains("truncated while verne was reading it"),
        "{stderr}"
    );
}

#[test]
fn other_faults_keep_their_default() {
    let dir = tempfile::tempdir().unwrap();
    let (status, stderr) = run_child("other", &dir.path().join("other.bin"));
    assert_eq!(status.signal(), Some(libc::SIGBUS), "{stderr}");
    assert!(!stderr.contains("truncated"), "{stderr}");
}

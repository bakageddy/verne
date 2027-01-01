//! Turning a fault in a mapped dump into a clear message and exit code 3.
//!
//! A mapped dump that another process truncates while verne reads it makes the next access to a
//! page past the new end raise `SIGBUS` (Linux and macOS both do this for pages of a shared
//! file mapping that lie beyond the end of the file). Left alone, the process would die with
//! "Bus error" and no word about why. The handler installed here checks whether the faulting
//! address lies inside a registered dump mapping; if it does, it writes a fixed message to
//! stderr and exits with [`DUMP_CHANGED_EXIT`] (the CLI's "dump changed" code). Any other
//! `SIGBUS` is none of its business: it puts back the disposition it found and lets the fault
//! happen again under it (a fault from an instruction repeats when the handler returns; a
//! signal sent with `kill` is raised again).
//!
//! The handler only loads atomics and calls `write`, `_exit`, `sigaction` and `raise`, which
//! are async-signal-safe. Registered ranges live in a fixed table of atomics, so registering
//! never allocates and the handler never takes a lock.
//!
//! Windows needs none of this: a file that is mapped cannot be truncated there
//! (`SetEndOfFile` fails with `ERROR_USER_MAPPED_FILE`).

#![allow(unsafe_code)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Exit code after a dump was truncated under its mapping: the CLI's "the dump changed while
/// it was being indexed" (`verne --help`).
pub const DUMP_CHANGED_EXIT: i32 = 3;

const MESSAGE: &[u8] = b"verne: error: the dump file was truncated while verne was reading it \
(another program shortened or replaced it); stopping. Nothing was written for this dump.\n";

/// Dump mappings that can be open at once with truncation reported. A source that finds the
/// table full reads positionally instead.
const SLOTS: usize = 64;

/// `[start, end)` of registered mappings; a slot is free when `start` is 0.
static RANGES: [(AtomicUsize, AtomicUsize); SLOTS] =
    [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; SLOTS];

/// The `SIGBUS` disposition found when the handler was installed.
static PREVIOUS: OnceLock<libc::sigaction> = OnceLock::new();

/// Whether the handler is installed (set once; `false` if `sigaction` failed).
static INSTALLED: OnceLock<bool> = OnceLock::new();

/// A registered mapping; unregisters when dropped (before the mapping is removed).
#[derive(Debug)]
pub(crate) struct Registration {
    slot: usize,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some((start, end)) = RANGES.get(self.slot) {
            end.store(0, Ordering::SeqCst);
            start.store(0, Ordering::SeqCst);
        }
    }
}

/// Registers `[start, start + len)` as dump bytes, installing the handler on first use.
/// `None` when the handler could not be installed or the table is full (the caller should not
/// map then).
pub(crate) fn register(start: usize, len: usize) -> Option<Registration> {
    if start == 0 || len == 0 || !*INSTALLED.get_or_init(install) {
        return None;
    }
    let end = start.checked_add(len)?;
    for (slot, (s, e)) in RANGES.iter().enumerate() {
        if s.compare_exchange(0, start, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            e.store(end, Ordering::SeqCst);
            return Some(Registration { slot });
        }
    }
    None
}

fn install() -> bool {
    // SAFETY: `sigaction` with a null new action only reads the current one into `old`, a
    // zeroed plain-data struct of the right type.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGBUS, std::ptr::null(), &raw mut old) } != 0 {
        return false;
    }
    // Stored before the handler can run, so the handler always finds it.
    let _ = PREVIOUS.set(old);
    // SAFETY: a zeroed `sigaction` is valid; the fields that matter are set below. The handler
    // is an `extern "C"` function of the three-argument form `SA_SIGINFO` requires.
    let mut new: libc::sigaction = unsafe { std::mem::zeroed() };
    new.sa_sigaction = on_sigbus as *const () as libc::sighandler_t;
    // SA_ONSTACK: the Rust runtime gives every thread an alternate signal stack; use it, as the
    // fault may come from deep recursion. No SA_NODEFER: a second SIGBUS during the handler
    // waits.
    new.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // SAFETY: `sa_mask` is a valid signal set owned by `new`.
    unsafe { libc::sigemptyset(&raw mut new.sa_mask) };
    // SAFETY: installs a handler that only does async-signal-safe work (see the module doc).
    unsafe { libc::sigaction(libc::SIGBUS, &raw const new, std::ptr::null_mut()) == 0 }
}

/// Whether `addr` lies in a registered mapping. Async-signal-safe: atomic loads only.
fn in_dump(addr: usize) -> bool {
    RANGES.iter().any(|(s, e)| {
        let start = s.load(Ordering::SeqCst);
        start != 0 && addr >= start && addr < e.load(Ordering::SeqCst)
    })
}

extern "C" fn on_sigbus(sig: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    // SAFETY: with SA_SIGINFO the kernel passes a valid `siginfo_t`; `si_addr` is the faulting
    // address for the fault codes of SIGBUS.
    let (addr, code) = if info.is_null() {
        (0, 0)
    } else {
        unsafe { ((*info).si_addr() as usize, (*info).si_code) }
    };
    // A user-sent SIGBUS (`kill`, `raise`) has si_code <= 0 and no fault address.
    if code > 0 && in_dump(addr) {
        // SAFETY: `write` and `_exit` are async-signal-safe; MESSAGE is a static buffer. A
        // failed write changes nothing: the exit code still says what happened.
        unsafe {
            let _ = libc::write(2, MESSAGE.as_ptr().cast(), MESSAGE.len());
            libc::_exit(DUMP_CHANGED_EXIT);
        }
    }
    // Not ours: put back what was there and let it handle the signal.
    if let Some(prev) = PREVIOUS.get() {
        // SAFETY: restores a disposition the kernel gave us; `sigaction` is async-signal-safe.
        unsafe { libc::sigaction(sig, prev, std::ptr::null_mut()) };
    } else {
        // SAFETY: as above, with the default disposition.
        unsafe { libc::signal(sig, libc::SIG_DFL) };
    }
    if code <= 0 {
        // Sent, not a fault: it would not repeat by itself. It stays blocked until we return.
        // SAFETY: `raise` is async-signal-safe.
        unsafe { libc::raise(sig) };
    }
    // A fault repeats when the faulting instruction runs again, under the restored disposition.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_register_and_unregister() {
        let a = register(0x1000_0000, 0x1000).unwrap();
        assert!(in_dump(0x1000_0000));
        assert!(in_dump(0x1000_0fff));
        assert!(!in_dump(0x1000_1000));
        assert!(!in_dump(0x0fff_ffff));
        drop(a);
        assert!(!in_dump(0x1000_0000));
        assert!(register(0, 10).is_none());
        assert!(register(0x2000, 0).is_none());
    }

    /// Environment variable that makes [`child`] run: the case to run and the file to use.
    const CHILD_ENV: &str = "VERNE_SIGBUS_CHILD";

    /// Runs the test binary again on [`child`] alone with `case`, and returns its status and
    /// stderr.
    #[cfg(target_os = "linux")]
    fn run_child(case: &str, file: &std::path::Path) -> (std::process::ExitStatus, String) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sigbus::tests::child",
                "--nocapture",
                "--test-threads=1",
            ])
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
        use std::io::Write;
        let Some(arg) = std::env::var_os(CHILD_ENV) else {
            return;
        };
        let arg = arg.into_string().unwrap();
        let (case, path) = arg.split_once(':').unwrap();
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(&vec![7u8; 1 << 20]).unwrap();
        f.sync_all().unwrap();
        // Keeps the foreign mapping alive to the end of the child.
        let mut foreign = None;
        let bytes: &[u8] = if case == "dump" {
            let src = Box::leak(Box::new(crate::FileSource::open(path).unwrap()));
            crate::DumpSource::as_slice(src).unwrap()
        } else {
            // A mapping that is not a dump: the handler must leave its fault alone. A dump is
            // mapped too, so the handler is installed.
            let other = format!("{path}.dump");
            std::fs::write(&other, [1u8; 4096]).unwrap();
            let src = Box::leak(Box::new(crate::FileSource::open(&other).unwrap()));
            assert!(src.is_mapped());
            let file = std::fs::File::open(path).unwrap();
            // SAFETY: a test file of this process, truncated below on purpose.
            let map = unsafe { memmap2::Mmap::map(&file) }.unwrap();
            foreign = Some(map);
            foreign.as_deref().unwrap()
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
        drop(foreign);
        std::process::exit(i32::from(first) + i32::from(last));
    }

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn other_faults_keep_their_default() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let (status, stderr) = run_child("other", &dir.path().join("other.bin"));
        assert_eq!(status.signal(), Some(libc::SIGBUS), "{stderr}");
        assert!(!stderr.contains("truncated"), "{stderr}");
    }
}

//! Giving a new array file its length with the disk space reserved.
//!
//! An array file is written through a shared mapping. If its blocks are only allocated when a
//! page is first written (a sparse file), a full disk shows up there as `SIGBUS`, which kills
//! the process. Reserving the blocks when the file is created turns that into an error the
//! writer can report. Only Linux does it here; elsewhere the file stays sparse as before.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;

/// Sets the length of the new, empty `file` to `bytes` and reserves the disk space for it
/// where the platform and file system allow. A full disk is an error of kind
/// [`io::ErrorKind::StorageFull`].
#[cfg(target_os = "linux")]
pub(super) fn reserve(file: &File, bytes: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if bytes == 0 {
        return file.set_len(0);
    }
    let len =
        libc::off_t::try_from(bytes).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
    loop {
        // SAFETY: `fallocate` only reads its integer arguments; the descriptor belongs to
        // `file`, which is borrowed for the call and so stays open.
        let r = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            // The file system cannot reserve space (some network and FUSE file systems): keep
            // the sparse file, as before.
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => return file.set_len(bytes),
            _ => return Err(e),
        }
    }
}

/// Sets the length of the new, empty `file` to `bytes`; the file is sparse where the file
/// system allows.
#[cfg(not(target_os = "linux"))]
pub(super) fn reserve(file: &File, bytes: u64) -> io::Result<()> {
    file.set_len(bytes)
}

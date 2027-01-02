//! On-disk indexes: one folder per dump, one file per array, and `meta.json`.
//!
//! ```text
//! <root>/                      see `IndexRoot` for where it is
//!   <fingerprint>/             32 hex digits (`Fingerprint::folder_name`); mode 0700 on Unix
//!     lock                     OS file lock held while a stage is written; holds the
//!                              writer's pid for error messages
//!     meta.json                written last, atomically; its presence marks the index complete
//!     meta.json.tmp            only while `finish` runs
//!     last-used                empty; its modification time is the last open (for eviction)
//!     <array>.bin              raw little-endian elements, no header; type and length are in
//!                              meta.json
//!     <name>.scratch           a stage's temporary array, only while it is built; never listed
//!                              in meta.json, removed when dropped or by the next writer
//!   .trash-<fingerprint>-<pid> a folder being deleted
//! ```
//!
//! Files are created with mode 0600 on Unix.
//!
//! Stages only add files: a later stage reopens a complete index with
//! [`IndexWriter::extend`], writes new arrays, and replaces `meta.json` atomically. No array
//! file is modified after the metadata that lists it is published, which is what makes it safe
//! to map them read-only while another process adds a stage.
//!
//! Assumption (accepted for now): nobody truncates or rewrites index files behind our back. If
//! that happens while an array is mapped, reads of the missing part raise `SIGBUS` on Unix.

#[cfg(target_endian = "big")]
compile_error!("the index format is little-endian and verne-store does not byte-swap");

mod map;
mod meta;
mod read;
mod reserve;
mod root;
mod write;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub use meta::{ArrayEntry, DumpInfo, IndexMeta, Stage};
pub use read::{Index, SharedArray};
pub use root::{Eviction, INDEX_DIR_ENV, IndexInfo, IndexRoot, IndexState, RootSource};
pub use write::{FileArray, IndexWriter, WriterOptions};

use crate::ElementType;

/// The metadata file.
pub const META_FILE: &str = "meta.json";
/// The lock file.
pub const LOCK_FILE: &str = "lock";
/// The file whose modification time records the last open.
pub const USED_FILE: &str = "last-used";
/// Extension of array files.
pub const ARRAY_EXT: &str = "bin";
/// Extension of scratch files (see [`IndexWriter::scratch_array`]).
pub const SCRATCH_EXT: &str = "scratch";
/// Longest array name.
pub const MAX_NAME_LEN: usize = 64;

/// Errors from index folders.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IndexError {
    #[error("I/O error on {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("not enough disk space for {} ({bytes} bytes)", path.display())]
    NoSpace { path: PathBuf, bytes: u64 },
    #[error("no complete index in {} (no {META_FILE})", dir.display())]
    Missing { dir: PathBuf },
    #[error(
        "index in {} has format version {found}, this build reads version {expected}",
        dir.display()
    )]
    FormatVersion {
        dir: PathBuf,
        found: u32,
        expected: u32,
    },
    #[error("corrupt index metadata {}", path.display())]
    CorruptMeta {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "array {name:?} in {}: file is {actual} bytes, metadata says {expected}",
        dir.display()
    )]
    ArraySize {
        dir: PathBuf,
        name: String,
        expected: u64,
        actual: u64,
    },
    #[error(
        "index {} is being written by another process{}",
        dir.display(),
        holder.as_ref().map_or_else(String::new, |h| format!(" ({h})"))
    )]
    Locked {
        dir: PathBuf,
        holder: Option<String>,
    },
    #[error("index {} is already complete; extend it or remove it first", dir.display())]
    AlreadyComplete { dir: PathBuf },
    #[error(
        "invalid array name {name:?}: use 1 to {MAX_NAME_LEN} of a-z, 0-9, '_', '-', '.', \
         starting with a letter or digit"
    )]
    InvalidName { name: String },
    #[error("array {name:?} already exists in this index")]
    NameTaken { name: String },
    #[error("no array {name:?} in this index")]
    NoSuchArray { name: String },
    #[error("array {name:?} holds {stored}, not {requested}")]
    TypeMismatch {
        name: String,
        stored: ElementType,
        requested: ElementType,
    },
    #[error("array {name:?} of {len} elements does not fit in memory on this target")]
    TooLarge { name: String, len: u64 },
    #[error(
        "no index folder: the OS reports no cache directory; set {} or index_dir in the \
         config file",
        root::INDEX_DIR_ENV
    )]
    NoDefaultRoot,
    #[error("cannot serialize the index metadata")]
    Serialize(#[source] serde_json::Error),
}

pub(crate) fn io_err(path: &Path) -> impl FnOnce(io::Error) -> IndexError + '_ {
    move |source| IndexError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The error for `source`, raised while creating the `bytes` long file `path`: a full disk is
/// [`IndexError::NoSpace`], so the user is told what to free rather than shown an I/O error.
pub(crate) fn create_err(path: &Path, bytes: u64, source: io::Error) -> IndexError {
    if source.kind() == io::ErrorKind::StorageFull {
        IndexError::NoSpace {
            path: path.to_path_buf(),
            bytes,
        }
    } else {
        io_err(path)(source)
    }
}

/// Checks an array name (it becomes a file name).
pub(crate) fn check_name(name: &str) -> Result<(), IndexError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.'))
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric());
    if ok {
        Ok(())
    } else {
        Err(IndexError::InvalidName {
            name: name.to_owned(),
        })
    }
}

/// File name of an array.
pub(crate) fn array_file(name: &str) -> String {
    format!("{name}.{ARRAY_EXT}")
}

/// File name of a scratch array.
pub(crate) fn scratch_file(name: &str) -> String {
    format!("{name}.{SCRATCH_EXT}")
}

/// Size in bytes of `len` elements of `ty`, if it fits in a `u64`.
pub(crate) fn byte_len(ty: ElementType, len: u64) -> Option<u64> {
    len.checked_mul(ty.size())
}

/// Creates `dir` and missing parents; new directories get mode 0700 on Unix, and `dir`
/// itself is set to 0700 even if it existed.
pub(crate) fn create_private_dir(dir: &Path) -> Result<(), IndexError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(dir).map_err(io_err(dir))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(io_err(dir))?;
    }
    #[cfg(not(unix))]
    builder.create(dir).map_err(io_err(dir))?;
    Ok(())
}

/// Options for creating a file readable only by its owner (mode 0600 on Unix).
pub(crate) fn private_file() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut o = OpenOptions::new();
        o.mode(0o600);
        o
    }
    #[cfg(not(unix))]
    OpenOptions::new()
}

/// Outcome of trying to take a folder's lock.
pub(crate) enum TryLock {
    Acquired(File),
    Held(Option<String>),
}

/// Tries to take the exclusive lock on `dir/lock` without waiting, creating the file if
/// needed. On success the holder description of this process is written into the file.
pub(crate) fn try_lock(dir: &Path) -> Result<TryLock, IndexError> {
    use std::io::{Read, Write};
    let path = dir.join(LOCK_FILE);
    let mut file = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(io_err(&path))?;
    match file.try_lock() {
        Ok(()) => {
            let holder = holder_description();
            file.set_len(0).map_err(io_err(&path))?;
            file.write_all(holder.as_bytes()).map_err(io_err(&path))?;
            Ok(TryLock::Acquired(file))
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            // Best effort: on Windows the locked file cannot be read, so there is no holder.
            let mut text = String::new();
            let holder = file
                .read_to_string(&mut text)
                .ok()
                .map(|_| text.trim().to_owned())
                .filter(|t| !t.is_empty());
            Ok(TryLock::Held(holder))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(io_err(&path)(e)),
    }
}

/// `pid 1234 (verne)`.
fn holder_description() -> String {
    let exe = std::env::current_exe().ok();
    let name = exe
        .as_deref()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned());
    match name {
        Some(n) => format!("pid {} ({n})", std::process::id()),
        None => format!("pid {}", std::process::id()),
    }
}

/// Milliseconds since the Unix epoch, now.
pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;

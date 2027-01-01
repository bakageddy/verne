//! Dump sources: positional, thread-safe reads of the dump's bytes. The dump is never mapped
//! (approved decision): a truncated or shrinking file must give an error, not a SIGBUS.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Errors from storage operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    #[error("read of {len} bytes at offset {offset} is out of range (source length {source_len})")]
    OutOfRange {
        offset: u64,
        len: u64,
        source_len: u64,
    },
    #[error("cannot open {}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// An index file operation failed (creating an output array in an index folder).
    #[cfg(not(target_family = "wasm"))]
    #[error(transparent)]
    Index(Box<crate::index::IndexError>),
    #[error("read of {len} bytes at offset {offset} failed")]
    Read {
        offset: u64,
        len: u64,
        #[source]
        source: io::Error,
    },
}

/// Length and modification time of a dump, to tell whether it changed while it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceStat {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// Random-access, read-only bytes of a dump.
///
/// Implementations have no shared cursor: any number of threads may call `read_exact_at`
/// concurrently.
pub trait DumpSource: Send + Sync {
    /// Length in bytes.
    fn len(&self) -> u64;

    /// Whether the source has no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `buf` with the bytes at `offset..offset + buf.len()`. A range past the end is
    /// [`StoreError::OutOfRange`] and leaves `buf` unspecified.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError>;

    /// The source's length and modification time as they are now (for a file: of the path, so
    /// a file replaced under the same name counts as changed). `None` when the source cannot
    /// change (memory) or the platform cannot tell. A file that is gone is an error.
    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        Ok(None)
    }

    /// The length and modification time taken when the source was opened, to compare with
    /// [`stat_now`](Self::stat_now). `None` as there.
    fn stat_at_open(&self) -> Option<SourceStat> {
        None
    }
}

fn len_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// Checks `offset..offset + len` against `source_len`.
fn check_range(offset: u64, len: usize, source_len: u64) -> Result<(), StoreError> {
    let len = len_u64(len);
    match offset.checked_add(len) {
        Some(end) if end <= source_len => Ok(()),
        _ => Err(StoreError::OutOfRange {
            offset,
            len,
            source_len,
        }),
    }
}

impl<T: DumpSource + ?Sized> DumpSource for &T {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        (**self).read_exact_at(offset, buf)
    }
    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        (**self).stat_now()
    }
    fn stat_at_open(&self) -> Option<SourceStat> {
        (**self).stat_at_open()
    }
}

impl<T: DumpSource + ?Sized> DumpSource for Arc<T> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        (**self).read_exact_at(offset, buf)
    }
    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        (**self).stat_now()
    }
    fn stat_at_open(&self) -> Option<SourceStat> {
        (**self).stat_at_open()
    }
}

impl<T: DumpSource + ?Sized> DumpSource for Box<T> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        (**self).read_exact_at(offset, buf)
    }
    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        (**self).stat_now()
    }
    fn stat_at_open(&self) -> Option<SourceStat> {
        (**self).stat_at_open()
    }
}

/// A dump held in memory (tests, wasm).
#[derive(Debug, Clone, Default)]
pub struct MemorySource {
    data: Arc<[u8]>,
}

impl MemorySource {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Self {
        Self { data: data.into() }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
}

impl DumpSource for MemorySource {
    fn len(&self) -> u64 {
        len_u64(self.data.len())
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let out_of_range = || StoreError::OutOfRange {
            offset,
            len: len_u64(buf.len()),
            source_len: self.len(),
        };
        let start = usize::try_from(offset).map_err(|_| out_of_range())?;
        let end = start.checked_add(buf.len()).ok_or_else(out_of_range)?;
        let src = self.data.get(start..end).ok_or_else(out_of_range)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// A dump file read with positional I/O.
///
/// Unix uses `pread` (`FileExt::read_exact_at`), Windows `seek_read` (which moves the file
/// cursor, but every call passes its own offset, so concurrent calls stay correct); other
/// targets fall back to a mutex around seek + read.
#[derive(Debug)]
pub struct FileSource {
    #[cfg(any(unix, windows))]
    file: File,
    #[cfg(not(any(unix, windows)))]
    file: std::sync::Mutex<File>,
    len: u64,
    modified: Option<SystemTime>,
    path: PathBuf,
}

impl FileSource {
    /// Opens `path` read-only. The length and modification time are taken once, at open.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let open_err = |source| StoreError::Open {
            path: path.clone(),
            source,
        };
        let file = File::open(&path).map_err(open_err)?;
        let meta = file.metadata().map_err(open_err)?;
        let len = meta.len();
        let modified = meta.modified().ok();
        Ok(Self {
            #[cfg(any(unix, windows))]
            file,
            #[cfg(not(any(unix, windows)))]
            file: std::sync::Mutex::new(file),
            len,
            modified,
            path,
        })
    }

    /// Modification time of the file when it was opened, where the platform reports one.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(unix)]
    fn read_impl(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        self.file.read_exact_at(buf, offset)
    }

    #[cfg(windows)]
    fn read_impl(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match self.file.seek_read(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = buf.get_mut(n..).unwrap_or_default();
                    offset = offset.saturating_add(len_u64(n));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn read_impl(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        // A poisoned lock only means another reader panicked; the file itself is fine.
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

impl DumpSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn stat_now(&self) -> Result<Option<SourceStat>, StoreError> {
        let meta = std::fs::metadata(&self.path).map_err(|source| StoreError::Open {
            path: self.path.clone(),
            source,
        })?;
        Ok(Some(SourceStat {
            len: meta.len(),
            modified: meta.modified().ok(),
        }))
    }

    fn stat_at_open(&self) -> Option<SourceStat> {
        Some(SourceStat {
            len: self.len,
            modified: self.modified,
        })
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        check_range(offset, buf.len(), self.len)?;
        self.read_impl(offset, buf)
            .map_err(|source| StoreError::Read {
                offset,
                len: len_u64(buf.len()),
                source,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_source_reads_and_rejects_out_of_range() {
        let s = MemorySource::new(vec![1u8, 2, 3, 4, 5]);
        assert_eq!(s.len(), 5);
        let mut b = [0u8; 2];
        s.read_exact_at(3, &mut b).unwrap();
        assert_eq!(b, [4, 5]);
        s.read_exact_at(5, &mut []).unwrap();
        for (off, n) in [(4, 2), (6, 0), (u64::MAX, 1)] {
            let mut b = vec![0u8; n];
            assert!(matches!(
                s.read_exact_at(off, &mut b),
                Err(StoreError::OutOfRange { .. })
            ));
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn file_source_reads_concurrently() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("verne-store-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source.bin");
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();

        let src = Arc::new(FileSource::open(&path).unwrap());
        assert_eq!(src.len(), 100_000);
        assert_eq!(src.path(), path);
        std::thread::scope(|scope| {
            for t in 0..8u64 {
                let src = Arc::clone(&src);
                let data = &data;
                scope.spawn(move || {
                    let mut buf = vec![0u8; 777];
                    for k in 0..200u64 {
                        let off = (t * 7919 + k * 104_729) % (100_000 - 777);
                        src.read_exact_at(off, &mut buf).unwrap();
                        let o = usize::try_from(off).unwrap();
                        assert_eq!(buf, data[o..o + 777]);
                    }
                });
            }
        });
        let mut buf = [0u8; 10];
        assert!(matches!(
            src.read_exact_at(99_995, &mut buf),
            Err(StoreError::OutOfRange {
                source_len: 100_000,
                ..
            })
        ));
        assert!(matches!(
            FileSource::open(dir.join("missing")),
            Err(StoreError::Open { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

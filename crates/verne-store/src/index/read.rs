//! Reading a complete index.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use memmap2::Mmap;

use super::meta::{ArrayEntry, IndexMeta, Stage};
use super::{IndexError, USED_FILE, array_file, byte_len, io_err, map, private_file};
use crate::{Element, from_bytes};

/// A complete index folder, opened for reading.
///
/// Opening reads and checks `meta.json` and the size of every array file (one `stat` each);
/// no array file is opened or mapped until [`array`](Self::array) asks for it. Each mapping is
/// then kept for the life of the `Index`, and the slices handed out borrow it: nothing is
/// copied. `Index` is `Sync`; any number of threads may read arrays at once.
#[derive(Debug)]
pub struct Index {
    dir: PathBuf,
    meta: IndexMeta,
    /// One slot per entry of `meta.arrays`; `Some(None)` is an empty array (nothing to map).
    maps: Box<[OnceLock<Option<Mmap>>]>,
}

impl Index {
    /// Opens the index in `dir`. A folder without metadata is [`IndexError::Missing`], another
    /// format version [`IndexError::FormatVersion`], an array file of the wrong size
    /// [`IndexError::ArraySize`]. Records the open as the folder's last use.
    pub fn open(dir: &Path) -> Result<Self, IndexError> {
        let meta = IndexMeta::read(dir)?;
        check_sizes(dir, &meta)?;
        touch_used(dir);
        let maps = meta.arrays.iter().map(|_| OnceLock::new()).collect();
        Ok(Self {
            dir: dir.to_path_buf(),
            meta,
            maps,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn meta(&self) -> &IndexMeta {
        &self.meta
    }

    pub fn stage(&self) -> Stage {
        self.meta.stage
    }

    pub fn has_array(&self, name: &str) -> bool {
        self.meta.array(name).is_some()
    }

    /// Deserializes the indexer's section of the metadata, borrowing from it where `D` allows.
    pub fn indexer<'a, D: serde::Deserialize<'a>>(&'a self) -> Result<D, IndexError> {
        self.meta
            .indexer()
            .map_err(|source| IndexError::CorruptMeta {
                path: self.dir.join(super::META_FILE),
                source,
            })
    }

    /// The array `name`, mapped on first use and borrowed from the mapping.
    pub fn array<T: Element>(&self, name: &str) -> Result<&[T], IndexError> {
        let (i, entry) = self
            .meta
            .arrays
            .iter()
            .enumerate()
            .find(|(_, a)| a.name == name)
            .ok_or_else(|| IndexError::NoSuchArray {
                name: name.to_owned(),
            })?;
        if entry.ty != T::TYPE {
            return Err(IndexError::TypeMismatch {
                name: name.to_owned(),
                stored: entry.ty,
                requested: T::TYPE,
            });
        }
        let slot = self.maps.get(i).ok_or_else(|| IndexError::NoSuchArray {
            name: name.to_owned(),
        })?;
        let map = if let Some(m) = slot.get() {
            m
        } else {
            // Two threads may both map the array the first time; one mapping is kept and the
            // other unmapped. That is cheaper than a lock on every access.
            let _ = slot.set(self.map_array(entry)?);
            slot.get().ok_or_else(|| IndexError::NoSuchArray {
                name: name.to_owned(),
            })?
        };
        let path = || self.dir.join(array_file(name));
        from_bytes(map.as_deref().unwrap_or_default()).ok_or_else(|| IndexError::Io {
            path: path(),
            source: std::io::Error::other("mapping is not aligned for the element type"),
        })
    }

    /// A blob written with [`IndexWriter::write_bytes`](super::IndexWriter::write_bytes).
    pub fn bytes(&self, name: &str) -> Result<&[u8], IndexError> {
        self.array::<u8>(name)
    }

    fn map_array(&self, entry: &ArrayEntry) -> Result<Option<Mmap>, IndexError> {
        let path = self.dir.join(array_file(&entry.name));
        let expected = checked_bytes(entry)?;
        let file = std::fs::File::open(&path).map_err(io_err(&path))?;
        // Checked again on the open file: it is the size of this file that the mapping gets.
        let actual = file.metadata().map_err(io_err(&path))?.len();
        if actual != expected {
            return Err(size_error(&self.dir, entry, actual));
        }
        if expected == 0 {
            return Ok(None);
        }
        map::map_read(&file).map(Some).map_err(io_err(&path))
    }
}

fn checked_bytes(entry: &ArrayEntry) -> Result<u64, IndexError> {
    byte_len(entry.ty, entry.len)
        .filter(|&b| usize::try_from(b).is_ok())
        .ok_or_else(|| IndexError::TooLarge {
            name: entry.name.clone(),
            len: entry.len,
        })
}

fn size_error(dir: &Path, entry: &ArrayEntry, actual: u64) -> IndexError {
    IndexError::ArraySize {
        dir: dir.to_path_buf(),
        name: entry.name.clone(),
        expected: entry.byte_len(),
        actual,
    }
}

/// Checks that every listed array file has the size its entry implies.
pub(super) fn check_sizes(dir: &Path, meta: &IndexMeta) -> Result<(), IndexError> {
    for entry in &meta.arrays {
        let expected = checked_bytes(entry)?;
        let path = dir.join(array_file(&entry.name));
        let actual = std::fs::metadata(&path).map_err(io_err(&path))?.len();
        if actual != expected {
            return Err(size_error(dir, entry, actual));
        }
    }
    Ok(())
}

/// Sets the modification time of `dir/last-used` to now. Best effort: a read-only folder
/// still opens, it only loses its place in the eviction order.
pub(crate) fn touch_used(dir: &Path) {
    let path = dir.join(USED_FILE);
    if let Ok(f) = private_file()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

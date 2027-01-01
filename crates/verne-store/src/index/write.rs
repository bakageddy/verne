//! Writing an index stage.

use std::fs::File;
use std::io::Write;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use memmap2::MmapMut;
use serde::Serialize;

use super::meta::{ArrayEntry, DumpInfo, IndexMeta, Stage};
use super::{
    IndexError, LOCK_FILE, META_FILE, TryLock, USED_FILE, array_file, byte_len, check_name,
    create_private_dir, io_err, map, now_unix_ms, private_file, try_lock,
};
use crate::{Element, INDEX_FORMAT_VERSION, as_bytes, from_bytes, from_bytes_mut};

/// How an [`IndexWriter`] writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterOptions {
    /// `fsync` every array file, the metadata and the folder in [`IndexWriter::finish`], so a
    /// complete index survives a power cut. Off by default: an index can always be rebuilt,
    /// and a crash before the page cache is written back at worst leaves an index that fails
    /// validation (or, rarely, holds zeros), not a damaged dump.
    pub sync: bool,
}

/// Writes one stage of an index folder; holds the folder's lock until [`finish`] or drop.
///
/// Arrays handed out by [`array`] borrow the writer, so [`finish`] (which takes the writer by
/// value) cannot run while any of them is still being written.
///
/// [`finish`]: IndexWriter::finish
/// [`array`]: IndexWriter::array
#[derive(Debug)]
pub struct IndexWriter {
    dir: PathBuf,
    options: WriterOptions,
    dump: DumpInfo,
    created_unix_ms: u64,
    /// Arrays of earlier stages (empty for a new index). Never reopened for writing.
    earlier: Vec<ArrayEntry>,
    added: Mutex<Vec<ArrayEntry>>,
    /// Released when dropped (the OS drops the lock with the handle).
    lock: File,
}

impl IndexWriter {
    /// Starts a new index in `dir` (created with its parents if needed). Fails with
    /// [`IndexError::Locked`] if another writer holds the folder and with
    /// [`IndexError::AlreadyComplete`] if it already holds a complete index. Leftovers of an
    /// interrupted build (a folder without metadata) are removed.
    pub fn create(dir: &Path, dump: DumpInfo, options: WriterOptions) -> Result<Self, IndexError> {
        create_private_dir(dir)?;
        let lock = lock(dir)?;
        if dir.join(META_FILE).try_exists().map_err(io_err(dir))? {
            return Err(IndexError::AlreadyComplete {
                dir: dir.to_path_buf(),
            });
        }
        clear_folder(dir, |name| name == LOCK_FILE)?;
        let now = now_unix_ms();
        Ok(Self {
            dir: dir.to_path_buf(),
            options,
            dump,
            created_unix_ms: now,
            earlier: Vec::new(),
            added: Mutex::new(Vec::new()),
            lock,
        })
    }

    /// Reopens the complete index in `dir` to add arrays for a later stage. Existing arrays are
    /// validated and kept as they are; files not listed in the metadata (left by an
    /// interrupted earlier attempt) are removed. The current metadata stays valid until
    /// [`finish`](Self::finish) replaces it.
    pub fn extend(dir: &Path, options: WriterOptions) -> Result<Self, IndexError> {
        if !dir.is_dir() {
            return Err(IndexError::Missing {
                dir: dir.to_path_buf(),
            });
        }
        let lock = lock(dir)?;
        let meta = IndexMeta::read(dir)?;
        super::read::check_sizes(dir, &meta)?;
        let listed: Vec<String> = meta.arrays.iter().map(|a| array_file(&a.name)).collect();
        clear_folder(dir, |name| {
            [LOCK_FILE, META_FILE, USED_FILE].contains(&name) || listed.iter().any(|l| l == name)
        })?;
        Ok(Self {
            dir: dir.to_path_buf(),
            options,
            dump: meta.dump,
            created_unix_ms: meta.created_unix_ms,
            earlier: meta.arrays,
            added: Mutex::new(Vec::new()),
            lock,
        })
    }

    /// The index folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The dump this index describes.
    pub fn dump(&self) -> &DumpInfo {
        &self.dump
    }

    /// Whether an array named `name` exists (from an earlier stage or this one).
    pub fn has_array(&self, name: &str) -> bool {
        self.earlier.iter().any(|a| a.name == name) || self.added().iter().any(|a| a.name == name)
    }

    fn added(&self) -> std::sync::MutexGuard<'_, Vec<ArrayEntry>> {
        // A poisoned lock only means another thread panicked while holding it; the list is
        // pushed to atomically, so it is still consistent.
        self.added
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers `name` and creates its file, under the list lock so names stay unique.
    fn add(
        &self,
        entry: ArrayEntry,
        init: impl FnOnce(&File) -> std::io::Result<Option<MmapMut>>,
    ) -> Result<Option<MmapMut>, IndexError> {
        check_name(&entry.name)?;
        let too_large = || IndexError::TooLarge {
            name: entry.name.clone(),
            len: entry.len,
        };
        let bytes = byte_len(entry.ty, entry.len).ok_or_else(too_large)?;
        usize::try_from(bytes).map_err(|_| too_large())?;
        let mut added = self.added();
        if self
            .earlier
            .iter()
            .chain(added.iter())
            .any(|a| a.name == entry.name)
        {
            return Err(IndexError::NameTaken { name: entry.name });
        }
        let path = self.dir.join(array_file(&entry.name));
        let file = private_file()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io_err(&path))?;
        match init(&file) {
            Ok(map) => {
                added.push(entry);
                Ok(map)
            }
            Err(e) => {
                drop(file);
                // Best effort: an unlisted file is ignored by readers and removed by the next
                // writer anyway.
                let _ = std::fs::remove_file(&path);
                Err(io_err(&path)(e))
            }
        }
    }

    /// Creates a zero-filled array of `len` elements in its file and maps it for writing, so
    /// a stage can write its output straight into the index. The file is sparse where the
    /// file system allows, so untouched parts cost no disk space.
    pub fn array<T: Element>(&self, name: &str, len: u64) -> Result<FileArray<'_, T>, IndexError> {
        let entry = ArrayEntry {
            name: name.to_owned(),
            ty: T::TYPE,
            len,
        };
        let bytes = entry.byte_len();
        let map = self.add(entry, |file| {
            file.set_len(bytes)?;
            // A zero-length file cannot be mapped; an empty array needs no mapping.
            if bytes == 0 {
                Ok(None)
            } else {
                map::map_write(file).map(Some)
            }
        })?;
        Ok(FileArray {
            map,
            _marker: PhantomData,
        })
    }

    /// Writes an array computed elsewhere to its file. The bytes go from `data` to the page
    /// cache in one `write`; nothing else is copied.
    pub fn write_array<T: Element>(&self, name: &str, data: &[T]) -> Result<(), IndexError> {
        let entry = ArrayEntry {
            name: name.to_owned(),
            ty: T::TYPE,
            len: data.len() as u64,
        };
        self.add(entry, |mut file| {
            file.write_all(as_bytes(data))?;
            Ok(None)
        })
        .map(drop)
    }

    /// Writes a small blob (read back with [`Index::bytes`](super::Index::bytes)).
    pub fn write_bytes(&self, name: &str, data: &[u8]) -> Result<(), IndexError> {
        self.write_array(name, data)
    }

    /// Completes the stage: writes `meta.json` (to a temporary file, then renamed over the
    /// old one), listing every array of earlier stages and of this one, with `indexer` as the
    /// indexer's section. Returns the metadata written.
    pub fn finish<I: Serialize + ?Sized>(
        self,
        stage: Stage,
        indexer: &I,
    ) -> Result<IndexMeta, IndexError> {
        let Self {
            dir,
            options,
            dump,
            created_unix_ms,
            mut earlier,
            added,
            lock,
        } = self;
        let added = added
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if options.sync {
            for a in &added {
                let path = dir.join(array_file(&a.name));
                // Write access: Windows needs it to flush a file's buffers.
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(io_err(&path))?;
                f.sync_all().map_err(io_err(&path))?;
            }
        }
        earlier.extend(added);
        let meta = IndexMeta {
            format_version: INDEX_FORMAT_VERSION,
            stage,
            created_unix_ms,
            updated_unix_ms: now_unix_ms(),
            dump,
            arrays: earlier,
            indexer: serde_json::value::to_raw_value(indexer).map_err(IndexError::Serialize)?,
        };
        let json = serde_json::to_vec_pretty(&meta).map_err(IndexError::Serialize)?;
        let tmp = dir.join(format!("{META_FILE}.tmp"));
        {
            let mut f = private_file()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(io_err(&tmp))?;
            f.write_all(&json).map_err(io_err(&tmp))?;
            if options.sync {
                f.sync_all().map_err(io_err(&tmp))?;
            }
        }
        let path = dir.join(META_FILE);
        std::fs::rename(&tmp, &path).map_err(io_err(&path))?;
        if options.sync {
            sync_dir(&dir)?;
        }
        super::read::touch_used(&dir);
        drop(lock);
        Ok(meta)
    }
}

/// Takes the folder lock or reports who holds it.
fn lock(dir: &Path) -> Result<File, IndexError> {
    match try_lock(dir)? {
        TryLock::Acquired(f) => Ok(f),
        TryLock::Held(holder) => Err(IndexError::Locked {
            dir: dir.to_path_buf(),
            holder,
        }),
    }
}

/// Removes every entry of `dir` whose name `keep` rejects.
fn clear_folder(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<(), IndexError> {
    for entry in std::fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        let name = entry.file_name();
        if name.to_str().is_some_and(&keep) {
            continue;
        }
        let path = entry.path();
        let is_dir = entry.file_type().map_err(io_err(&path))?.is_dir();
        if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .map_err(io_err(&path))?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), IndexError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err(dir))
}

/// Windows cannot open a directory as a file to flush it; the rename is journalled by NTFS.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn sync_dir(_dir: &Path) -> Result<(), IndexError> {
    Ok(())
}

/// A fixed-length, zero-initialised array mapped from its file in the index folder. Derefs to
/// `&mut [T]`; writes go straight to the page cache of the file. Borrowing the writer keeps
/// [`IndexWriter::finish`] from running before every array is dropped (unmapped).
pub struct FileArray<'w, T: Element> {
    map: Option<MmapMut>,
    _marker: PhantomData<(&'w IndexWriter, T)>,
}

impl<T: Element> Deref for FileArray<'_, T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        // The mapping is page-aligned and exactly `len * size_of::<T>()` long, so the cast
        // cannot fail; the empty fallback is never taken.
        self.map.as_deref().and_then(from_bytes).unwrap_or_default()
    }
}

impl<T: Element> DerefMut for FileArray<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        // As in `deref`.
        self.map
            .as_deref_mut()
            .and_then(from_bytes_mut)
            .unwrap_or_default()
    }
}

impl<T: Element> std::fmt::Debug for FileArray<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileArray")
            .field("type", &T::TYPE)
            .field("len", &self.len())
            .finish()
    }
}

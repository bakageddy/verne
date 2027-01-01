//! Memory mappings of index array files (`memmap2`). The only `unsafe` of the index module.
//!
//! Mapping a file is unsafe because the memory changes, or disappears (`SIGBUS`), if the file
//! is modified or truncated by anyone while mapped. The index format rules that out for every
//! process that follows it: array files are created by one writer under the folder lock, with
//! `create_new`, and never modified after the metadata listing them is published. Outside
//! processes that rewrite index files are not defended against (see the module doc of
//! `index`).

#![allow(unsafe_code)]

use std::fs::File;
use std::io;

use memmap2::{Mmap, MmapMut};

/// Maps `file` read-only. `file` must not be empty.
pub(super) fn map_read(file: &File) -> io::Result<Mmap> {
    // SAFETY: see the module doc: a published array file is immutable. The mapping is
    // read-only, so nothing in this process can change it either.
    unsafe { Mmap::map(file) }
}

/// Maps `file` read-write and shared, so writes land in the file. `file` must not be empty.
pub(super) fn map_write(file: &File) -> io::Result<MmapMut> {
    // SAFETY: `file` was just created with `create_new` by the writer that holds the folder
    // lock, so no other process of ours opens it until the metadata is published, which
    // happens after this mapping is dropped (the borrow of the writer enforces it).
    unsafe { MmapMut::map_mut(file) }
}

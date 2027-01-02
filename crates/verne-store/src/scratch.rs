//! Scratch arrays of a stage, in RAM or in files of the index folder.
//!
//! A stage's temporary arrays can be larger than the RAM it should use. A [`Scratch`] decides
//! where they go: in RAM as a [`HugePageArray`](crate::HugePageArray), or mapped from a
//! scratch file of the index folder being written (see
//! [`IndexWriter::scratch_array`](crate::index::IndexWriter::scratch_array)), whose pages the
//! system can write back and drop under memory pressure. Either way the stage sees a
//! [`Column`]; the file is removed when the column is dropped.
//!
//! Without an index writer (in-memory builds, wasm32) every scratch array is in RAM.

use std::marker::PhantomData;

use crate::{Backing, Column, Element, Placement, StoreError};

/// Where a stage's scratch arrays live: in RAM, or in files of the index folder being written.
#[derive(Clone, Copy)]
pub struct Scratch<'w> {
    #[cfg(not(target_family = "wasm"))]
    writer: Option<&'w crate::index::IndexWriter>,
    _w: PhantomData<&'w ()>,
}

impl std::fmt::Debug for Scratch<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("Scratch");
        #[cfg(not(target_family = "wasm"))]
        d.field("writer", &self.writer.map(crate::index::IndexWriter::dir));
        d.finish_non_exhaustive()
    }
}

impl Default for Scratch<'_> {
    fn default() -> Self {
        Self::ram()
    }
}

impl Scratch<'static> {
    /// Every scratch array in RAM (as a constant).
    pub const RAM: Self = Self {
        #[cfg(not(target_family = "wasm"))]
        writer: None,
        _w: PhantomData,
    };
}

// `&self` like `Outputs`, whose methods the stages call the same way, though a `Scratch` is
// one pointer.
#[allow(clippy::trivially_copy_pass_by_ref)]
impl<'w> Scratch<'w> {
    /// Every scratch array in RAM.
    pub fn ram() -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            writer: None,
            _w: PhantomData,
        }
    }

    /// Every scratch array in a file of `writer`'s index folder.
    #[cfg(not(target_family = "wasm"))]
    pub fn files(writer: &'w crate::index::IndexWriter) -> Self {
        Self {
            writer: Some(writer),
            _w: PhantomData,
        }
    }

    /// Where scratch arrays are allocated.
    // In the browser there is no index, so these stay the same shape without using it.
    #[cfg_attr(target_family = "wasm", expect(clippy::unused_self))]
    pub fn placement(&self) -> Placement {
        #[cfg(not(target_family = "wasm"))]
        if self.writer.is_some() {
            return Placement::File;
        }
        Placement::Ram
    }

    /// A zeroed scratch array of `len` elements. `name` names its file when it is placed in
    /// one; `backing` applies when it is in RAM.
    // In the browser there is no index, so these stay the same shape without using it.
    #[cfg_attr(
        target_family = "wasm",
        expect(clippy::unused_self, clippy::unnecessary_wraps)
    )]
    pub fn array<T: Element>(
        &self,
        name: &str,
        len: usize,
        backing: Backing,
    ) -> Result<Column<'w, T>, StoreError> {
        #[cfg(not(target_family = "wasm"))]
        if let Some(w) = self.writer {
            let f = w
                .scratch_array::<T>(name, len as u64)
                .map_err(|e| StoreError::Index(Box::new(e)))?;
            return Ok(Column::file(f));
        }
        let _ = name;
        Ok(Column::zeroed(len, backing))
    }
}

//! Output arrays of a stage, in RAM or straight in an index file.
//!
//! A stage that produces arrays for the index asks an [`Outputs`] for each one by name. The
//! outputs decide, per name, whether the array is a [`HugePageArray`] (written to the index
//! later with [`Outputs::save`]) or a [`FileArray`](crate::index::FileArray) mapped from its
//! file in the index folder (written in place, nothing to save). Either way the stage sees a
//! [`Column`], which derefs to a slice; the kernels do not know the difference.
//!
//! Without an index writer (in-memory builds, wasm32) every column is in RAM.

use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

use crate::{Backing, Element, HugePageArray, Scratch, StoreError};

/// Where an output array lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Placement {
    /// A [`HugePageArray`], saved to the index after it is complete.
    #[default]
    Ram,
    /// Mapped from its index file and written in place.
    File,
}

/// An output or scratch array: in RAM or mapped from a file. Derefs to `[T]`.
#[derive(Debug)]
pub struct Column<'w, T: Element> {
    inner: Inner<'w, T>,
}

#[derive(Debug)]
enum Inner<'w, T: Element> {
    Ram(HugePageArray<T>, PhantomData<&'w ()>),
    #[cfg(not(target_family = "wasm"))]
    File(crate::index::FileArray<'w, T>),
}

// The whole block is native only: in the browser it would be empty, and its `'w` unused.
#[cfg(not(target_family = "wasm"))]
impl<'w, T: Element> Column<'w, T> {
    /// A column mapped from a file (an index array or a scratch array).
    pub(crate) fn file(f: crate::index::FileArray<'w, T>) -> Self {
        Self {
            inner: Inner::File(f),
        }
    }
}

impl<T: Element> Column<'_, T> {
    /// A column in RAM.
    pub fn ram(a: HugePageArray<T>) -> Self {
        Self {
            inner: Inner::Ram(a, PhantomData),
        }
    }

    /// A zeroed column of `len` elements in RAM.
    pub fn zeroed(len: usize, backing: Backing) -> Self {
        Self::ram(HugePageArray::with_backing(len, backing))
    }

    /// Where the column lives.
    pub fn placement(&self) -> Placement {
        match &self.inner {
            Inner::Ram(..) => Placement::Ram,
            #[cfg(not(target_family = "wasm"))]
            Inner::File(_) => Placement::File,
        }
    }

    /// Shortens the column to `len` elements (no effect if it is not longer). Nothing is
    /// copied; a file column's file is cut when the column is dropped.
    pub fn truncate(&mut self, len: usize) {
        match &mut self.inner {
            Inner::Ram(a, _) => a.truncate(len),
            #[cfg(not(target_family = "wasm"))]
            Inner::File(f) => f.truncate(len),
        }
    }
}

impl<T: Element> Deref for Column<'_, T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        match &self.inner {
            Inner::Ram(a, _) => a,
            #[cfg(not(target_family = "wasm"))]
            Inner::File(f) => f,
        }
    }
}

impl<T: Element> DerefMut for Column<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match &mut self.inner {
            Inner::Ram(a, _) => a,
            #[cfg(not(target_family = "wasm"))]
            Inner::File(f) => f,
        }
    }
}

impl<T: Element> AsRef<[T]> for Column<'_, T> {
    #[inline]
    fn as_ref(&self) -> &[T] {
        self
    }
}

/// Allocates a stage's output arrays by name (see the module doc).
#[derive(Clone, Copy)]
pub struct Outputs<'w> {
    #[cfg(not(target_family = "wasm"))]
    writer: Option<&'w crate::index::IndexWriter>,
    /// Placement by array name; `None` puts everything in RAM.
    policy: Option<&'w (dyn Fn(&str) -> Placement + Sync)>,
    /// Where the stage's scratch arrays go. It travels with the outputs so that the stages,
    /// which already take an `Outputs`, need no other argument for it.
    scratch: Scratch<'w>,
    _w: PhantomData<&'w ()>,
}

impl std::fmt::Debug for Outputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("Outputs");
        #[cfg(not(target_family = "wasm"))]
        d.field("writer", &self.writer.map(crate::index::IndexWriter::dir));
        d.finish_non_exhaustive()
    }
}

impl Default for Outputs<'_> {
    fn default() -> Self {
        Self::ram()
    }
}

impl Outputs<'static> {
    /// Every array in RAM, nothing written anywhere (as a constant).
    pub const RAM: Self = Self {
        #[cfg(not(target_family = "wasm"))]
        writer: None,
        policy: None,
        scratch: Scratch::RAM,
        _w: PhantomData,
    };
}

impl<'w> Outputs<'w> {
    /// Every array in RAM, nothing written anywhere.
    pub fn ram() -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            writer: None,
            policy: None,
            scratch: Scratch::ram(),
            _w: PhantomData,
        }
    }

    /// Arrays for `writer`'s index, placed by `policy` (array name → placement). Scratch
    /// arrays stay in RAM unless [`with_scratch`](Self::with_scratch) says otherwise.
    #[cfg(not(target_family = "wasm"))]
    pub fn to_index(
        writer: &'w crate::index::IndexWriter,
        policy: &'w (dyn Fn(&str) -> Placement + Sync),
    ) -> Self {
        Self {
            writer: Some(writer),
            policy: Some(policy),
            scratch: Scratch::ram(),
            _w: PhantomData,
        }
    }

    /// The same outputs with scratch arrays placed by `placement`: [`Placement::File`] puts
    /// them in scratch files of the writer's index folder. Without a writer (and in the
    /// browser) there is no folder, so they stay in RAM.
    #[must_use]
    pub fn with_scratch(mut self, placement: Placement) -> Self {
        self.scratch = Scratch::ram();
        #[cfg(not(target_family = "wasm"))]
        if placement == Placement::File
            && let Some(w) = self.writer
        {
            self.scratch = Scratch::files(w);
        }
        let _ = placement;
        self
    }

    /// Where the stage's scratch arrays are allocated.
    pub fn scratch(&self) -> Scratch<'w> {
        self.scratch
    }

    /// Whether arrays go to an index at all.
    // In the browser there is no index, so these stay the same shape without using it.
    #[cfg_attr(target_family = "wasm", expect(clippy::unused_self))]
    pub fn has_index(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        return self.writer.is_some();
        #[cfg(target_family = "wasm")]
        false
    }

    /// Where the array `name` will be allocated.
    pub fn placement(&self, name: &str) -> Placement {
        match self.policy {
            Some(p) if self.has_index() => p(name),
            _ => Placement::Ram,
        }
    }

    /// A zeroed array of `len` elements for the output `name`. `backing` applies when it is
    /// placed in RAM.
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
        if let Some(w) = self.writer
            && self.placement(name) == Placement::File
        {
            let f = w
                .array::<T>(name, len as u64)
                .map_err(|e| StoreError::Index(Box::new(e)))?;
            return Ok(Column::file(f));
        }
        let _ = name;
        Ok(Column::zeroed(len, backing))
    }

    /// Writes a complete output to the index: a RAM column is written to its file, a file
    /// column is already there. Without an index this does nothing. Call it once per column,
    /// with the name it was allocated under.
    pub fn save<T: Element>(&self, name: &str, column: &Column<'_, T>) -> Result<(), StoreError> {
        self.save_slice(name, column, column.placement())
    }

    /// Writes an array that is not a column (computed in RAM by other means) to the index.
    // In the browser there is no index, so these stay the same shape without using it.
    #[cfg_attr(
        target_family = "wasm",
        expect(clippy::unused_self, clippy::unnecessary_wraps)
    )]
    pub fn save_slice<T: Element>(
        &self,
        name: &str,
        data: &[T],
        placement: Placement,
    ) -> Result<(), StoreError> {
        #[cfg(not(target_family = "wasm"))]
        if let Some(w) = self.writer
            && placement == Placement::Ram
        {
            return w
                .write_array(name, data)
                .map_err(|e| StoreError::Index(Box::new(e)));
        }
        let _ = (name, data, placement);
        Ok(())
    }
}

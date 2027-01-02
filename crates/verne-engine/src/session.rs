//! [`Session`]: an opened index and the dump it describes, owned together, handing out what the
//! queries borrow.
//!
//! The owner is either an on-disk index opened for reading ([`StoredIndex`], native builds), whose
//! arrays stay in their mappings, or an index built in memory ([`HeapIndex`] with the dump's
//! [`Scan`]), the browser build's only kind. Queries see neither: they get a [`Query`], the
//! borrowed views of one call.
//!
//! # Cost
//!
//! [`Session::with`] builds the views of one query each time: the index view (a few dozen
//! slice and length checks, no array is read or copied; the stored index maps each array on its
//! first use and decodes its small tables once), the engine view when the full stage is there,
//! and a [`DumpReader`] over a locator taken from the session's pool, so what one query learned
//! about where objects are in the dump serves the next. Microseconds: cheap enough to do per
//! page of a table.
//!
//! # Memory
//!
//! Besides the owner, a session keeps at most [`LOCATOR_POOL`] [`ObjectLocator`]s (each grows by
//! 8 bytes per 64 objects it walked past, so at most an eighth of a byte per object of the dump)
//! and the thread names, read once.

use std::sync::{Arc, Mutex, OnceLock};

use verne_index::{HeapIndex, HeapView as IndexView, ObjectLocator, Scan};
use verne_store::DumpSource;

#[cfg(not(target_family = "wasm"))]
use verne_index::disk::StoredIndex;

use crate::inspect::thread_name;
use crate::objects::{DumpReader, Objects, QueryError};
use crate::report::ThreadNames;
use crate::view::{HeapView, Stacks};

/// Locators kept between queries (one per thread that queries at once; more are dropped).
pub const LOCATOR_POOL: usize = 8;

/// What owns the index arrays.
enum Owner {
    #[cfg(not(target_family = "wasm"))]
    Stored(Box<StoredIndex>),
    Memory(Box<(HeapIndex, Scan)>),
}

/// An opened index and its dump. `Sync`: any number of threads may query at once, each through
/// its own [`Query`].
pub struct Session {
    owner: Owner,
    src: Arc<dyn DumpSource>,
    locators: Mutex<Vec<ObjectLocator>>,
    names: OnceLock<ThreadNames>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.owner {
            #[cfg(not(target_family = "wasm"))]
            Owner::Stored(_) => "stored",
            Owner::Memory(_) => "memory",
        };
        f.debug_struct("Session")
            .field("owner", &kind)
            .field("full", &self.has_full())
            .finish_non_exhaustive()
    }
}

/// The borrowed views of one query: the index, the engine's view when the index has the full
/// stage, the dump's objects (through a reader of its own: not `Sync`, one per thread), and the
/// stack metadata.
pub struct Query<'v, 's> {
    pub index: &'v IndexView<'s>,
    /// With the full stage.
    pub heap: Option<HeapView<'s>>,
    pub objects: Objects<'v, 's>,
    pub stacks: Stacks<'v>,
}

impl std::fmt::Debug for Query<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Query")
            .field("objects", &self.index.objects)
            .field("full", &self.heap.is_some())
            .finish_non_exhaustive()
    }
}

impl<'s> Query<'_, 's> {
    /// The engine's view, or [`QueryError::NoFullStage`].
    pub fn heap(&self) -> Result<&HeapView<'s>, QueryError> {
        self.heap.as_ref().ok_or(QueryError::NoFullStage)
    }
}

impl Session {
    /// A session over an opened index folder; `src` is the dump it was built from. Checks that
    /// the index's views can be built.
    #[cfg(not(target_family = "wasm"))]
    pub fn stored(index: StoredIndex, src: Arc<dyn DumpSource>) -> Result<Self, QueryError> {
        Self::new(Owner::Stored(Box::new(index)), src)
    }

    /// A session over an index built in memory from `src` and its `scan`.
    pub fn in_memory(
        index: HeapIndex,
        scan: Scan,
        src: Arc<dyn DumpSource>,
    ) -> Result<Self, QueryError> {
        Self::new(Owner::Memory(Box::new((index, scan))), src)
    }

    fn new(owner: Owner, src: Arc<dyn DumpSource>) -> Result<Self, QueryError> {
        let s = Self {
            owner,
            src,
            locators: Mutex::new(Vec::new()),
            names: OnceLock::new(),
        };
        s.check()?;
        Ok(s)
    }

    fn check(&self) -> Result<(), QueryError> {
        let v = self.index()?;
        if v.full.is_some() {
            HeapView::from_view(&v)?;
        }
        Ok(())
    }

    /// Whether the index has the full stage (dominators, retained sizes, inbound references).
    pub fn has_full(&self) -> bool {
        match &self.owner {
            #[cfg(not(target_family = "wasm"))]
            Owner::Stored(i) => i.stage() >= verne_store::index::Stage::Full,
            Owner::Memory(_) => true,
        }
    }

    /// The dump.
    pub fn source(&self) -> &dyn DumpSource {
        &*self.src
    }

    /// The dump, shared (for a session over a later stage of the same index).
    pub fn source_arc(&self) -> Arc<dyn DumpSource> {
        self.src.clone()
    }

    /// The index folder, when the session is over one.
    #[cfg(not(target_family = "wasm"))]
    pub fn stored_index(&self) -> Option<&StoredIndex> {
        match &self.owner {
            Owner::Stored(i) => Some(i),
            Owner::Memory(_) => None,
        }
    }

    /// The in-memory index and the scan it was built from, when the session is over them.
    // In the browser only the in-memory index exists, which is always there.
    #[cfg_attr(target_family = "wasm", expect(clippy::unnecessary_wraps))]
    pub fn memory_index(&self) -> Option<(&HeapIndex, &Scan)> {
        match &self.owner {
            #[cfg(not(target_family = "wasm"))]
            Owner::Stored(_) => None,
            Owner::Memory(m) => Some((&m.0, &m.1)),
        }
    }

    /// The index view (see the module documentation for its cost).
    pub fn index(&self) -> Result<IndexView<'_>, QueryError> {
        Ok(match &self.owner {
            #[cfg(not(target_family = "wasm"))]
            Owner::Stored(i) => i.view()?,
            Owner::Memory(m) => m.0.view(&m.1.strings)?,
        })
    }

    /// The dump's stack metadata (frames, traces), borrowing `index`'s strings.
    // In the browser only the in-memory index exists, which cannot fail here.
    #[cfg_attr(target_family = "wasm", expect(clippy::unnecessary_wraps))]
    pub fn stacks<'v>(&'v self, index: &'v IndexView<'_>) -> Result<Stacks<'v>, QueryError> {
        Ok(match &self.owner {
            #[cfg(not(target_family = "wasm"))]
            Owner::Stored(i) => Stacks::from_tables(&index.strings, i.tables()?),
            Owner::Memory(m) => {
                let _ = index;
                Stacks::from_scan(&m.1)
            }
        })
    }

    /// Runs `f` over the views of one query (see the module documentation for their cost).
    pub fn with<R>(&self, f: impl FnOnce(&Query<'_, '_>) -> R) -> Result<R, QueryError> {
        self.with_in(f)
    }

    /// Runs `f` over the views of one query on this session and one on `other` at once, with
    /// the same lifetime: what the queries over two dumps (a comparison) need.
    pub fn with_pair<'a, R>(
        &'a self,
        other: &'a Session,
        f: impl FnOnce(&Query<'_, 'a>, &Query<'_, 'a>) -> R,
    ) -> Result<R, QueryError> {
        self.with_in(|a| other.with_in(|b| f(a, b)))?
    }

    fn with_in<'a, R>(&'a self, f: impl FnOnce(&Query<'_, 'a>) -> R) -> Result<R, QueryError> {
        let index = self.index()?;
        let heap = match index.full {
            Some(_) => Some(HeapView::from_view(&index)?),
            None => None,
        };
        let stacks = self.stacks(&index)?;
        let locator = self
            .locators
            .lock()
            .ok()
            .and_then(|mut p| p.pop())
            .unwrap_or_default();
        let reader = DumpReader::with_locator(&index, &*self.src, locator);
        let r = {
            let q = Query {
                index: &index,
                heap,
                objects: Objects::new(&index, &reader),
                stacks,
            };
            f(&q)
        };
        if let Ok(mut p) = self.locators.lock()
            && p.len() < LOCATOR_POOL
        {
            p.push(reader.into_locator());
        }
        Ok(r)
    }

    /// The names of the dump's thread objects, read from the dump on the first call.
    pub fn thread_names(&self) -> Result<&ThreadNames, QueryError> {
        if let Some(n) = self.names.get() {
            return Ok(n);
        }
        let names = self.with(|q| {
            let mut threads: Vec<u32> = q
                .index
                .roots
                .entries
                .iter()
                .filter(|r| r.kind == verne_hprof::GcRootKind::ThreadObject)
                .map(|r| r.object)
                .collect();
            threads.sort_unstable();
            threads.dedup();
            ThreadNames::resolve(&threads, |t| thread_name(&q.objects, t))
        })??;
        // Another thread may have read them meanwhile; either copy is the same.
        Ok(self.names.get_or_init(|| names))
    }
}

//! The borrowed input of every analysis: slices and references into an index, whoever owns it
//! (a [`HeapIndex`] in memory today, a memory-mapped index later).

use std::fmt;

use verne_graph::{Csr, NONE, VIRTUAL_ROOT};
use verne_hprof::{LoadClass, StackFrame};
use verne_index::{
    ClassTable, GcRootEntry, HeapIndex, SHALLOW_OVERFLOW, Scan, StackTraces, StringTable,
    ThreadLocal,
};
use verne_store::Storage;

use crate::EngineError;

/// The dump's `UTF8` records by id: an owned table from a scan or one borrowed from a stored
/// index.
pub trait Strings: fmt::Debug + Sync {
    /// The raw (modified UTF-8) bytes of string `id`.
    fn get(&self, id: u64) -> Option<&[u8]>;
}

impl<S: Storage> Strings for StringTable<S> {
    fn get(&self, id: u64) -> Option<&[u8]> {
        StringTable::get(self, id)
    }
}

/// What the analyses need to know about classes. Class index = id of the class object.
pub trait ClassLookup: fmt::Debug + Sync {
    /// Number of classes (class objects are ids `0..len`).
    fn count(&self) -> u32;
    /// Display name (`java.lang.String`, `int[]`).
    fn name(&self, class: u32) -> Option<&str>;
    /// Superclass index.
    fn superclass(&self, class: u32) -> Option<u32>;
    /// Position of the class loader in the class object's outbound list.
    fn loader_edge(&self, class: u32) -> Option<usize>;
    /// Index of `java.lang.ClassLoader`, if the dump has it.
    fn class_loader_class(&self) -> Option<u32>;
}

impl ClassLookup for ClassTable {
    fn count(&self) -> u32 {
        u32::try_from(self.classes.len()).unwrap_or(u32::MAX)
    }

    fn name(&self, class: u32) -> Option<&str> {
        self.get(class).map(|c| c.name.as_str())
    }

    fn superclass(&self, class: u32) -> Option<u32> {
        self.get(class).and_then(|c| c.super_index)
    }

    fn loader_edge(&self, class: u32) -> Option<usize> {
        // Class object edges (verne-index pass 2): `java.lang.Class`, the superclass if it
        // resolved, the loader (always), then statics.
        let c = self.get(class)?;
        Some(1 + usize::from(c.super_address != 0 && c.super_index.is_some()))
    }

    fn class_loader_class(&self) -> Option<u32> {
        Some(self.java_lang_class_loader)
    }
}

/// The dominator tree, both graphs, sizes, classes and roots, borrowed. Arrays are indexed by
/// object id unless stated; the conventions are those of [`HeapIndex`].
#[derive(Clone, Copy)]
pub struct HeapView<'a> {
    /// Outbound references; the first edge of every object is its class.
    pub outbound: Csr<'a>,
    /// Inbound references, reachable sources only.
    pub inbound: Csr<'a>,
    /// Shallow bytes ([`SHALLOW_OVERFLOW`] means "look in `shallow_overflow`").
    pub shallow: &'a [u32],
    /// `(id, bytes)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: &'a [(u32, u64)],
    /// Immediate dominator: an id, [`VIRTUAL_ROOT`] or [`NONE`] (unreachable).
    pub idom: &'a [u32],
    pub retained: &'a [u64],
    /// Objects retained, itself included.
    pub subtree: &'a [u32],
    /// Position in dominator-tree preorder (children by retained size descending).
    pub dom_pos: &'a [u32],
    /// Per position: object id (one entry per reachable object).
    pub dom_order: &'a [u32],
    pub classes: &'a dyn ClassLookup,
    /// Objects the virtual root points at.
    pub roots: &'a [GcRootEntry],
    /// Root records attributed to their thread (edges from the thread object).
    pub thread_locals: &'a [ThreadLocal],
    pub reachable_bytes: u64,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
}

impl fmt::Debug for HeapView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeapView")
            .field("objects", &self.objects())
            .field("reachable", &self.reachable())
            .field("classes", &self.classes.count())
            .finish_non_exhaustive()
    }
}

impl<'a> HeapView<'a> {
    /// A view of an in-memory index.
    pub fn from_index(hi: &'a HeapIndex) -> Result<Self, EngineError> {
        Self {
            outbound: hi.outbound.csr()?,
            inbound: hi.inbound.csr()?,
            shallow: &hi.shallow,
            shallow_overflow: &hi.shallow_overflow,
            idom: &hi.idom,
            retained: &hi.retained,
            subtree: &hi.subtree,
            dom_pos: &hi.dom_pos,
            dom_order: &hi.dom_order,
            classes: &hi.classes,
            roots: &hi.roots.entries,
            thread_locals: &hi.roots.thread_locals,
            reachable_bytes: hi.reachable_bytes,
            unreachable_objects: hi.unreachable_objects,
            unreachable_bytes: hi.unreachable_bytes,
        }
        .checked()
    }

    /// A view of any index with the full stage, through its borrowed view: an in-memory
    /// [`HeapIndex`] (`HeapIndex::view`) or an opened on-disk index (`StoredIndex::view`),
    /// whose arrays stay in their mappings.
    pub fn from_view(v: &verne_index::HeapView<'a>) -> Result<Self, EngineError> {
        let full = v.full.as_ref().ok_or(EngineError::NoFullStage)?;
        Self {
            outbound: v.outbound,
            inbound: full.inbound,
            shallow: v.shallow,
            shallow_overflow: v.shallow_overflow,
            idom: full.idom,
            retained: full.retained,
            subtree: full.subtree,
            dom_pos: full.dom_pos,
            dom_order: full.dom_order,
            classes: v.classes,
            roots: &v.roots.entries,
            thread_locals: &v.roots.thread_locals,
            reachable_bytes: full.reachable_bytes,
            unreachable_objects: full.unreachable_objects,
            unreachable_bytes: full.unreachable_bytes,
        }
        .checked()
    }

    /// Checks that the arrays agree in length, so the analyses can index them.
    pub fn checked(self) -> Result<Self, EngineError> {
        let n = self.shallow.len();
        let check = |what: &'static str, got: usize, expected: usize| {
            if got == expected {
                Ok(())
            } else {
                Err(EngineError::Length {
                    what,
                    expected: expected as u64,
                    got: got as u64,
                })
            }
        };
        check("outbound nodes", self.outbound.num_nodes(), n)?;
        check("inbound nodes", self.inbound.num_nodes(), n)?;
        check("idom", self.idom.len(), n)?;
        check("retained", self.retained.len(), n)?;
        check("subtree", self.subtree.len(), n)?;
        check("dom_pos", self.dom_pos.len(), n)?;
        if self.dom_order.len() > n {
            return Err(EngineError::Length {
                what: "dom_order",
                expected: n as u64,
                got: self.dom_order.len() as u64,
            });
        }
        if (self.classes.count() as usize) > n {
            return Err(EngineError::Length {
                what: "classes",
                expected: n as u64,
                got: u64::from(self.classes.count()),
            });
        }
        Ok(self)
    }

    /// Object ids (reachable or not).
    pub fn objects(&self) -> u32 {
        u32::try_from(self.shallow.len()).unwrap_or(u32::MAX)
    }

    /// Reachable objects.
    pub fn reachable(&self) -> u32 {
        u32::try_from(self.dom_order.len()).unwrap_or(u32::MAX)
    }

    pub fn shallow_of(&self, id: u32) -> u64 {
        let Some(&s) = self.shallow.get(id as usize) else {
            return 0;
        };
        if s != SHALLOW_OVERFLOW {
            return u64::from(s);
        }
        self.shallow_overflow
            .binary_search_by_key(&id, |e| e.0)
            .ok()
            .and_then(|i| self.shallow_overflow.get(i))
            .map_or(u64::from(s), |e| e.1)
    }

    pub fn retained_of(&self, id: u32) -> u64 {
        self.retained.get(id as usize).copied().unwrap_or(0)
    }

    pub fn subtree_of(&self, id: u32) -> u32 {
        self.subtree.get(id as usize).copied().unwrap_or(0)
    }

    /// Immediate dominator ([`VIRTUAL_ROOT`] for top-level objects, [`NONE`] if unreachable).
    pub fn idom_of(&self, id: u32) -> u32 {
        self.idom.get(id as usize).copied().unwrap_or(NONE)
    }

    pub fn is_top_level(&self, id: u32) -> bool {
        self.idom_of(id) == VIRTUAL_ROOT
    }

    /// Class index of `id` (its first outbound edge).
    pub fn class_of(&self, id: u32) -> Option<u32> {
        if id as usize >= self.outbound.num_nodes() {
            return None;
        }
        self.outbound.targets_of(id).first().copied()
    }

    /// Whether `id` is a class object.
    pub fn is_class(&self, id: u32) -> bool {
        id < self.classes.count()
    }

    /// The class loader of class object `class`.
    pub fn loader_of(&self, class: u32) -> Option<u32> {
        if !self.is_class(class) {
            return None;
        }
        let i = self.classes.loader_edge(class)?;
        self.outbound.targets_of(class).get(i).copied()
    }

    /// The objects `id` retains (itself first), in dominator-tree preorder.
    pub fn retained_set(&self, id: u32) -> &'a [u32] {
        let (Some(&pos), Some(&n)) = (self.dom_pos.get(id as usize), self.subtree.get(id as usize))
        else {
            return &[];
        };
        if pos == NONE {
            return &[];
        }
        self.dom_order
            .get(pos as usize..pos as usize + n as usize)
            .unwrap_or_default()
    }

    /// The immediate children of `id` in the dominator tree, largest retained size first.
    pub fn children(&self, id: u32) -> Children<'a> {
        let set = self.retained_set(id);
        Children {
            rest: set.get(1..).unwrap_or_default(),
            subtree: self.subtree,
        }
    }

    /// The objects dominated only by the virtual root, largest retained size first.
    pub fn top_level(&self) -> Children<'a> {
        Children {
            rest: self.dom_order,
            subtree: self.subtree,
        }
    }
}

/// Iterator over the children of a dominator-tree node (see [`HeapView::children`]).
#[derive(Debug, Clone)]
pub struct Children<'a> {
    rest: &'a [u32],
    subtree: &'a [u32],
}

impl Iterator for Children<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let (&v, _) = self.rest.split_first()?;
        let n = self.subtree.get(v as usize).copied().unwrap_or(1).max(1);
        self.rest = self.rest.get(n as usize..).unwrap_or_default();
        Some(v)
    }
}

/// The dump's stack metadata, borrowed: what turns a thread's frame numbers into methods.
#[derive(Debug, Clone, Copy)]
pub struct Stacks<'a> {
    pub strings: &'a dyn Strings,
    pub frames: &'a [StackFrame],
    pub traces: &'a StackTraces,
    pub load_classes: &'a [LoadClass],
}

impl<'a> Stacks<'a> {
    /// The metadata of an opened index: its string table and its graph-stage tables.
    #[cfg(not(target_family = "wasm"))]
    pub fn from_tables(strings: &'a dyn Strings, tables: &'a verne_index::disk::Tables) -> Self {
        Self {
            strings,
            frames: &tables.frames,
            traces: &tables.traces,
            load_classes: &tables.load_classes,
        }
    }

    pub fn from_scan(scan: &'a Scan) -> Self {
        Self {
            strings: &scan.strings,
            frames: &scan.frames,
            traces: &scan.traces,
            load_classes: &scan.classes,
        }
    }
}

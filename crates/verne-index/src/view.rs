//! [`HeapView`]: read access to an index whose arrays are all borrowed, from an in-memory
//! [`HeapIndex`] or [`GraphStage`], or from the mappings of an index folder. Every query is
//! written once, here (and in `object`), over this view.

use verne_graph::{Csr, NONE};
use verne_store::Borrowed;

use crate::address::AddressIndex;
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::index::{
    GraphStage, HeapIndex, UnreachableClass, adjacency, retained_set, shallow_size,
};
use crate::pass1::HeapLayout;
use crate::pass2::ClassHistogram;
use crate::roots::Roots;
use crate::scan::StringTable;
use crate::walk::Unit;

/// The graph stage of an index, borrowed. Arrays are indexed by object id unless stated.
#[derive(Debug, Clone)]
pub struct HeapView<'a> {
    /// Object ids: every object of the dump, reachable or not, plus the synthetic loader.
    pub objects: u32,
    /// Outbound references in field order; the first edge of every object is its class.
    pub outbound: Csr<'a>,
    /// Shallow size in bytes ([`crate::SHALLOW_OVERFLOW`] → `shallow_overflow`).
    pub shallow: &'a [u32],
    /// `(id, size)` of objects of 4 GiB or more, ascending ids.
    pub shallow_overflow: &'a [(u32, u64)],
    pub address_index: AddressIndex<Borrowed<'a>>,
    /// The dump's `UTF8` records (field and class names).
    pub strings: StringTable<Borrowed<'a>>,
    pub classes: &'a ClassTable,
    pub roots: &'a Roots,
    /// Objects and shallow bytes per class over all objects, unreachable ones included.
    pub histogram: ClassHistogram<Borrowed<'a>>,
    pub layout: &'a HeapLayout,
    /// The units of the heap bodies and their object counts (to find an object in the file).
    pub units: &'a [Unit],
    pub unit_objects: &'a [u32],
    /// File offset of the sub-record of instance or array number `k * CHECKPOINT` (class
    /// objects not counted), for every `k`: where [`HeapView::locate_object`] starts.
    pub checkpoints: &'a [u64],
    /// The full stage, if the index has it.
    pub full: Option<FullView<'a>>,
}

/// The full stage of an index, borrowed. Arrays are indexed by object id unless stated.
#[derive(Debug, Clone, Copy)]
pub struct FullView<'a> {
    /// Objects reachable from the GC roots.
    pub reachable: u32,
    /// Immediate dominator: an object id, [`verne_graph::VIRTUAL_ROOT`] or [`NONE`].
    pub idom: &'a [u32],
    /// Retained bytes (0 when unreachable).
    pub retained: &'a [u64],
    /// Objects retained, itself included (0 when unreachable).
    pub subtree: &'a [u32],
    /// Position in dominator-tree preorder, [`NONE`] when unreachable.
    pub dom_pos: &'a [u32],
    /// Per position (`reachable` entries): object id.
    pub dom_order: &'a [u32],
    /// Inbound references: each list ascending by source, reachable sources only.
    pub inbound: Csr<'a>,
    /// Unreachable objects per class, most shallow bytes first.
    pub unreachable: &'a [UnreachableClass],
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    /// Shallow bytes of all reachable objects.
    pub reachable_bytes: u64,
    /// `[objects, shallow bytes]` per class over reachable objects only.
    pub reachable_histogram: &'a [[u64; 2]],
    /// Retained bytes per class.
    pub class_retained: &'a [u64],
}

impl HeapView<'_> {
    /// Shallow size of `id`.
    pub fn shallow_of(&self, id: u32) -> Option<u64> {
        shallow_size(self.shallow, self.shallow_overflow, id)
    }

    /// Class index of `id` (its first outbound edge; `java.lang.Class` for class objects).
    pub fn class_of(&self, id: u32) -> Option<u32> {
        self.outbound_of(id).first().copied()
    }

    /// Outbound references of `id`, class first.
    pub fn outbound_of(&self, id: u32) -> &[u32] {
        adjacency(self.outbound.offsets, self.outbound.targets, id)
    }

    /// Address of `id` (0 for the synthetic system class loader).
    pub fn address_of(&self, id: u32) -> Option<u64> {
        self.address_index.address(id)
    }
}

impl FullView<'_> {
    pub fn is_reachable(&self, id: u32) -> bool {
        self.dom_pos.get(id as usize).is_some_and(|&p| p != NONE)
    }

    /// The objects `id` retains (itself first), as ids in dominator-tree preorder.
    pub fn retained_set(&self, id: u32) -> &[u32] {
        retained_set(self.dom_pos, self.subtree, self.dom_order, id)
    }

    /// Objects that refer to `id` (reachable ones only), ascending.
    pub fn inbound_of(&self, id: u32) -> &[u32] {
        adjacency(self.inbound.offsets, self.inbound.targets, id)
    }
}

impl HeapIndex {
    /// The index as a borrowed view; `strings` is the dump's string table (from its scan).
    pub fn view<'a>(&'a self, strings: &'a StringTable) -> Result<HeapView<'a>, IndexError> {
        Ok(HeapView {
            objects: self.objects,
            outbound: self.outbound.csr()?,
            shallow: &self.shallow,
            shallow_overflow: &self.shallow_overflow,
            address_index: self.address_index.view(),
            strings: strings.view(),
            classes: &self.classes,
            roots: &self.roots,
            histogram: self.histogram.view(),
            layout: &self.layout,
            units: &self.units,
            unit_objects: &self.unit_objects,
            checkpoints: &self.checkpoints,
            full: Some(FullView {
                reachable: self.reachable,
                idom: &self.idom,
                retained: &self.retained,
                subtree: &self.subtree,
                dom_pos: &self.dom_pos,
                dom_order: &self.dom_order,
                inbound: self.inbound.csr()?,
                unreachable: &self.unreachable,
                unreachable_objects: self.unreachable_objects,
                unreachable_bytes: self.unreachable_bytes,
                reachable_bytes: self.reachable_bytes,
                reachable_histogram: &self.reachable_histogram,
                class_retained: &self.class_retained,
            }),
        })
    }
}

impl GraphStage<'_> {
    /// The stage as a borrowed view (no full stage); `strings` is the dump's string table.
    pub fn view<'a>(&'a self, strings: &'a StringTable) -> Result<HeapView<'a>, IndexError> {
        Ok(HeapView {
            objects: self.objects,
            outbound: self.outbound.csr()?,
            shallow: &self.shallow,
            shallow_overflow: &self.shallow_overflow,
            address_index: self.address_index.view(),
            strings: strings.view(),
            classes: &self.classes,
            roots: &self.roots,
            histogram: self.histogram.view(),
            layout: &self.layout,
            units: &self.units,
            unit_objects: &self.unit_objects,
            checkpoints: &self.checkpoints,
            full: None,
        })
    }
}

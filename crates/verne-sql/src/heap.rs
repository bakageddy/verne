//! [`Heap`]: the arrays of an opened index as `'static` owners, and the per-object lookups the
//! tables compute (class, address, shallow size).
//!
//! Every large array is held as a [`Column`]: a [`bytes::Bytes`] owning a
//! [`verne_store::index::SharedArray`], that is a reference count on the index's own mapping.
//! Scans cut one Arrow buffer per batch out of it ([`Column::buffer`]), so a batch points into
//! the mapping and reports exactly its own bytes to `DataFusion`'s memory accounting.

use std::marker::PhantomData;
use std::sync::Arc;

use datafusion::arrow::buffer::{Buffer, ScalarBuffer};
use datafusion::arrow::datatypes::ArrowNativeType;
use verne_graph::{NONE, Offsets, OffsetsRef};
use verne_index::disk::{FullTables, StoredIndex, Tables};
use verne_index::{AddressIndex, SHALLOW_OVERFLOW, names};
use verne_store::index::Stage;
use verne_store::{Borrowed, Element};

use crate::error::Error;

/// One index array, owned through a reference count on its mapping.
#[derive(Debug, Clone)]
pub(crate) struct Column<T> {
    bytes: bytes::Bytes,
    _t: PhantomData<T>,
}

impl<T: Element + ArrowNativeType> Column<T> {
    fn open(index: &StoredIndex, name: &'static str) -> Result<Self, Error> {
        let shared = index.files().shared_array(name).map_err(Error::store)?;
        if shared.elements::<T>().is_none() {
            return Err(Error::BadIndex(name));
        }
        Ok(Self {
            bytes: bytes::Bytes::from_owner(shared),
            _t: PhantomData,
        })
    }

    /// The elements, borrowed from the mapping.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[T] {
        // Checked in `open`: the mapping is aligned and a whole number of elements.
        verne_store::from_bytes(&self.bytes).unwrap_or_default()
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.len() / size_of::<T>()
    }

    /// Elements `[a, b)` as an Arrow buffer of their own that points into the mapping: no copy,
    /// and a capacity of exactly `b - a` elements (a slice of one whole-column buffer would
    /// report the whole column to every consumer). Out-of-range bounds are clamped.
    pub(crate) fn buffer(&self, a: usize, b: usize) -> ScalarBuffer<T> {
        let n = self.len();
        let (a, b) = (a.min(n), b.min(n).max(a.min(n)));
        let size = size_of::<T>();
        let bytes = self.bytes.slice(a * size..b * size);
        ScalarBuffer::new(Buffer::from(bytes), 0, b - a)
    }
}

/// The graph stage's arrays.
#[derive(Debug)]
pub(crate) struct GraphColumns {
    pub(crate) out_low: Column<u32>,
    pub(crate) out_base: Column<u64>,
    pub(crate) out_targets: Column<u32>,
    pub(crate) shallow: Column<u32>,
    pub(crate) hist: Column<u64>,
}

/// The full stage's arrays.
#[derive(Debug)]
pub(crate) struct FullColumns {
    pub(crate) idom: Column<u32>,
    pub(crate) retained: Column<u64>,
    pub(crate) subtree: Column<u32>,
    pub(crate) dom_pos: Column<u32>,
    pub(crate) dom_order: Column<u32>,
    pub(crate) in_low: Column<u32>,
    pub(crate) in_base: Column<u64>,
    pub(crate) in_sources: Column<u32>,
    pub(crate) hist_reachable: Column<u64>,
    pub(crate) class_retained: Column<u64>,
}

/// An opened index, shared by every table, function and scan of a session.
pub(crate) struct Heap {
    pub(crate) index: Arc<StoredIndex>,
    /// Object ids are `0..objects`.
    pub(crate) objects: u32,
    pub(crate) graph: GraphColumns,
    pub(crate) full: Option<FullColumns>,
    /// Reachable objects (full stage), from `meta.json`.
    pub(crate) reachable: Option<u64>,
    /// Batches the scans of `objects` and `refs` tables made (tests watch queries stop).
    pub(crate) batches: std::sync::atomic::AtomicU64,
    /// Producer threads running ([`crate::stream`]; tests watch dropped queries end them).
    pub(crate) producers: std::sync::atomic::AtomicUsize,
    /// The dump, when the session was given it ([`crate::Options::dump`]).
    pub(crate) dump: Option<Arc<dyn verne_store::DumpSource>>,
}

impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heap")
            .field("index", &self.index.dir())
            .field("objects", &self.objects)
            .field("full", &self.full.is_some())
            .field("dump", &self.dump.is_some())
            .finish_non_exhaustive()
    }
}

impl Heap {
    /// Maps the arrays (nothing is read) and checks their lengths against the object count.
    pub(crate) fn open(index: Arc<StoredIndex>) -> Result<Self, Error> {
        let meta = index.meta();
        let objects = u32::try_from(meta.graph.objects).map_err(|_| Error::BadIndex("objects"))?;
        let classes = u32::try_from(meta.graph.classes).map_err(|_| Error::BadIndex("classes"))?;
        let n = objects as usize;
        let graph = GraphColumns {
            out_low: Column::open(&index, names::OUT_LOW)?,
            out_base: Column::open(&index, names::OUT_BASE)?,
            out_targets: Column::open(&index, names::OUT_TARGETS)?,
            shallow: Column::open(&index, names::SHALLOW)?,
            hist: Column::open(&index, names::HIST)?,
        };
        let check = |what: &'static str, ok: bool| {
            if ok {
                Ok(())
            } else {
                Err(Error::BadIndex(what))
            }
        };
        check("shallow sizes", graph.shallow.len() == n)?;
        check("outbound offsets", graph.out_low.len() == n + 1)?;
        check("histogram", graph.hist.len() == 2 * classes as usize)?;
        Offsets::from_parts(graph.out_low.as_slice(), graph.out_base.as_slice())
            .map_err(|_| Error::BadIndex("outbound offsets"))?;
        let full = if index.stage() >= Stage::Full {
            let f = FullColumns {
                idom: Column::open(&index, names::IDOM)?,
                retained: Column::open(&index, names::RETAINED)?,
                subtree: Column::open(&index, names::SUBTREE)?,
                dom_pos: Column::open(&index, names::DOM_POS)?,
                dom_order: Column::open(&index, names::DOM_ORDER)?,
                in_low: Column::open(&index, names::IN_LOW)?,
                in_base: Column::open(&index, names::IN_BASE)?,
                in_sources: Column::open(&index, names::IN_SOURCES)?,
                hist_reachable: Column::open(&index, names::HIST_REACHABLE)?,
                class_retained: Column::open(&index, names::CLASS_RETAINED)?,
            };
            for (what, len) in [
                ("idom", f.idom.len()),
                ("retained", f.retained.len()),
                ("subtree", f.subtree.len()),
                ("dom.pos", f.dom_pos.len()),
            ] {
                check(what, len == n)?;
            }
            check("dom.order", f.dom_order.len() <= n)?;
            check("inbound offsets", f.in_low.len() == n + 1)?;
            check("class retained", f.class_retained.len() == classes as usize)?;
            check(
                "reachable histogram",
                f.hist_reachable.len() == 2 * classes as usize,
            )?;
            Offsets::from_parts(f.in_low.as_slice(), f.in_base.as_slice())
                .map_err(|_| Error::BadIndex("inbound offsets"))?;
            Some(f)
        } else {
            None
        };
        let reachable = meta.full.as_ref().map(|f| f.reachable_objects);
        Ok(Self {
            index,
            objects,
            graph,
            full,
            reachable,
            batches: std::sync::atomic::AtomicU64::new(0),
            producers: std::sync::atomic::AtomicUsize::new(0),
            dump: None,
        })
    }

    pub(crate) fn stage(&self) -> Stage {
        if self.full.is_some() {
            Stage::Full
        } else {
            Stage::Graph
        }
    }

    /// The full stage, or the error that says what needs it.
    pub(crate) fn full(&self, what: &str) -> Result<&FullColumns, Error> {
        self.full.as_ref().ok_or_else(|| Error::NeedsFull {
            what: what.to_owned(),
        })
    }

    pub(crate) fn tables(&self) -> Result<&Tables, Error> {
        self.index.tables().map_err(Error::Index)
    }

    pub(crate) fn full_tables(&self) -> Result<Option<&FullTables>, Error> {
        self.index.full_tables().map_err(Error::Index)
    }

    pub(crate) fn address_index(&self) -> Result<AddressIndex<Borrowed<'_>>, Error> {
        self.index.address_index().map_err(Error::Index)
    }

    pub(crate) fn outbound_offsets(&self) -> OffsetsRef<'_> {
        Offsets::from_parts(
            self.graph.out_low.as_slice(),
            self.graph.out_base.as_slice(),
        )
        .unwrap_or_else(|_| empty_offsets())
    }

    pub(crate) fn inbound_offsets(&self) -> Option<OffsetsRef<'_>> {
        let f = self.full.as_ref()?;
        Offsets::from_parts(f.in_low.as_slice(), f.in_base.as_slice()).ok()
    }

    /// Outbound edges `[start(a), start(b))` as edge indexes (`a <= b <= objects`).
    pub(crate) fn out_edge_range(&self, a: u32, b: u32) -> (u64, u64) {
        let o = self.outbound_offsets();
        let n = o.num_nodes();
        (o.start((a as usize).min(n)), o.start((b as usize).min(n)))
    }

    /// Outbound references of `id` (its class first).
    pub(crate) fn outbound_of(&self, id: u32) -> &[u32] {
        let o = self.outbound_offsets();
        if id as usize >= o.num_nodes() {
            return &[];
        }
        let r = o.urange(id);
        self.graph.out_targets.as_slice().get(r).unwrap_or_default()
    }

    /// Inbound references of `id` (full stage; reachable sources only, ascending).
    pub(crate) fn inbound_of(&self, id: u32) -> &[u32] {
        let (Some(o), Some(f)) = (self.inbound_offsets(), self.full.as_ref()) else {
            return &[];
        };
        if id as usize >= o.num_nodes() {
            return &[];
        }
        f.in_sources
            .as_slice()
            .get(o.urange(id))
            .unwrap_or_default()
    }

    /// Class of `id`: its first outbound reference ([`NONE`] if it has none).
    #[inline]
    pub(crate) fn class_of(&self, id: u32) -> u32 {
        self.outbound_of(id).first().copied().unwrap_or(NONE)
    }

    /// Shallow size of `id`, resolving the overflow marker.
    pub(crate) fn shallow_of(&self, id: u32, overflow: &[(u32, u64)]) -> u64 {
        let Some(&s) = self.graph.shallow.as_slice().get(id as usize) else {
            return 0;
        };
        if s != SHALLOW_OVERFLOW {
            return u64::from(s);
        }
        overflow
            .binary_search_by_key(&id, |e| e.0)
            .ok()
            .and_then(|i| overflow.get(i))
            .map_or(u64::from(s), |e| e.1)
    }

    /// The objects `id` retains, itself first, in dominator-tree preorder: a range of
    /// positions in `dom.order` (empty if unreachable or no such object).
    pub(crate) fn retained_positions(f: &FullColumns, id: u32) -> (usize, usize) {
        let (Some(&pos), Some(&n)) = (
            f.dom_pos.as_slice().get(id as usize),
            f.subtree.as_slice().get(id as usize),
        ) else {
            return (0, 0);
        };
        if pos == NONE {
            return (0, 0);
        }
        let a = (pos as usize).min(f.dom_order.len());
        (a, (a + n as usize).min(f.dom_order.len()))
    }

    /// Objects and shallow bytes of `class` over all objects.
    pub(crate) fn class_histogram(&self, class: u32) -> [u64; 2] {
        pair(self.graph.hist.as_slice(), class)
    }

    /// Objects and shallow bytes of `class` over reachable objects (full stage).
    pub(crate) fn class_histogram_reachable(&self, class: u32) -> Option<[u64; 2]> {
        Some(pair(self.full.as_ref()?.hist_reachable.as_slice(), class))
    }
}

fn pair(h: &[u64], class: u32) -> [u64; 2] {
    let i = class as usize * 2;
    match h.get(i..i + 2) {
        Some(&[a, b]) => [a, b],
        _ => [0, 0],
    }
}

fn empty_offsets() -> OffsetsRef<'static> {
    static LOW: [u32; 1] = [0];
    static BASE: [u64; 1] = [0];
    Offsets::from_parts(&LOW[..], &BASE[..]).unwrap_or_else(|_| unreachable!())
}

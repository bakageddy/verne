//! [`StoredIndex`]: an index folder opened for reading.

use std::path::Path;
use std::sync::OnceLock;

use verne_graph::{Csr, Offsets, OffsetsRef};
use verne_store::Element;
use verne_store::index::{Index, Stage};

use super::IndexerMeta;
use super::tables::{FullTables, Tables, decode_full, decode_graph};
use crate::address::{AddressBitmapParts, AddressIndex, AddressIndexParts};
use crate::error::IndexError;
use crate::index::{GraphInput, names};
use crate::pass2::ClassHistogram;
use crate::scan::StringTable;
use crate::view::{FullView, HeapView};

use verne_store::Borrowed;

/// `[objects, shallow bytes]` of reachable objects per class, and retained bytes per class.
pub type ClassSummary<'a> = (&'a [[u64; 2]], &'a [u64]);

/// The arrays the accessors read, by position in [`ARRAYS`]: their names are looked up in the
/// metadata once, at open, so the accessors (called for every view) index a table instead of
/// comparing names.
mod at {
    pub(super) const TABLES: usize = 0;
    pub(super) const FULL_TABLES: usize = 1;
    pub(super) const OUT_LOW: usize = 2;
    pub(super) const OUT_BASE: usize = 3;
    pub(super) const OUT_TARGETS: usize = 4;
    pub(super) const SHALLOW: usize = 5;
    pub(super) const HIST: usize = 6;
    pub(super) const HIST_REACHABLE: usize = 7;
    pub(super) const CLASS_RETAINED: usize = 8;
    pub(super) const ADDR_KEYS: usize = 9;
    pub(super) const ADDR_DIR: usize = 10;
    pub(super) const ADDR_BITS: usize = 11;
    pub(super) const ADDR_RANK: usize = 12;
    pub(super) const ADDR_FILE_INDEX: usize = 13;
    pub(super) const ADDR_RANK_OF_FILE: usize = 14;
    pub(super) const CLASS_MAP_KEYS: usize = 15;
    pub(super) const CLASS_MAP_VALUES: usize = 16;
    pub(super) const CLASS_ADDR: usize = 17;
    pub(super) const STR_SPANS: usize = 18;
    pub(super) const STR_BYTES: usize = 19;
    pub(super) const STR_IDS: usize = 20;
    pub(super) const IN_LOW: usize = 21;
    pub(super) const IN_BASE: usize = 22;
    pub(super) const IN_SOURCES: usize = 23;
    pub(super) const IDOM: usize = 24;
    pub(super) const RETAINED: usize = 25;
    pub(super) const SUBTREE: usize = 26;
    pub(super) const DOM_POS: usize = 27;
    pub(super) const DOM_ORDER: usize = 28;
    pub(super) const OBJ_CHECKPOINTS: usize = 29;
}

const ARRAYS: [&str; 30] = [
    names::TABLES,
    names::FULL_TABLES,
    names::OUT_LOW,
    names::OUT_BASE,
    names::OUT_TARGETS,
    names::SHALLOW,
    names::HIST,
    names::HIST_REACHABLE,
    names::CLASS_RETAINED,
    names::ADDR_KEYS,
    names::ADDR_DIR,
    names::ADDR_BITS,
    names::ADDR_RANK,
    names::ADDR_FILE_INDEX,
    names::ADDR_RANK_OF_FILE,
    names::CLASS_MAP_KEYS,
    names::CLASS_MAP_VALUES,
    names::CLASS_ADDR,
    names::STR_SPANS,
    names::STR_BYTES,
    names::STR_IDS,
    names::IN_LOW,
    names::IN_BASE,
    names::IN_SOURCES,
    names::IDOM,
    names::RETAINED,
    names::SUBTREE,
    names::DOM_POS,
    names::DOM_ORDER,
    names::OBJ_CHECKPOINTS,
];

/// An index folder, opened for reading.
///
/// Opening reads `meta.json` and checks the size of every array file; nothing else is read or
/// mapped. Each accessor maps the arrays it needs on first use (the mappings are kept for the
/// life of the `StoredIndex`) and hands out slices borrowed from them: nothing is copied. The
/// small tables (`tables`, `full.tables`) are decoded on first use and kept. `Sync`: any
/// number of threads may query at once.
#[derive(Debug)]
pub struct StoredIndex {
    index: Index,
    meta: IndexerMeta,
    tables: OnceLock<Tables>,
    full_tables: OnceLock<FullTables>,
    /// Position in the metadata of each array of [`ARRAYS`] (`None`: not in this index).
    positions: [Option<usize>; ARRAYS.len()],
}

impl StoredIndex {
    /// Opens the index in `dir` (see [`Index::open`] for the errors).
    pub fn open(dir: &Path) -> Result<Self, IndexError> {
        let index = Index::open(dir)?;
        let meta: IndexerMeta = index.indexer()?;
        let positions = ARRAYS.map(|name| index.position(name));
        Ok(Self {
            index,
            meta,
            tables: OnceLock::new(),
            full_tables: OnceLock::new(),
            positions,
        })
    }

    pub fn dir(&self) -> &Path {
        self.index.dir()
    }

    /// The stages present.
    pub fn stage(&self) -> Stage {
        self.index.stage()
    }

    /// Counts and timings from `meta.json` (no array is read).
    pub fn meta(&self) -> &IndexerMeta {
        &self.meta
    }

    /// The underlying folder.
    pub fn files(&self) -> &Index {
        &self.index
    }

    /// The array [`ARRAYS`]`[k]`.
    fn array<T: Element>(&self, k: usize) -> Result<&[T], IndexError> {
        match self.positions.get(k).copied().flatten() {
            Some(p) => Ok(self.index.array_at::<T>(p)?),
            // Not in the index: the error of a lookup by name.
            None => Ok(self
                .index
                .array::<T>(ARRAYS.get(k).copied().unwrap_or("?"))?),
        }
    }

    /// A `u64` array of `[a, b]` pairs, viewed as pairs in place.
    fn pairs(&self, k: usize) -> Result<&[[u64; 2]], IndexError> {
        let (pairs, rest) = self.array::<u64>(k)?.as_chunks::<2>();
        if rest.is_empty() {
            Ok(pairs)
        } else {
            Err(IndexError::BadIndex(
                ARRAYS.get(k).copied().unwrap_or("pairs"),
            ))
        }
    }

    /// The graph stage's small tables, decoded on first use.
    pub fn tables(&self) -> Result<&Tables, IndexError> {
        if let Some(t) = self.tables.get() {
            return Ok(t);
        }
        let t = decode_graph(self.array::<u8>(at::TABLES)?)?;
        // Another thread may have decoded them meanwhile; either copy is the same.
        let _ = self.tables.set(t);
        self.tables.get().ok_or(IndexError::Internal("tables"))
    }

    /// The full stage's small tables, if the index has the full stage.
    pub fn full_tables(&self) -> Result<Option<&FullTables>, IndexError> {
        if self.stage() < Stage::Full {
            return Ok(None);
        }
        if let Some(t) = self.full_tables.get() {
            return Ok(Some(t));
        }
        let t = decode_full(self.array::<u8>(at::FULL_TABLES)?)?;
        let _ = self.full_tables.set(t);
        self.full_tables
            .get()
            .map(Some)
            .ok_or(IndexError::Internal("full tables"))
    }

    fn offsets(&self, low: usize, base: usize) -> Result<OffsetsRef<'_>, IndexError> {
        Ok(Offsets::from_parts(
            self.array::<u32>(low)?,
            self.array::<u64>(base)?,
        )?)
    }

    /// The outbound graph.
    pub fn outbound(&self) -> Result<Csr<'_>, IndexError> {
        let offsets = self.offsets(at::OUT_LOW, at::OUT_BASE)?;
        Ok(Csr::new(offsets, self.array::<u32>(at::OUT_TARGETS)?)?)
    }

    /// Shallow sizes.
    pub fn shallow(&self) -> Result<&[u32], IndexError> {
        self.array::<u32>(at::SHALLOW)
    }

    /// Objects and shallow bytes per class, over all objects.
    pub fn histogram(&self) -> Result<ClassHistogram<Borrowed<'_>>, IndexError> {
        Ok(ClassHistogram::from_parts(self.pairs(at::HIST)?))
    }

    /// Objects and shallow bytes per class over reachable objects, and retained bytes per
    /// class, if the index has the full stage.
    pub fn class_summary(&self) -> Result<Option<ClassSummary<'_>>, IndexError> {
        if self.stage() < Stage::Full {
            return Ok(None);
        }
        Ok(Some((
            self.pairs(at::HIST_REACHABLE)?,
            self.array::<u64>(at::CLASS_RETAINED)?,
        )))
    }

    /// The address index.
    pub fn address_index(&self) -> Result<AddressIndex<Borrowed<'_>>, IndexError> {
        let s = self.tables()?.address;
        AddressIndex::from_parts(AddressIndexParts {
            bitmap: AddressBitmapParts {
                shift: s.shift,
                keys: self.array(at::ADDR_KEYS)?,
                dir_min_key: s.dir_min_key,
                dir_table: self.array(at::ADDR_DIR)?,
                bits: self.array(at::ADDR_BITS)?,
                block_rank: self.pairs(at::ADDR_RANK)?,
                len: s.len,
            },
            file_index: self.array(at::ADDR_FILE_INDEX)?,
            rank: self.array(at::ADDR_RANK_OF_FILE)?,
            class_keys: self.array(at::CLASS_MAP_KEYS)?,
            class_values: self.array(at::CLASS_MAP_VALUES)?,
            class_zero: s.class_zero,
            class_addresses: self.array(at::CLASS_ADDR)?,
        })
    }

    /// The dump's string table.
    pub fn strings(&self) -> Result<StringTable<Borrowed<'_>>, IndexError> {
        let (spans, rest) = self.array::<u64>(at::STR_SPANS)?.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(IndexError::BadIndex("string spans"));
        }
        StringTable::from_parts(
            self.array(at::STR_BYTES)?,
            self.array(at::STR_IDS)?,
            spans,
            self.tables()?.string_duplicates,
        )
    }

    /// The full stage, borrowed, if the index has it.
    pub fn full(&self) -> Result<Option<FullView<'_>>, IndexError> {
        let (Some(t), Some((reachable_histogram, class_retained))) =
            (self.full_tables()?, self.class_summary()?)
        else {
            return Ok(None);
        };
        let inbound = Csr::new(
            self.offsets(at::IN_LOW, at::IN_BASE)?,
            self.array::<u32>(at::IN_SOURCES)?,
        )?;
        Ok(Some(FullView {
            reachable: t.reachable,
            idom: self.array(at::IDOM)?,
            retained: self.array(at::RETAINED)?,
            subtree: self.array(at::SUBTREE)?,
            dom_pos: self.array(at::DOM_POS)?,
            dom_order: self.array(at::DOM_ORDER)?,
            inbound,
            unreachable: &t.unreachable,
            unreachable_objects: t.unreachable_objects,
            unreachable_bytes: t.unreachable_bytes,
            reachable_bytes: t.reachable_bytes,
            reachable_histogram,
            class_retained,
        }))
    }

    /// The whole index, borrowed: every array of both stages is mapped (not read).
    pub fn view(&self) -> Result<HeapView<'_>, IndexError> {
        let t = self.tables()?;
        let outbound = self.outbound()?;
        let shallow = self.shallow()?;
        if outbound.num_nodes() != t.objects as usize || shallow.len() != t.objects as usize {
            return Err(IndexError::BadIndex("object count"));
        }
        Ok(HeapView {
            objects: t.objects,
            outbound,
            shallow,
            shallow_overflow: &t.shallow_overflow,
            address_index: self.address_index()?,
            strings: self.strings()?,
            classes: &t.classes,
            roots: &t.roots,
            histogram: self.histogram()?,
            layout: &t.layout,
            units: &t.units,
            unit_objects: &t.unit_objects,
            checkpoints: self.array(at::OBJ_CHECKPOINTS)?,
            full: self.full()?,
        })
    }

    /// What the full stage reads, from this index's graph stage. `root_ids` holds the GC root
    /// objects ([`crate::Roots::object_ids`] of [`Tables::roots`]). The graph is checked
    /// first (every offset in order, every target an object), since the kernels index it
    /// without checks of their own.
    pub fn graph_input<'a>(&'a self, root_ids: &'a [u32]) -> Result<GraphInput<'a>, IndexError> {
        let t = self.tables()?;
        let outbound = self.outbound()?;
        check_graph(outbound, t.objects)?;
        let shallow = self.shallow()?;
        if shallow.len() != t.objects as usize {
            return Err(IndexError::BadIndex("shallow sizes"));
        }
        if root_ids.iter().any(|&r| r >= t.objects) {
            return Err(IndexError::BadIndex("root object"));
        }
        let histogram = self.pairs(at::HIST)?;
        Ok(GraphInput {
            outbound,
            shallow,
            shallow_overflow: &t.shallow_overflow,
            roots: root_ids,
            classes: u32::try_from(t.classes.len()).map_err(|_| IndexError::TooManyObjects)?,
            histogram,
        })
    }
}

/// Checks that `g` has `objects` nodes, that every adjacency list starts where the previous
/// one ends, and that every target is a node.
fn check_graph(g: Csr<'_>, objects: u32) -> Result<(), IndexError> {
    let n = g.num_nodes();
    if n != objects as usize {
        return Err(IndexError::BadIndex("object count"));
    }
    let mut prev = 0u64;
    for i in 0..=n {
        let s = g.offsets.start(i);
        if s < prev {
            return Err(IndexError::BadIndex("outbound offsets"));
        }
        prev = s;
    }
    if prev != g.targets.len() as u64 {
        return Err(IndexError::BadIndex("outbound offsets"));
    }
    g.validate()?;
    Ok(())
}

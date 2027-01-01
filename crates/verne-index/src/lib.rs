//! Indexing pipeline: turns an HPROF dump into verne's on-disk index.
//!
//! Rules for this crate:
//! - No `unsafe`. Storage goes through `verne-store`.
//! - Parallelism is optional (`parallel` feature). Every stage must give the same result on one
//!   thread, because wasm32 runs single-threaded.
//! - Offsets, object counts and edge counts are `u64`. Object ids are `u32`.
//!
//! The front end ([`build_raw_graph`]) runs: stage 0 [`scan`] (done by the caller), unit
//! planning ([`plan_units`]), [`pass1`], the [`AddressIndex`], the [`ClassTable`], [`Roots`] and
//! [`pass2`], which yields the [`RawGraph`]. [`build_index`] runs the front end and the graph
//! kernels together and returns the [`HeapIndex`] (object ids = raw ids).

mod address;
mod cancel;
mod classes;
#[cfg(not(target_family = "wasm"))]
pub mod disk;
mod error;
mod front;
mod index;
mod limits;
mod locate;
mod object;
mod par;
mod pass1;
mod pass2;
mod perm;
mod records;
mod roots;
mod scan;
mod view;
mod walk;

#[cfg(test)]
mod tests;

pub use address::{
    AddressBitmap, AddressBitmapParts, AddressIndex, AddressIndexParts, CHUNK_SHIFT,
    ClassAddressMap,
};
pub use cancel::Cancel;
pub use classes::{ClassInfo, ClassTable, display_name, primitive_array_name};
pub use error::IndexError;
pub use front::{FrontEnd, FrontOptions, StageTimes, build_raw_graph, build_raw_graph_to};
pub use index::{
    FullStage, Graph, GraphInput, GraphStage, HeapIndex, IndexOptions, StageTime, UnreachableClass,
    build_full_stage, build_graph_stage, build_index, build_index_cancellable, names,
};
pub use limits::{MIN_SIZE_CAP, size_cap};
pub use locate::{CHECKPOINT, ObjectLocator};
pub use object::{MAX_OBJECT_READ, MAX_STRING_CHARS};
pub use pass1::{
    ClassDumpRecord, DEFAULT_FINE_UNIT, HeapLayout, Pass1, Pass1Options, RawRoot, StaticValue,
    SubRecordCounts, pass1,
};
pub use pass2::{
    ClassHistogram, DEFAULT_PENDING_LIMIT, Pass2Input, Pass2Options, Pass2Outputs, Pass2Stats,
    RawGraph, RawGraphParts, SHALLOW_OVERFLOW, pass2,
};
pub use records::{ObjectRecord, RecordOptions, for_each_record};
pub use roots::{GcRootEntry, Roots, ThreadLocal};
pub use scan::{
    Scan, Segment, StackTraceRef, StackTraces, StringTable, TagStats, scan, scan_cancellable,
};
/// The graph kernels, re-exported for the types in [`HeapIndex`].
pub use verne_graph;
pub use view::{FullView, HeapView};
pub use walk::{
    DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET, DEFAULT_WINDOW, MIN_WINDOW, Unit, UnitOptions,
    plan_units,
};

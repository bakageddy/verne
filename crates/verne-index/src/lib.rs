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
//! [`pass2`], which yields the [`RawGraph`].

mod address;
mod classes;
mod error;
mod front;
mod par;
mod pass1;
mod pass2;
mod perm;
mod roots;
mod scan;
mod walk;

#[cfg(test)]
mod tests;

pub use address::{AddressBitmap, AddressIndex, CHUNK_SHIFT, ClassAddressMap};
pub use classes::{ClassInfo, ClassTable, display_name, primitive_array_name};
pub use error::IndexError;
pub use front::{FrontEnd, FrontOptions, StageTimes, build_raw_graph};
pub use pass1::{
    ClassDumpRecord, DEFAULT_FINE_UNIT, HeapLayout, Pass1, Pass1Options, RawRoot, StaticValue,
    SubRecordCounts, pass1,
};
pub use pass2::{
    ClassHistogram, DEFAULT_PENDING_LIMIT, Pass2Input, Pass2Options, Pass2Stats, RawGraph,
    SHALLOW_OVERFLOW, pass2,
};
pub use roots::{GcRootEntry, Roots, ThreadLocal};
pub use scan::{Scan, Segment, StackTraceRef, StackTraces, StringTable, TagStats, scan};
pub use walk::{
    DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET, DEFAULT_WINDOW, MIN_WINDOW, Unit, UnitOptions,
    plan_units,
};

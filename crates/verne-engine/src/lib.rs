//! Analyses over a verne index. Today: the leak report, which answers "which object is leaking,
//! or which thread is holding this much memory".
//!
//! Rules for this crate:
//! - The input is a [`HeapView`]: borrowed slices of an index, whoever owns them (a
//!   [`verne_index::HeapIndex`] in memory, a memory-mapped index later). Nothing is copied out
//!   of it; results refer to objects by id and borrow class names from it.
//! - No I/O: thread names, which live in the dump, come in through [`ThreadNames`].
//! - Builds for wasm32 and gives the same result on one thread (the `parallel` feature only
//!   splits the whole-heap pass across workers).
//! - No allocation proportional to the object count: per-class arrays, and stacks as deep as
//!   the dominator tree.
//!
//! # The report
//!
//! [`analyze`] builds a [`Report`]:
//!
//! - **Suspects.** An object dominated only by the virtual root whose retained size is at least
//!   [`Options::threshold_percent`] of the reachable heap (a thread object is a thread suspect).
//!   A class whose instances together retain the threshold, counting an instance only when it is
//!   outside the single-object suspects, not dominated by another instance of the same class,
//!   and not dominated by an instance of a larger group's class (a group suspect). So suspects
//!   never overlap.
//! - **Accumulation point** of each suspect: from the suspect, follow the child that retains
//!   most while it keeps at least [`Options::accumulation_ratio`] of its parent's retained size;
//!   the point is where that stops (the memory fans out). If the path runs through at least
//!   [`Options::min_run`] hops of one class and that run drains the memory (its end keeps less
//!   than the ratio of its head), the memory is spread along a linked list and the head of the
//!   run is the point. The point's retained set is broken down by class.
//! - **What keeps it alive**: a shortest path from a GC root through inbound references; if it
//!   starts at a thread, the root record (and stack frame) that holds the next object; for a
//!   class, its class loader.
//! - **Threads**, the **summary** and the **top consumers** (classes with the same counting rule
//!   as groups, and top-level objects).
//!
//! The text form is [`TextReport`]; the JSON form is `serde` over [`Report`], documented in
//! `docs/report-json.md`.

// Report code reads best with short names for the report, frame, suspect and formatter.
#![allow(clippy::many_single_char_names)]

mod analyze;
mod par;
mod report;
mod text;
mod totals;
mod view;

#[cfg(test)]
mod tests;

pub use analyze::{
    accumulation, analyze, kept_alive_by, path_to_gc_root, thread_objects, threshold_bytes,
};
pub use report::{
    Accumulation, ChainLink, ClassRetained, ClassShare, FORMAT, Frame, FrameLocals, Group, JvmName,
    KeptAlive, LinkedRun, Local, ObjectKind, ObjectRef, Options, PathStatus, Report, Rest,
    RootCount, Summary, Suspect, SuspectKind, Text, Thread, ThreadHold, ThreadNames,
};
pub use text::{Bytes, Count, TextReport, Verdict};
pub use view::{Children, ClassLookup, HeapView, Stacks};

/// Errors building a [`HeapView`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineError {
    #[error("{what} has {got} entries, expected {expected}")]
    Length {
        what: &'static str,
        expected: u64,
        got: u64,
    },
    #[error(transparent)]
    Graph(#[from] verne_graph::GraphError),
    /// The index has the graph stage only; the analyses need dominators.
    #[error("the index has no full stage (dominators and retained sizes)")]
    NoFullStage,
}

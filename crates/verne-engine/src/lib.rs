//! Analyses over a verne index.
//!
//! Rules for this crate:
//! - The input is a [`HeapView`]: borrowed slices of an index, whoever owns them (a
//!   [`verne_index::HeapIndex`] in memory, a memory-mapped index later). Nothing is copied out
//!   of it; results refer to objects by id and borrow class names from it.
//! - No I/O: what lives only in the dump (thread names) is passed in.
//! - Builds for wasm32 and gives the same result on one thread.
//! - No allocation proportional to the object count: per-class arrays, and stacks as deep as
//!   the dominator tree.

mod view;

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
}

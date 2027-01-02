//! Storage layer: where bytes come from and where indexes live.
//!
//! Rules for this crate:
//! - It is the only crate that may use `unsafe` (memory mapping, the `SIGBUS` handler for
//!   truncated dumps, element/byte casts, the core count and memory size on macOS and Windows). Each use sits in its own small module behind
//!   `#[allow(unsafe_code)]` with a `SAFETY` comment.
//! - Index folders (`index`) exist only off wasm32; the browser gets an OPFS store later.
//! - Offsets and lengths are `u64` in every public signature (wasm32 is a target).
//! - It must build for `wasm32-unknown-unknown` with no default features.

mod column;
pub mod config;
pub mod cpu;
#[cfg(not(target_family = "wasm"))]
mod dump_map;
mod element;
mod fingerprint;
pub mod hint;
mod huge;
#[cfg(not(target_family = "wasm"))]
pub mod index;
pub mod mem;
mod scratch;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod sigbus;
mod source;
mod stage;
mod storage;

pub use column::{Column, Outputs, Placement};
pub use element::{Element, ElementType, as_bytes, as_bytes_mut, from_bytes, from_bytes_mut};
pub use fingerprint::{EDGE_BYTES, Fingerprint, INDEX_FORMAT_VERSION, unix_nanos};
pub use huge::{Backing, HugePageArray, Zeroable};
pub use scratch::Scratch;
pub use source::{
    AccessPattern, DumpSource, FileSource, MemorySource, PositionalOnly, ReadMode, SourceStat,
    StoreError,
};
pub use stage::Stage;
pub use storage::{Borrowed, Item, Owned, Storage};

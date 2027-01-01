//! Storage layer: where bytes come from and where indexes live.
//!
//! Rules for this crate:
//! - It is the only crate that may use `unsafe` (memory mapping, the core count on macOS and
//!   Windows). Each use sits in its own small module behind `#[allow(unsafe_code)]` with a
//!   `SAFETY` comment.
//! - Offsets and lengths are `u64` in every public signature (wasm32 is a target).
//! - It must build for `wasm32-unknown-unknown` with no default features.

pub mod cpu;
pub mod hint;
mod huge;
mod source;

pub use huge::{Backing, HugePageArray, Zeroable};
pub use source::{DumpSource, FileSource, MemorySource, StoreError};

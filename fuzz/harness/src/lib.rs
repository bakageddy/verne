//! Harness behind verne's fuzz targets.
//!
//! - [`check`]: one function per fuzz target. Each takes arbitrary bytes, runs a part of the
//!   parser or the pipeline on them and panics when an invariant breaks. A malformed input may
//!   make the code under test return an error, never panic, hang or allocate without bound.
//! - [`seeds`]: small valid dumps made with the `testkit` builder (the seed corpus).
//! - [`mutate`]: a structure-aware mutator that edits lengths, counts, tags and ids of a dump.
//! - [`rng`]: the small deterministic generator the mutator and the smoke test share.
//!
//! The same checks run under libFuzzer (`fuzz/fuzz_targets`, nightly) and as a seeded,
//! deterministic mutation test under `cargo test` (`harness/tests/smoke.rs`).

pub mod check;
pub mod layout;
pub mod mutate;
pub mod rng;
pub mod seeds;

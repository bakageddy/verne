//! The on-disk index: writing the two stages into an index folder, opening one, and building
//! what is missing. Native only (the browser build has no index folder).
//!
//! The arrays and their names are listed in `docs/index-format.md`. The large arrays are raw
//! files (through [`verne_store::index`]); the small structured data of each stage is one blob
//! (`tables`, `full.tables`; see `codec`); `meta.json` carries an [`IndexerMeta`] with the
//! counts and timings that `verne info` shows without mapping anything.

mod build;
mod codec;
mod open;
mod tables;
mod write;

pub use build::{
    BuildOptions, BuildReport, PlacementPolicy, ensure_index, ensure_index_cancellable,
};
pub use open::{ClassSummary, StoredIndex};
pub use tables::{FullTables, Tables};

use serde::{Deserialize, Serialize};
use verne_store::Placement;

use crate::index::StageTime;

/// The indexer's section of `meta.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexerMeta {
    /// Version of the `tables` blobs (see `codec`).
    pub tables_version: u32,
    /// `verne` version that built the index.
    pub built_by: String,
    pub dump: DumpHeader,
    pub graph: GraphSummary,
    pub full: Option<FullSummary>,
}

/// The dump's file header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpHeader {
    pub format: String,
    pub id_size: u32,
    pub timestamp_ms: u64,
}

/// Counts and timings of the graph stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphSummary {
    pub objects: u64,
    pub classes: u64,
    pub outbound_edges: u64,
    pub gc_roots: u64,
    pub thread_local_roots: u64,
    pub strings: u64,
    pub unresolved_refs: u64,
    pub workers: u64,
    /// Most bytes of unit edges pass 2 held back at once (depends on scheduling).
    pub max_pending_bytes: u64,
    /// Where the stage's scratch arrays were: `"memory"` or `"file"`.
    #[serde(default = "memory_storage")]
    pub storage: String,
    pub seconds: f64,
    pub stages: Vec<StageSeconds>,
}

/// Counts and timings of the full stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FullSummary {
    pub reachable_objects: u64,
    pub reachable_bytes: u64,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    pub inbound_edges: u64,
    /// Where the stage's scratch arrays were: `"memory"` or `"file"`.
    #[serde(default = "memory_storage")]
    pub storage: String,
    pub seconds: f64,
    pub stages: Vec<StageSeconds>,
}

/// The `storage` of a stage in an index written before it was recorded: every build kept its
/// scratch arrays in memory then, and the default lets such an index open without a rebuild.
fn memory_storage() -> String {
    storage_name(Placement::Ram).to_owned()
}

/// The `storage` recorded for a stage whose scratch arrays were placed by `scratch`.
pub(crate) fn storage_name(scratch: Placement) -> &'static str {
    match scratch {
        Placement::Ram => "memory",
        Placement::File => "file",
    }
}

/// Wall time of one stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageSeconds {
    pub stage: String,
    pub seconds: f64,
}

pub(crate) fn stage_seconds(times: &[StageTime]) -> Vec<StageSeconds> {
    times
        .iter()
        .map(|t| StageSeconds {
            stage: t.stage.to_owned(),
            seconds: t.seconds,
        })
        .collect()
}

#[cfg(test)]
mod tests;

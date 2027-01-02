//! What the overview shows about the dump, as a question ([`GetDumpInfo`]), and what the
//! server holds in memory ([`GetServerMemory`]).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::Ask;
use super::proto::AskKind;
use crate::adapter::{Counts, Heap, RunInfo};

/// Asks for the dump's [`DumpInfo`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GetDumpInfo;

/// The overview's facts about the dump and how it was opened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct DumpInfo {
    pub counts: Counts,
    /// [`Heap::has_full`].
    pub has_full: bool,
    /// Without its fingerprint, which [`DumpInfo::fingerprint`] carries.
    pub run: RunInfo,
    /// The run's fingerprint as text (its folder name).
    pub fingerprint: Option<String>,
}

impl Ask for GetDumpInfo {
    const KIND: AskKind = AskKind::DumpInfo;
    type Answer = DumpInfo;

    fn answer(&self, heap: &Arc<Heap>) -> DumpInfo {
        DumpInfo {
            counts: heap.counts(),
            has_full: heap.has_full(),
            run: heap.run.clone(),
            fingerprint: heap.run.fingerprint.map(|f| f.to_string()),
        }
    }
}

/// Asks for the server's memory: on wasm32 the size of its linear memory in bytes, natively
/// `None`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GetServerMemory;

impl Ask for GetServerMemory {
    const KIND: AskKind = AskKind::ServerMemory;
    type Answer = Option<u64>;

    fn answer(&self, _heap: &Arc<Heap>) -> Option<u64> {
        #[cfg(target_arch = "wasm32")]
        {
            /// The bytes of a wasm page.
            const PAGE: u64 = 64 << 10;
            let pages = core::arch::wasm32::memory_size(0);
            Some(
                u64::try_from(pages)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(PAGE),
            )
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            None
        }
    }
}

//! `meta.json`: what the index holds and which dump it describes.
//!
//! ```json
//! {
//!   "format_version": 1,
//!   "stage": "graph",
//!   "created_unix_ms": 1798761600000,
//!   "updated_unix_ms": 1798761600000,
//!   "dump": { "path": "/dumps/app.hprof", "len": 2700000000,
//!             "modified_unix_ns": 1798761500000000000,
//!             "fingerprint": "3f0c...32 hex digits" },
//!   "arrays": [ { "name": "offset", "type": "u64", "len": 41000000 } ],
//!   "indexer": { ... anything the indexer stores ... }
//! }
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{IndexError, META_FILE};
use crate::{ElementType, Fingerprint, INDEX_FORMAT_VERSION};

/// How far an index has been built. Later stages only add arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Reference graph and per-object columns.
    Graph,
    /// Adds dominators, retained sizes, dominator order and the inbound graph.
    Full,
}

impl Stage {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Graph => "graph",
            Self::Full => "full",
        }
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The dump an index was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpInfo {
    /// Path as given when the index was built (lossy if it was not UTF-8; informational only).
    pub path: String,
    pub len: u64,
    pub modified_unix_ns: i64,
    /// The folder name.
    pub fingerprint: String,
}

impl DumpInfo {
    pub fn new(path: &Path, fingerprint: &Fingerprint) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            len: fingerprint.len(),
            modified_unix_ns: fingerprint.modified_unix_nanos(),
            fingerprint: fingerprint.folder_name(),
        }
    }
}

/// One array of the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ElementType,
    /// Number of elements.
    pub len: u64,
}

impl ArrayEntry {
    /// Size of the array file in bytes (saturating; sizes are checked on write).
    pub fn byte_len(&self) -> u64 {
        self.len.saturating_mul(self.ty.size())
    }
}

/// Contents of `meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexMeta {
    pub format_version: u32,
    pub stage: Stage,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub dump: DumpInfo,
    pub arrays: Vec<ArrayEntry>,
    /// The indexer's own section, kept as JSON text. Read it with [`IndexMeta::indexer`].
    pub indexer: Box<RawValue>,
}

/// Only the version, read first so that a newer or older format gives a clear error instead
/// of a parse error about some field.
#[derive(Deserialize)]
struct VersionOnly {
    format_version: u32,
}

impl IndexMeta {
    /// Reads and checks `dir/meta.json`: absent is [`IndexError::Missing`], another format
    /// version is [`IndexError::FormatVersion`].
    pub(crate) fn read(dir: &Path) -> Result<Self, IndexError> {
        let path = dir.join(META_FILE);
        let text = match std::fs::read(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(IndexError::Missing {
                    dir: dir.to_path_buf(),
                });
            }
            Err(e) => return Err(super::io_err(&path)(e)),
        };
        let corrupt = |source| IndexError::CorruptMeta {
            path: path.clone(),
            source,
        };
        let v: VersionOnly = serde_json::from_slice(&text).map_err(corrupt)?;
        if v.format_version != INDEX_FORMAT_VERSION {
            return Err(IndexError::FormatVersion {
                dir: dir.to_path_buf(),
                found: v.format_version,
                expected: INDEX_FORMAT_VERSION,
            });
        }
        serde_json::from_slice(&text).map_err(corrupt)
    }

    /// The entry for `name`.
    pub fn array(&self, name: &str) -> Option<&ArrayEntry> {
        self.arrays.iter().find(|a| a.name == name)
    }

    /// Deserializes the indexer's section, borrowing strings from it where `D` allows.
    pub fn indexer<'a, D: Deserialize<'a>>(&'a self) -> Result<D, serde_json::Error> {
        serde_json::from_str(self.indexer.get())
    }

    /// Total size of the array files in bytes.
    pub fn array_bytes(&self) -> u64 {
        self.arrays
            .iter()
            .fold(0u64, |acc, a| acc.saturating_add(a.byte_len()))
    }
}

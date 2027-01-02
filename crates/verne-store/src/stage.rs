//! [`Stage`]: how far an index has been built, stored or in memory.

use serde::{Deserialize, Serialize};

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

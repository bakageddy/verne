//! Two dumps compared. Objects cannot be matched between dumps (the collector moves them), so
//! every comparison is by class name, by the path of class names in the class-grouped
//! dominator tree, or by thread name; the older dump is the baseline.
//!
//! - [`histogram_diff`]: the histograms' difference (Eclipse MAT's "Compare Snapshots").
//! - [`dominator_diff`]: the class-grouped top of both dominator trees, matched by path.
//! - [`compare_suspects`]: what grew by more than a threshold, with where it accumulates
//!   (Eclipse MAT's "Find Leaks between Snapshots").
//! - [`thread_diff`]: threads matched by name, with new and gone ones.

mod dominators;
mod histogram;
mod suspects;
mod threads;

#[cfg(test)]
mod tests;

/// A class name without the address the JVM appends to a hidden class's name
/// (`Foo$$Lambda+0x00007f0012345678`, or `/0x...`), so the same lambda matches across dumps.
/// Other names are returned unchanged.
pub(crate) fn match_name(name: &str) -> &str {
    let Some(at) = name.rfind("0x") else {
        return name;
    };
    let (head, hex) = name.split_at(at);
    let hex = hex.get(2..).unwrap_or("");
    let is_hex = !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    match head.strip_suffix('+').or_else(|| head.strip_suffix('/')) {
        Some(base) if is_hex && !base.is_empty() => base,
        _ => name,
    }
}

/// `x` as a signed count (saturating).
pub(crate) fn signed(x: u64) -> i64 {
    i64::try_from(x).unwrap_or(i64::MAX)
}

/// `current - baseline`, saturating.
pub(crate) fn delta(current: u64, baseline: u64) -> i64 {
    signed(current).saturating_sub(signed(baseline))
}

/// A signed byte count (`+18.4 MiB`, `-3 B`).
#[derive(Debug, Clone, Copy)]
pub struct SignedBytes(pub i64);

impl std::fmt::Display for SignedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "+" };
        write!(f, "{sign}{}", crate::text::Bytes(self.0.unsigned_abs()))
    }
}

pub use dominators::{DomDiff, DomDiffNode, DomDiffOptions, DomSide, dominator_diff};
pub use histogram::{
    DiffOptions, DiffRow, DiffSide, DiffSort, DiffTotals, HistogramDiff, histogram_diff,
};
pub use suspects::{Comparison, ComparisonOptions, ComparisonText, GrownNode, compare_suspects};
pub use threads::{Presence, ThreadDiff, ThreadDiffRow, ThreadSide, thread_diff};

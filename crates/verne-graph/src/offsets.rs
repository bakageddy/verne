//! Compact CSR offsets: 4 bytes per node that still address more than 2^32 edges.
//!
//! Node `i`'s edges start at `base[i >> 16] + low[i]`. `low` has one entry per node plus one
//! for the end, `base` one entry per block of 65,536 nodes (including the block that holds the
//! end entry). A block may span at most `u32::MAX` edges, which only an adversarial graph with
//! tens of thousands of multi-gigabyte arrays in one block could exceed.

use std::ops::Range;

use crate::{GraphError, par};

/// Bits of a node id that select its block.
pub const BLOCK_SHIFT: u32 = 16;
/// Nodes per block.
pub const BLOCK: usize = 1 << BLOCK_SHIFT;

/// Number of `base` entries for `nodes` nodes.
pub fn base_len(nodes: usize) -> usize {
    (nodes >> BLOCK_SHIFT) + 1
}

/// CSR offsets over `low.len() - 1` nodes. `L` and `B` are any owned or borrowed slices.
#[derive(Debug, Clone, Copy)]
pub struct Offsets<L = Vec<u32>, B = Vec<u64>> {
    low: L,
    base: B,
}

/// Borrowed offsets, the form every kernel takes.
pub type OffsetsRef<'a> = Offsets<&'a [u32], &'a [u64]>;

impl<L: AsRef<[u32]>, B: AsRef<[u64]>> Offsets<L, B> {
    /// Wraps existing parts, checking their lengths.
    pub fn from_parts(low: L, base: B) -> Result<Self, GraphError> {
        let n = low.as_ref().len();
        if n == 0 || base.as_ref().len() != base_len(n - 1) {
            return Err(GraphError::Length {
                what: "offsets base",
                expected: base_len(n.saturating_sub(1)) as u64,
                got: base.as_ref().len() as u64,
            });
        }
        Ok(Self { low, base })
    }

    /// A borrowed view.
    #[inline]
    pub fn view(&self) -> OffsetsRef<'_> {
        Offsets {
            low: self.low.as_ref(),
            base: self.base.as_ref(),
        }
    }

    /// Number of nodes.
    #[inline]
    pub fn num_nodes(&self) -> usize {
        self.low.as_ref().len() - 1
    }

    /// Total number of edges.
    #[inline]
    pub fn num_edges(&self) -> u64 {
        self.start(self.num_nodes())
    }

    /// Offset of the first edge of `node` (`node == num_nodes()` gives the end).
    #[inline(always)]
    pub fn start(&self, node: usize) -> u64 {
        self.base.as_ref()[node >> BLOCK_SHIFT] + u64::from(self.low.as_ref()[node])
    }

    /// The edge range of `node`.
    #[inline(always)]
    pub fn range(&self, node: u32) -> Range<u64> {
        let i = node as usize;
        self.start(i)..self.start(i + 1)
    }

    /// The edge range of `node` as slice indices.
    #[inline(always)]
    pub fn urange(&self, node: u32) -> Range<usize> {
        let r = self.range(node);
        to_usize(r.start)..to_usize(r.end)
    }

    /// Number of edges of `node`.
    #[inline(always)]
    pub fn degree(&self, node: u32) -> u64 {
        let r = self.range(node);
        r.end - r.start
    }

    /// The per-node low words.
    pub fn low(&self) -> &[u32] {
        self.low.as_ref()
    }

    /// The per-block bases.
    pub fn base(&self) -> &[u64] {
        self.base.as_ref()
    }

    /// The parts as they are held.
    pub fn parts(&self) -> (&L, &B) {
        (&self.low, &self.base)
    }

    /// Consumes the offsets, returning its parts.
    pub fn into_parts(self) -> (L, B) {
        (self.low, self.base)
    }
}

impl Offsets {
    /// Builds owned offsets from per-node degrees.
    pub fn from_degrees(degree: &[u32]) -> Result<Self, GraphError> {
        let mut low = vec![0u32; degree.len() + 1];
        let mut base = vec![0u64; base_len(degree.len())];
        build(degree.len(), |i| degree[i], &mut low, &mut base)?;
        Ok(Self { low, base })
    }
}

/// Fills `low` (`nodes + 1` entries) and `base` ([`base_len`]`(nodes)` entries) for nodes whose
/// degrees are `degree(i)`. Returns the total number of edges. Runs in parallel per block.
pub fn build<F>(
    nodes: usize,
    degree: F,
    low: &mut [u32],
    base: &mut [u64],
) -> Result<u64, GraphError>
where
    F: Fn(usize) -> u32 + Sync + Send,
{
    check_len("offsets low", nodes as u64 + 1, low.len())?;
    check_len("offsets base", base_len(nodes) as u64, base.len())?;
    let blocks = base.len();
    // Pass 1: edges per block.
    let sums: Vec<u64> = par::map_tasks(blocks, |b| {
        let lo = b << BLOCK_SHIFT;
        let hi = ((b + 1) << BLOCK_SHIFT).min(nodes);
        (lo..hi).map(|i| u64::from(degree(i))).sum()
    });
    let mut acc = 0u64;
    for (b, s) in sums.iter().enumerate() {
        base[b] = acc;
        acc += s;
        if *s > u64::from(u32::MAX) {
            return Err(GraphError::BlockOverflow { block: b as u64 });
        }
    }
    // Pass 2: low words within each block.
    par::for_chunks_mut(low, BLOCK, |b, chunk| {
        let lo = b << BLOCK_SHIFT;
        let mut run = 0u32;
        for (j, slot) in chunk.iter_mut().enumerate() {
            *slot = run;
            let i = lo + j;
            if i < nodes {
                run = run.wrapping_add(degree(i));
            }
        }
    });
    Ok(acc)
}

pub(crate) fn check_len(what: &'static str, expected: u64, got: usize) -> Result<(), GraphError> {
    if expected == got as u64 {
        Ok(())
    } else {
        Err(GraphError::Length {
            what,
            expected,
            got: got as u64,
        })
    }
}

/// `u64` to `usize`. Lossless wherever the data fits in memory (the value indexes a slice).
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn to_usize(x: u64) -> usize {
    x as usize
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_prefix_sums() {
        for n in [0usize, 1, 5, BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK + 17] {
            let degree: Vec<u32> = (0..n).map(|i| (i as u32 * 7919) % 13).collect();
            let off = Offsets::from_degrees(&degree).unwrap();
            let mut acc = 0u64;
            for (i, &d) in degree.iter().enumerate() {
                assert_eq!(off.range(i as u32), acc..acc + u64::from(d));
                acc += u64::from(d);
            }
            assert_eq!(off.num_edges(), acc);
            assert_eq!(off.num_nodes(), n);
        }
    }

    #[test]
    fn more_than_four_billion_edges() {
        // Three blocks of 65,536 nodes with 30,000 edges each: 5.9e9 edges in total.
        let n = 3 * BLOCK;
        let off = Offsets::from_degrees(&vec![30_000u32; n]).unwrap();
        assert_eq!(off.num_edges(), 30_000 * n as u64);
        let last = (n - 1) as u32;
        assert_eq!(off.range(last).start, 30_000 * u64::from(last));
    }

    #[test]
    fn block_overflow_is_an_error() {
        let mut degree = vec![0u32; 4];
        degree[0] = u32::MAX;
        degree[1] = 1;
        assert!(matches!(
            Offsets::from_degrees(&degree),
            Err(GraphError::BlockOverflow { block: 0 })
        ));
    }
}

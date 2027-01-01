//! Transposition (predecessor lists, inbound graph) by a radix-partitioned counting sort.
//!
//! Sources are split into chunks of 65,536 ids and destinations into buckets of 65,536 ids
//! (the blocks of the output [`Offsets`](crate::Offsets)). An edge is then fully described by 32
//! bits: its source's offset inside its chunk and its destination's offset inside its bucket,
//! so no scratch array is needed beyond the output itself. Three parallel passes, none of which
//! needs more than a cache-sized counter array:
//!
//! 1. Per source chunk: edges per destination bucket.
//! 2. Per source chunk: write each packed edge at the chunk's cursor inside its bucket's output
//!    region. Chunks own disjoint sub-ranges, in chunk order, so a region is ordered by source.
//! 3. Per bucket: a counting sort on the local destination (65,536 counters = 256 KiB), which
//!    writes the bucket's offsets block and unpacks every list in place, still by source.
//!
//! The count matrix has (sources / 65,536) x (destinations / 65,536) entries. For graphs so
//! large that it would not fit in a few tens of megabytes, the destination buckets are handled
//! in rounds, each scanning all edges again.
//!
//! The result is fully determined by the input (each list ascending by source, duplicates
//! kept), so it is identical for any thread count.

use crate::offsets::{BLOCK, BLOCK_SHIFT, base_len, check_len, to_usize};
use crate::{Csr, GraphError, NONE, par};

/// Calls `f(destination)` for every edge of a source, in order.
pub(crate) trait Rows: Sync {
    fn for_each<F: FnMut(u32)>(&self, source: u32, f: F);

    /// The id written to the output for row `source` (the row index itself by default).
    #[inline(always)]
    fn source_id(&self, source: u32) -> u32 {
        source
    }
}

/// Rows of a CSR graph as they are.
struct Plain<'a>(Csr<'a>);

impl Rows for Plain<'_> {
    #[inline(always)]
    fn for_each<F: FnMut(u32)>(&self, source: u32, f: F) {
        self.0.targets_of(source).iter().copied().for_each(f);
    }
}

/// Rows of the input graph in node order (so rows are read sequentially), with sources and
/// targets renamed to preorder numbers; unreached sources and edges into roots are dropped
/// (see [`predecessors`]).
struct InPreorder<'a> {
    graph: Csr<'a>,
    is_root: &'a [u64],
    pre: &'a [u32],
}

impl Rows for InPreorder<'_> {
    #[inline(always)]
    fn for_each<F: FnMut(u32)>(&self, u: u32, mut f: F) {
        if self.pre[u as usize] == NONE {
            return;
        }
        for &w in self.graph.targets_of(u) {
            if self.is_root[(w >> 6) as usize] & (1u64 << (w & 63)) == 0 {
                f(self.pre[w as usize]);
            }
        }
    }

    #[inline(always)]
    fn source_id(&self, u: u32) -> u32 {
        self.pre[u as usize]
    }
}

/// Rows of a CSR graph, with the rows of unmarked sources left out.
struct FromReached<'a> {
    graph: Csr<'a>,
    /// Per node: [`NONE`] when the node is not a source to keep.
    mark: &'a [u32],
}

impl Rows for FromReached<'_> {
    #[inline(always)]
    fn for_each<F: FnMut(u32)>(&self, source: u32, f: F) {
        if self.mark[source as usize] != NONE {
            self.graph.targets_of(source).iter().copied().for_each(f);
        }
    }
}

/// Rows `p -> idom[p]` for `p >= 1`: their transpose is the dominator tree's children lists.
pub(crate) struct Idom<'a>(pub(crate) &'a [u32]);

impl Rows for Idom<'_> {
    #[inline(always)]
    fn for_each<F: FnMut(u32)>(&self, p: u32, mut f: F) {
        if p != 0 {
            f(self.0[p as usize]);
        }
    }
}

/// Transposes `graph` (targets below `num_dst`): fills `low` (`num_dst + 1` entries), `base`
/// ([`base_len`]`(num_dst)`) and `sources` (one entry per edge) so that the list of `d` holds
/// the sources of its incoming edges in ascending order.
pub fn transpose(
    graph: Csr<'_>,
    num_dst: usize,
    low: &mut [u32],
    base: &mut [u64],
    sources: &mut [u32],
) -> Result<(), GraphError> {
    check_len("transpose sources", graph.num_edges(), sources.len())?;
    let num_src = graph.num_nodes();
    transpose_rows(&Plain(graph), num_src, num_dst, low, base, sources).map(|_| ())
}

/// [`transpose`] restricted to edges whose source `u` has `mark[u] != NONE` (for example
/// `mark` = preorder numbers, so that only reached nodes appear as sources). Node ids are kept.
/// `low` needs `n + 1` entries, `base` [`base_len`]`(n)`, `sources` at least the number of kept
/// edges, which is returned; entries past it are untouched.
pub fn transpose_from(
    graph: Csr<'_>,
    mark: &[u32],
    low: &mut [u32],
    base: &mut [u64],
    sources: &mut [u32],
) -> Result<u64, GraphError> {
    let n = graph.num_nodes();
    check_len("transpose mark", n as u64, mark.len())?;
    let rows = FromReached { graph, mark };
    transpose_rows(&rows, n, n, low, base, sources)
}

/// Predecessor lists in preorder numbering, from the outputs of [`dfs`](crate::dfs).
///
/// Edges into roots are left out: a root's immediate dominator is the virtual root whatever
/// else points to it, so [`dominators`](crate::dominators) never needs its list (an empty list
/// means "root"). On heaps this drops the many edges from instances to system classes.
///
/// Lists are ordered by the node id of the predecessor (rows are read in node order, which is
/// sequential), which Semi-NCA does not care about.
///
/// The result has `reached + 1` lists (list 0, the virtual root's, is empty): `low` needs
/// `reached + 2` entries, `base` [`base_len`]`(reached + 1)`, `preds` at least the number of
/// predecessor entries, which is at most `reached_edges`. Returns that number; entries past it
/// are untouched (so a lazily mapped array never touches those pages).
#[allow(clippy::too_many_arguments)]
pub fn predecessors(
    graph: Csr<'_>,
    roots: &[u32],
    pre: &[u32],
    reached: u32,
    low: &mut [u32],
    base: &mut [u64],
    preds: &mut [u32],
) -> Result<u64, GraphError> {
    let mut is_root = vec![0u64; graph.num_nodes().div_ceil(64)];
    for &r in roots {
        is_root[(r >> 6) as usize] |= 1u64 << (r & 63);
    }
    let rows = InPreorder {
        graph,
        is_root: &is_root,
        pre,
    };
    let nodes = reached as usize + 1;
    transpose_rows(&rows, graph.num_nodes(), nodes, low, base, preds)
}

/// Largest count matrix (chunks x buckets) handled in one round.
const MAX_MATRIX: usize = 1 << 22;

/// Transposes `rows`; `out` must hold at least the number of edges, which is returned.
pub(crate) fn transpose_rows<R: Rows>(
    rows: &R,
    num_src: usize,
    num_dst: usize,
    low: &mut [u32],
    base: &mut [u64],
    out: &mut [u32],
) -> Result<u64, GraphError> {
    check_len("transpose low", num_dst as u64 + 1, low.len())?;
    check_len("transpose base", base_len(num_dst) as u64, base.len())?;
    let buckets = base.len();
    let chunks = num_src.div_ceil(BLOCK);
    let per_round = (MAX_MATRIX / chunks.max(1)).max(1);
    let mut low_rest = low;
    let mut out_rest = out;
    let mut acc = 0u64;
    let mut b0 = 0;
    while b0 < buckets {
        let b1 = (b0 + per_round).min(buckets);
        let (low_now, low_later) =
            low_rest.split_at_mut(((b1 - b0) << BLOCK_SHIFT).min(low_rest.len()));
        let round = Round {
            rows,
            num_src,
            num_dst,
            chunks,
            b0,
            b1,
            all: b0 == 0 && b1 == buckets,
        };
        let end = round.run(acc, &mut base[b0..b1], low_now, out_rest)?;
        let (_, out_later) = out_rest.split_at_mut(to_usize(end - acc));
        out_rest = out_later;
        low_rest = low_later;
        acc = end;
        b0 = b1;
    }
    Ok(acc)
}

/// One round of destination buckets `b0..b1`.
struct Round<'r, R> {
    rows: &'r R,
    num_src: usize,
    num_dst: usize,
    chunks: usize,
    b0: usize,
    b1: usize,
    all: bool,
}

impl<R: Rows> Round<'_, R> {
    #[inline(always)]
    fn bucket_of(&self, d: u32) -> Option<usize> {
        let b = (d >> BLOCK_SHIFT) as usize;
        if self.all || (self.b0..self.b1).contains(&b) {
            Some(b - self.b0)
        } else {
            None
        }
    }

    /// From the pass-1 counts: `starts[c * width + b]`, where chunk `c` writes into bucket `b`
    /// (relative to `acc`), and the round's edge count. Also fills the round's `base` entries.
    fn cursors(
        &self,
        counts: &[Vec<u64>],
        acc: u64,
        base: &mut [u64],
    ) -> Result<(Vec<u64>, u64), GraphError> {
        let width = self.b1 - self.b0;
        let mut starts: Vec<u64> = vec![0; counts.len() * width];
        let mut run = 0u64;
        for b in 0..width {
            base[b] = acc + run;
            let first = run;
            for (c, cnt) in counts.iter().enumerate() {
                starts[c * width + b] = run;
                run += cnt[b];
            }
            if run - first > u64::from(u32::MAX) {
                return Err(GraphError::BlockOverflow {
                    block: (self.b0 + b) as u64,
                });
            }
        }
        Ok((starts, run))
    }

    /// Fills this round's buckets; `out` starts at edge `acc`. Returns the edge count after it.
    fn run(
        &self,
        acc: u64,
        base: &mut [u64],
        low: &mut [u32],
        out: &mut [u32],
    ) -> Result<u64, GraphError> {
        let width = self.b1 - self.b0;
        let chunks = self.chunks;
        crate::trace::mark("start");
        // Pass 1: edges per (chunk, bucket).
        let counts: Vec<Vec<u64>> = par::map_tasks(chunks, |c| {
            let mut cnt = vec![0u64; width];
            for s in chunk_range(c, self.num_src) {
                #[allow(clippy::cast_possible_truncation)]
                self.rows.for_each(s as u32, |d| {
                    if let Some(b) = self.bucket_of(d) {
                        cnt[b] += 1;
                    }
                });
            }
            cnt
        });
        let (starts, run) = self.cursors(&counts, acc, base)?;
        drop(counts);
        crate::trace::mark("count");
        if run > out.len() as u64 {
            return Err(GraphError::Length {
                what: "transpose output (too short)",
                expected: acc + run,
                got: acc + out.len() as u64,
            });
        }
        let out = &mut out[..to_usize(run)];

        // Pass 2: scatter packed (source low 16 bits, destination low 16 bits).
        {
            let out_a = par::atomic_u32(out);
            let starts = &starts;
            par::for_tasks(chunks, |c| {
                let mut cur: Vec<u64> = starts[c * width..(c + 1) * width].to_vec();
                for s in chunk_range(c, self.num_src) {
                    #[allow(clippy::cast_possible_truncation)]
                    let s32 = s as u32;
                    let hi_bits = s32 << 16;
                    self.rows.for_each(s32, |d| {
                        if let Some(b) = self.bucket_of(d) {
                            let slot = &mut cur[b];
                            let p = to_usize(*slot);
                            *slot += 1;
                            par::put32(out_a, p, hi_bits | (d & 0xFFFF));
                        }
                    });
                }
            });
        }

        crate::trace::mark("scatter");
        // Pass 3: counting sort inside each bucket, unpacking sources.
        let mut bounds: Vec<usize> = base.iter().map(|&b| to_usize(b - acc)).collect();
        bounds.push(to_usize(run));
        let out_parts = par::split_by_bounds(out, &bounds);
        let starts = &starts;
        // Where each source chunk's entries begin inside bucket `bl`'s region.
        let segments = |bl: usize| -> Vec<(usize, u32)> {
            let region = if chunks > 0 { starts[bl] } else { 0 };
            (0..chunks)
                .map(|c| {
                    #[allow(clippy::cast_possible_truncation)]
                    let chunk_base = (c << BLOCK_SHIFT) as u32;
                    (to_usize(starts[c * width + bl] - region), chunk_base)
                })
                .collect()
        };
        let dsts = |bl: usize| {
            let lo = (self.b0 + bl) << BLOCK_SHIFT;
            self.num_dst.saturating_sub(lo).min(BLOCK)
        };
        // Light buckets in parallel, one per worker, while heavy ones are sorted in small
        // batches, each bucket by several workers, so only a few heavy regions are copied at
        // once.
        let (heavy, light): (Vec<_>, Vec<_>) = out_parts
            .into_iter()
            .zip(low.chunks_mut(BLOCK))
            .enumerate()
            .partition(|(_, (out, _))| out.len() >= HEAVY);
        par::join(
            || {
                par::for_each_item_init(
                    light,
                    || (Vec::<u32>::new(), Vec::<u32>::new()),
                    |(pos, tmp), _, (bl, (out, low))| {
                        light_bucket(self.rows, out, low, dsts(bl), &segments(bl), pos, tmp);
                    },
                );
            },
            || {
                in_batches(heavy, |(bl, (out, low))| {
                    heavy_bucket(self.rows, out, low, dsts(bl), &segments(bl));
                });
            },
        );
        crate::trace::mark("bucket sort");
        Ok(acc + run)
    }
}

/// A bucket of pass 3: its index in the round, its output region and its offsets block.
type Bucket<'o> = (usize, (&'o mut [u32], &'o mut [u32]));

/// Runs `f` on heavy buckets, a batch at a time (parallel inside a batch). A batch copies no
/// more entries than the largest bucket or [`HEAVY_BATCH`], whichever is more: bounded scratch,
/// but no long chain of buckets sorted one after another.
fn in_batches<'o>(heavy: Vec<Bucket<'o>>, f: impl Fn(Bucket<'o>) + Sync + Send) {
    let largest = heavy.iter().map(|(_, (o, _))| o.len()).max().unwrap_or(0);
    let limit = largest.max(HEAVY_BATCH);
    let mut batch = Vec::new();
    let mut size = 0;
    let mut rest = heavy.into_iter().peekable();
    while let Some(item) = rest.next() {
        size += item.1.0.len();
        batch.push(item);
        if rest.peek().is_none_or(|next| size + next.1.0.len() > limit) {
            par::for_each_item(std::mem::take(&mut batch), |_, item| f(item));
            size = 0;
        }
    }
}

/// Buckets with at least this many entries are sorted by several threads.
const HEAVY: usize = if cfg!(test) { 1 << 12 } else { 1 << 22 };
/// Heavy buckets sorted at the same time may copy up to this many entries together.
const HEAVY_BATCH: usize = if cfg!(test) { 1 << 13 } else { 1 << 25 };
/// Smallest piece of a heavy bucket.
const PIECE: usize = if cfg!(test) { 1000 } else { 1 << 18 };

/// Counting sort of one bucket's packed entries, in place. Writes the bucket's offsets block
/// (`low`, whose entry `k` is the end entry when present). `segments[c]` is where source chunk
/// `c`'s entries start.
fn light_bucket<R: Rows>(
    rows: &R,
    out: &mut [u32],
    low: &mut [u32],
    k: usize,
    segments: &[(usize, u32)],
    pos: &mut Vec<u32>,
    tmp: &mut Vec<u32>,
) {
    pos.clear();
    pos.resize(k, 0);
    for &e in out.iter() {
        pos[(e & 0xFFFF) as usize] += 1;
    }
    let mut sum = 0u32;
    for (j, p) in pos.iter_mut().enumerate() {
        low[j] = sum;
        sum += *p;
        *p = low[j];
    }
    if k < low.len() {
        low[k] = sum;
    }
    tmp.clear();
    tmp.extend_from_slice(out);
    for (c, &(from, chunk_base)) in segments.iter().enumerate() {
        let to = segments.get(c + 1).map_or(tmp.len(), |s| s.0);
        for &e in &tmp[from..to] {
            let slot = &mut pos[(e & 0xFFFF) as usize];
            out[*slot as usize] = rows.source_id(chunk_base | (e >> 16));
            *slot += 1;
        }
    }
}

/// [`light_bucket`] for a bucket too large for one thread (class objects with millions of
/// instances): the region is cut into pieces, each piece counts its destinations, a prefix over
/// (destination, piece) gives every piece its own cursors, and the pieces scatter in parallel.
fn heavy_bucket<R: Rows>(
    rows: &R,
    out: &mut [u32],
    low: &mut [u32],
    k: usize,
    segments: &[(usize, u32)],
) {
    let len = out.len();
    // One piece per million entries, at most two per thread: few enough that the
    // (destination x piece) prefix stays cheap.
    let pieces = (len >> 20).clamp(2, 2 * par::threads());
    let piece = PIECE.max(len.div_ceil(pieces));
    let mut tmp = vec![0u32; len];
    par::for_chunks_mut(&mut tmp, piece, |p, part| {
        part.copy_from_slice(&out[p * piece..p * piece + part.len()]);
    });
    let pieces = len.div_ceil(piece);
    let tmp = &tmp;
    let mut hist: Vec<Vec<u32>> = par::map_tasks(pieces, |p| {
        let mut h = vec![0u32; k];
        for &e in &tmp[p * piece..((p + 1) * piece).min(len)] {
            h[(e & 0xFFFF) as usize] += 1;
        }
        h
    });
    let mut sum = 0u32;
    for (d, l) in low.iter_mut().enumerate().take(k) {
        *l = sum;
        for h in &mut hist {
            let c = h[d];
            h[d] = sum;
            sum += c;
        }
    }
    if k < low.len() {
        low[k] = sum;
    }
    let out = par::atomic_u32(out);
    par::for_each_item(hist, |p, mut pos| {
        let lo = p * piece;
        let hi = ((p + 1) * piece).min(len);
        // First segment that starts after `lo`, minus one, holds `lo`.
        let mut c = segments.partition_point(|s| s.0 <= lo).saturating_sub(1);
        let mut i = lo;
        while i < hi {
            let seg_end = segments.get(c + 1).map_or(len, |s| s.0).min(hi);
            let chunk_base = segments.get(c).map_or(0, |s| s.1);
            for &e in &tmp[i..seg_end] {
                let slot = &mut pos[(e & 0xFFFF) as usize];
                par::put32(out, *slot as usize, rows.source_id(chunk_base | (e >> 16)));
                *slot += 1;
            }
            i = seg_end;
            c += 1;
        }
    });
}

fn chunk_range(c: usize, num_src: usize) -> std::ops::Range<usize> {
    let lo = c << BLOCK_SHIFT;
    lo..(lo + BLOCK).min(num_src)
}

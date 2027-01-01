//! Object address → raw id.
//!
//! Non-class objects live in a sparse bitmap: one bit per granule of `1 << shift` bytes (8 for
//! every `HotSpot` dump), grouped in 1 MiB address chunks that exist only where objects are. A
//! rank directory holds, for every 512-bit block (one cache line of bitmap), the number of set
//! bits before it, so the rank of an address is a chunk-directory probe, one bitmap word test
//! and a popcount over at most the eight words of one block.
//!
//! The rank of an address is its position among all non-class objects sorted by address. When
//! the dump lists them in ascending address order (`HotSpot` with serial, parallel and G1 does)
//! rank and file order coincide. Otherwise a rank → file-order permutation (and its inverse, for
//! the reverse direction) is built in an extra pass.
//!
//! Class objects sit in a small open-addressing table of their own, address → class index.
//!
//! # Size cap
//!
//! A chunk costs its bitmap and rank directory (20 KiB at the 8-byte granule, 160 KiB at the
//! 1-byte granule of a dump with odd addresses) whatever the number of objects in it, so a small
//! hostile dump that scatters a few objects over many chunks could make the index huge. The
//! index may take at most [`size_cap`](crate::size_cap) bytes, `max(file length, 64 MiB)`: a
//! [`ChunkPool`] shared by all of pass 1's units counts the chunks as they are met, and the
//! first one past the cap stops pass 1 with
//! [`IndexError::AddressIndexTooLarge`](crate::IndexError::AddressIndexTooLarge) before its
//! bitmap is allocated. Real dumps
//! are far below it: the 2.7 GB sample dump's index is 32 MB.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::pass1::{IdMap, IdSet};

use verne_store::{Borrowed, Owned, Storage};

/// log2 of the address range of one chunk (1 MiB).
pub const CHUNK_SHIFT: u32 = 20;
const CHUNK_BYTES: u64 = 1 << CHUNK_SHIFT;
/// Words per rank block (64 bytes, one cache line).
const BLOCK_WORDS: usize = 8;
const CACHE_LINE: usize = 64;

/// Bitmap words per chunk for a granule shift.
const fn chunk_words(shift: u32) -> usize {
    1 << (CHUNK_SHIFT - shift - 6)
}

/// Bytes of the built index for `chunks` chunks at granule shift `shift`: the bitmaps, their
/// rank directory, the chunk keys and (at most) the chunk directory.
pub(crate) fn index_bytes(chunks: u64, shift: u32) -> u64 {
    chunks
        .saturating_mul(chunk_index_bytes(shift))
        .saturating_add(INDEX_FIXED_BYTES)
}

/// Index bytes per chunk: bitmap, rank directory entries, key, and up to four directory slots.
fn chunk_index_bytes(shift: u32) -> u64 {
    let words = chunk_words(shift.min(14)) as u64;
    words * 8 + words / BLOCK_WORDS as u64 * 16 + 8 + 16
}

/// Index bytes whatever the chunks: the last rank entry and the directory's slack.
const INDEX_FIXED_BYTES: u64 = 16 + 4 * 4096;

/// The chunks of all of pass 1's units, against the cap; shared by the units.
///
/// Two counts. *Distinct* chunks (every chunk key any unit met, kept in a set) decide the error:
/// the index is refused when they pass the cap, whatever the thread count or unit order, since
/// the final set is the same. *Live* chunk bitmaps (allocated and not yet merged away) bound the
/// memory: a unit that would take the live count past the cap first hands its fragments to the
/// merger, which frees the ones whose chunk another unit already delivered. So at most the cap
/// plus one chunk per thread is allocated before a dump is refused.
#[derive(Debug)]
pub(crate) struct ChunkPool {
    seen: Mutex<IdSet>,
    merger: Mutex<FragmentMerger>,
    live: AtomicU64,
    max_chunks: u64,
    shift: u32,
    cap: u64,
}

impl ChunkPool {
    /// A pool for `cap` bytes of index at granule shift `shift`.
    pub(crate) fn new(cap: u64, shift: u32) -> Self {
        Self {
            seen: Mutex::new(IdSet::default()),
            merger: Mutex::new(FragmentMerger::default()),
            live: AtomicU64::new(0),
            max_chunks: cap.saturating_sub(INDEX_FIXED_BYTES) / chunk_index_bytes(shift),
            shift,
            cap,
        }
    }

    /// Notes that a unit met chunk `key`; `false` once the distinct chunks pass the cap.
    fn claim(&self, key: u64) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.insert(key);
        seen.len() as u64 <= self.max_chunks
    }

    /// Counts a new chunk bitmap; `true` when the live ones have reached the cap.
    fn allocate(&self) -> bool {
        self.live.fetch_add(1, Ordering::Relaxed) >= self.max_chunks
    }

    /// Merges a unit's fragments; frees (and stops counting) those of chunks already in.
    pub(crate) fn add(&self, fragments: Vec<(u64, Box<[u64]>)>) {
        let given = fragments.len() as u64;
        let mut m = self.merger.lock().unwrap_or_else(PoisonError::into_inner);
        let before = m.chunks();
        m.add(fragments);
        let kept = m.chunks() - before;
        self.live.fetch_sub(given - kept, Ordering::Relaxed);
    }

    /// The merged chunks, once every unit is done.
    pub(crate) fn into_merger(self) -> FragmentMerger {
        self.merger
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The error for a dump whose distinct chunks passed the cap.
    pub(crate) fn error(&self) -> crate::IndexError {
        let chunks = self.max_chunks + 1;
        crate::IndexError::AddressIndexTooLarge {
            chunks,
            bytes: index_bytes(chunks, self.shift),
            cap: self.cap,
        }
    }
}

/// Chunk bitmaps of the addresses one unit saw, built while walking it.
#[derive(Debug)]
pub(crate) struct FragmentBuilder<'p> {
    shift: u32,
    words: usize,
    chunks: Vec<(u64, Box<[u64]>)>,
    /// Chunk key → index into `chunks`: one probe per chunk change, however many chunks.
    index: IdMap<usize>,
    /// Index into `chunks` of the chunk the last address fell in (`usize::MAX`: none).
    current: usize,
    pool: Option<&'p ChunkPool>,
    /// The distinct chunks passed the cap: addresses of new chunks were dropped, and the unit
    /// must fail.
    pub(crate) over_cap: bool,
    pub(crate) duplicates: u64,
}

impl<'p> FragmentBuilder<'p> {
    /// A builder without a cap (tests).
    #[cfg(test)]
    pub(crate) fn new(shift: u32) -> Self {
        Self::build(shift, None)
    }

    /// A builder whose chunks count against `pool`, and flush into it under pressure.
    pub(crate) fn in_pool(shift: u32, pool: &'p ChunkPool) -> Self {
        Self::build(shift, Some(pool))
    }

    fn build(shift: u32, pool: Option<&'p ChunkPool>) -> Self {
        Self {
            shift,
            words: chunk_words(shift),
            chunks: Vec::new(),
            index: IdMap::default(),
            current: usize::MAX,
            pool,
            over_cap: false,
            duplicates: 0,
        }
    }

    /// Records `addr`. Bits below the granule are ignored here; the caller checks alignment.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn insert(&mut self, addr: u64) {
        let key = addr >> CHUNK_SHIFT;
        let hit = self.chunks.get(self.current).is_some_and(|c| c.0 == key);
        if !hit {
            self.select_chunk(key);
        }
        // The offset within a chunk is below 2^20, so it fits any usize.
        let bit = ((addr & (CHUNK_BYTES - 1)) >> self.shift) as usize;
        if let Some((_, words)) = self.chunks.get_mut(self.current)
            && let Some(w) = words.get_mut(bit >> 6)
        {
            let m = 1u64 << (bit & 63);
            if *w & m != 0 {
                self.duplicates += 1;
            }
            *w |= m;
        }
    }

    #[cold]
    fn select_chunk(&mut self, key: u64) {
        if let Some(&i) = self.index.get(&key) {
            self.current = i;
            return;
        }
        self.current = usize::MAX;
        if self.over_cap {
            return;
        }
        if let Some(pool) = self.pool {
            if !pool.claim(key) {
                // Past the cap: the unit fails after the walk; until then nothing is recorded.
                self.over_cap = true;
                return;
            }
            if pool.allocate() {
                // Many fragments alive: merging ours frees those other units hold too.
                pool.add(self.take());
            }
        }
        self.chunks
            .push((key, vec![0u64; self.words].into_boxed_slice()));
        self.current = self.chunks.len() - 1;
        self.index.insert(key, self.current);
    }

    pub(crate) fn take(&mut self) -> Vec<(u64, Box<[u64]>)> {
        self.current = usize::MAX;
        self.index.clear();
        std::mem::take(&mut self.chunks)
    }
}

/// Merges fragments from all units (in any order) into whole chunk bitmaps.
#[derive(Debug, Default)]
pub(crate) struct FragmentMerger {
    chunks: BTreeMap<u64, Box<[u64]>>,
    /// Addresses set in more than one fragment.
    pub(crate) duplicates: u64,
}

impl FragmentMerger {
    /// Adds fragments; those of chunks already in are or-ed into them and freed.
    pub(crate) fn add(&mut self, fragments: Vec<(u64, Box<[u64]>)>) {
        for (key, bits) in fragments {
            match self.chunks.entry(key) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(bits);
                }
                std::collections::btree_map::Entry::Occupied(mut o) => {
                    for (a, b) in o.get_mut().iter_mut().zip(bits.iter()) {
                        self.duplicates += u64::from((*a & *b).count_ones());
                        *a |= *b;
                    }
                }
            }
        }
    }

    /// Distinct chunks merged so far.
    pub(crate) fn chunks(&self) -> u64 {
        self.chunks.len() as u64
    }
}

/// Sparse address bitmap with a rank directory: the set of non-class object addresses.
///
/// Its arrays are owned (built by pass 1) or borrowed (read from an index, or a
/// [`view`](AddressBitmap::view) of an owned one); see [`Storage`].
#[derive(Debug, Clone)]
pub struct AddressBitmap<S: Storage = Owned> {
    shift: u32,
    words_per_chunk: usize,
    /// Sorted chunk keys (`address >> 20`).
    keys: S::Arr<u64>,
    /// Chunk directory: `dir_table[key - dir_min_key]` is the chunk index, `u32::MAX` when
    /// absent. Empty when the keys are far apart; chunks are then found by binary search in
    /// `keys`.
    dir_min_key: u64,
    dir_table: S::Arr<u32>,
    /// All chunk bitmaps back to back, starting at `bits[base]`, which is cache-line aligned.
    bits: S::Arr<u64>,
    base: usize,
    /// Per block of eight words: set bits before the block, and the set bits before each of
    /// words 1..8 within the block, 9 bits each (rank9 layout: one popcount per lookup).
    block_rank: S::Arr<[u64; 2]>,
    len: u32,
}

/// The arrays and scalars of an [`AddressBitmap`], for storing it and reading it back.
#[derive(Debug, Clone, Copy)]
pub struct AddressBitmapParts<'a> {
    pub shift: u32,
    pub keys: &'a [u64],
    pub dir_min_key: u64,
    pub dir_table: &'a [u32],
    /// The chunk bitmaps, exactly `keys.len()` chunks of words.
    pub bits: &'a [u64],
    pub block_rank: &'a [[u64; 2]],
    pub len: u32,
}

impl AddressBitmap {
    /// Builds the bitmap from merged chunks. The chunks are copied into one array (with the
    /// rank directory, a contiguous array is what the stored form and the lookups read); each
    /// is freed once copied.
    pub(crate) fn build(merger: FragmentMerger, shift: u32) -> Result<Self, crate::IndexError> {
        let words_per_chunk = chunk_words(shift);
        let keys: Vec<u64> = merger.chunks.keys().copied().collect();
        let total = keys.len().saturating_mul(words_per_chunk);
        let mut bits = vec![0u64; total + BLOCK_WORDS];
        let misalign = bits.as_ptr().addr() % CACHE_LINE;
        let base = if misalign == 0 {
            0
        } else {
            (CACHE_LINE - misalign) / size_of::<u64>()
        };
        for (i, (_, chunk)) in merger.chunks.into_iter().enumerate() {
            let at = base + i * words_per_chunk;
            if let Some(dst) = bits.get_mut(at..at + words_per_chunk) {
                dst.copy_from_slice(&chunk);
            }
        }
        let blocks = total / BLOCK_WORDS;
        let mut block_rank = Vec::with_capacity(blocks + 1);
        let mut running: u64 = 0;
        for block in bits
            .get(base..base + total)
            .unwrap_or_default()
            .chunks(BLOCK_WORDS)
        {
            let mut packed = 0u64;
            let mut within = 0u64;
            for (j, w) in block.iter().enumerate() {
                if j > 0 {
                    packed |= within << (9 * (j - 1));
                }
                within += u64::from(w.count_ones());
            }
            block_rank.push([running, packed]);
            running += within;
        }
        let len = u32::try_from(running).map_err(|_| crate::IndexError::TooManyObjects)?;
        block_rank.push([running, 0]);
        let (dir_min_key, dir_table) = match (keys.first(), keys.last()) {
            (Some(&lo), Some(&hi)) if hi - lo <= 4 * keys.len() as u64 + 4096 => {
                let span = usize::try_from(hi - lo + 1).unwrap_or(0);
                let mut table = vec![u32::MAX; span];
                for (i, &k) in keys.iter().enumerate() {
                    if let Some(slot) = table.get_mut(usize::try_from(k - lo).unwrap_or(usize::MAX))
                    {
                        *slot = u32::try_from(i).unwrap_or(u32::MAX);
                    }
                }
                (lo, table)
            }
            _ => (0, Vec::new()),
        };
        Ok(Self {
            shift,
            words_per_chunk,
            keys,
            dir_min_key,
            dir_table,
            bits,
            base,
            block_rank,
            len,
        })
    }

    /// The bitmap over borrowed arrays (nothing is copied).
    pub fn view(&self) -> AddressBitmap<Borrowed<'_>> {
        AddressBitmap {
            shift: self.shift,
            words_per_chunk: self.words_per_chunk,
            keys: &self.keys,
            dir_min_key: self.dir_min_key,
            dir_table: &self.dir_table,
            bits: &self.bits,
            base: self.base,
            block_rank: &self.block_rank,
            len: self.len,
        }
    }
}

impl<'a> AddressBitmap<Borrowed<'a>> {
    /// A bitmap over stored arrays. Fails if they do not fit together; a bitmap that passes
    /// but holds wrong bits gives wrong answers, never a panic.
    pub fn from_parts(p: AddressBitmapParts<'a>) -> Result<Self, crate::IndexError> {
        let bad = |what| crate::IndexError::BadIndex(what);
        if p.shift > 14 {
            return Err(bad("address granule"));
        }
        let words_per_chunk = chunk_words(p.shift);
        let total = p
            .keys
            .len()
            .checked_mul(words_per_chunk)
            .ok_or(bad("address chunks"))?;
        if p.bits.len() != total {
            return Err(bad("address bitmap length"));
        }
        if p.block_rank.len() != total.div_ceil(BLOCK_WORDS) + 1 {
            return Err(bad("address rank directory length"));
        }
        if p.block_rank.last().map(|e| e[0]) != Some(u64::from(p.len)) {
            return Err(bad("address count"));
        }
        Ok(Self {
            shift: p.shift,
            words_per_chunk,
            keys: p.keys,
            dir_min_key: p.dir_min_key,
            dir_table: p.dir_table,
            bits: p.bits,
            base: 0,
            block_rank: p.block_rank,
            len: p.len,
        })
    }
}

impl<S: Storage> AddressBitmap<S> {
    /// The arrays to store (the bitmap without its alignment padding).
    pub fn parts(&self) -> AddressBitmapParts<'_> {
        let total = self.keys.as_ref().len() * self.words_per_chunk;
        AddressBitmapParts {
            shift: self.shift,
            keys: self.keys.as_ref(),
            dir_min_key: self.dir_min_key,
            dir_table: self.dir_table.as_ref(),
            bits: self
                .bits
                .as_ref()
                .get(self.base..self.base + total)
                .unwrap_or_default(),
            block_rank: self.block_rank.as_ref(),
            len: self.len,
        }
    }

    /// Number of addresses in the set.
    pub const fn len(&self) -> u32 {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of 1 MiB chunks.
    pub fn chunks(&self) -> usize {
        self.keys.as_ref().len()
    }

    /// Granule size in bytes (`1 << shift`).
    pub const fn granule(&self) -> u64 {
        1 << self.shift
    }

    /// Bytes held by the arrays.
    pub fn heap_bytes(&self) -> u64 {
        u64::try_from(
            self.bits.as_ref().len() * 8
                + self.block_rank.as_ref().len() * 16
                + self.keys.as_ref().len() * 8
                + self.dir_table.as_ref().len() * 4,
        )
        .unwrap_or(u64::MAX)
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn chunk_index(&self, key: u64) -> Option<usize> {
        let table = self.dir_table.as_ref();
        if table.is_empty() {
            return self.keys.as_ref().binary_search(&key).ok();
        }
        let i = key.wrapping_sub(self.dir_min_key);
        if i >= table.len() as u64 {
            return None;
        }
        // `i` is below the table length, so it fits a usize.
        let c = *table.get(i as usize)?;
        (c != u32::MAX).then_some(c as usize)
    }

    /// Position of `addr`'s bit: (index into `bits`, bit within the word, block index).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn locate(&self, addr: u64) -> Option<(usize, u32, usize)> {
        let ci = self.chunk_index(addr >> CHUNK_SHIFT)?;
        let off = addr & (CHUNK_BYTES - 1);
        if off & ((1 << self.shift) - 1) != 0 {
            return None;
        }
        // Below 2^20, so it fits.
        let bit = (off >> self.shift) as usize;
        let rel = ci * self.words_per_chunk + (bit >> 6);
        Some((self.base + rel, (bit & 63) as u32, rel / BLOCK_WORDS))
    }

    /// Rank of `addr` (number of smaller addresses in the set), or `None` if it is not in it.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub fn rank(&self, addr: u64) -> Option<u32> {
        let (w, b, block) = self.locate(addr)?;
        let word = *self.bits.as_ref().get(w)?;
        if (word >> b) & 1 == 0 {
            return None;
        }
        let [abs, packed] = *self.block_rank.as_ref().get(block)?;
        let j = (w - self.base) % BLOCK_WORDS;
        let sub = if j == 0 {
            0
        } else {
            (packed >> (9 * (j - 1))) & 0x1ff
        };
        let below = word & ((1u64 << b) - 1);
        // Ranks are below 2^32: the bitmap was built with a u32 count.
        Some((abs + sub + u64::from(below.count_ones())) as u32)
    }

    /// Hints the CPU to load the cache lines a later `rank(addr)` reads.
    #[inline]
    pub fn prefetch(&self, addr: u64) {
        if let Some((w, _, block)) = self.locate(addr) {
            verne_store::hint::prefetch_read(self.bits.as_ref(), w);
            verne_store::hint::prefetch_read(self.block_rank.as_ref(), block);
        }
    }

    /// Whether `addr` is in the set.
    #[inline]
    pub fn contains(&self, addr: u64) -> bool {
        self.rank(addr).is_some()
    }

    /// The address of rank `rank`.
    pub fn select(&self, rank: u32) -> Option<u64> {
        if rank >= self.len {
            return None;
        }
        // Last block whose starting rank is <= rank.
        let r = u64::from(rank);
        let block_rank = self.block_rank.as_ref();
        let block = block_rank.partition_point(|e| e[0] <= r).checked_sub(1)?;
        let mut left = r - block_rank.get(block)?[0];
        let start = block * BLOCK_WORDS;
        for rel in start..start + BLOCK_WORDS {
            let mut word = *self.bits.as_ref().get(self.base + rel)?;
            let ones = u64::from(word.count_ones());
            if left < ones {
                for _ in 0..left {
                    word &= word - 1;
                }
                return Some(self.address_of(rel, word.trailing_zeros()));
            }
            left -= ones;
        }
        None
    }

    fn address_of(&self, rel_word: usize, bit_in_word: u32) -> u64 {
        let chunk = rel_word / self.words_per_chunk;
        let word_in_chunk = u64::try_from(rel_word % self.words_per_chunk).unwrap_or(0);
        let key = self.keys.as_ref().get(chunk).copied().unwrap_or(0);
        (key << CHUNK_SHIFT) | ((word_in_chunk * 64 + u64::from(bit_in_word)) << self.shift)
    }

    /// All addresses in ascending order (rank order).
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        let total = self.keys.as_ref().len() * self.words_per_chunk;
        self.bits
            .as_ref()
            .get(self.base..self.base + total)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .flat_map(move |(rel, &w)| {
                let mut word = w;
                std::iter::from_fn(move || {
                    if word == 0 {
                        return None;
                    }
                    let b = word.trailing_zeros();
                    word &= word - 1;
                    Some(self.address_of(rel, b))
                })
            })
    }
}

/// Open-addressing table: class object address → class index.
#[derive(Debug, Clone)]
pub struct ClassAddressMap<S: Storage = Owned> {
    keys: S::Arr<u64>,
    values: S::Arr<u32>,
    mask: usize,
    /// Whether address 0 is a key (0 marks empty slots).
    zero: Option<u32>,
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn hash(addr: u64, mask: usize) -> usize {
    // Fibonacci hashing; the top bits are the best mixed. Truncation is the point.
    (addr.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask
}

impl ClassAddressMap {
    /// Builds the map. On duplicate addresses the first index wins.
    pub(crate) fn new(addresses: impl ExactSizeIterator<Item = u64>) -> Self {
        let cap = (addresses.len() * 2).next_power_of_two().max(16);
        let mut m = Self {
            keys: vec![0; cap],
            values: vec![0; cap],
            mask: cap - 1,
            zero: None,
        };
        for (i, a) in addresses.enumerate() {
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            if a == 0 {
                m.zero.get_or_insert(i);
                continue;
            }
            let mut s = hash(a, m.mask);
            loop {
                match m.keys.get(s).copied() {
                    Some(0) => {
                        if let (Some(k), Some(v)) = (m.keys.get_mut(s), m.values.get_mut(s)) {
                            *k = a;
                            *v = i;
                        }
                        break;
                    }
                    Some(k) if k == a => break,
                    Some(_) => s = (s + 1) & m.mask,
                    None => break,
                }
            }
        }
        m
    }

    /// The map over borrowed arrays.
    pub fn view(&self) -> ClassAddressMap<Borrowed<'_>> {
        ClassAddressMap {
            keys: &self.keys,
            values: &self.values,
            mask: self.mask,
            zero: self.zero,
        }
    }
}

impl<'a> ClassAddressMap<Borrowed<'a>> {
    /// A map over stored slots (`keys` and `values` of one power-of-two length).
    pub fn from_parts(
        keys: &'a [u64],
        values: &'a [u32],
        zero: Option<u32>,
    ) -> Result<Self, crate::IndexError> {
        if keys.len() != values.len() || !keys.len().is_power_of_two() {
            return Err(crate::IndexError::BadIndex("class address table"));
        }
        // A full table would make a failed lookup loop forever; `new` keeps it half empty.
        if !keys.contains(&0) {
            return Err(crate::IndexError::BadIndex("class address table"));
        }
        Ok(Self {
            keys,
            values,
            mask: keys.len() - 1,
            zero,
        })
    }
}

impl<S: Storage> ClassAddressMap<S> {
    /// Class index of the class object at `addr`.
    #[inline]
    pub fn get(&self, addr: u64) -> Option<u32> {
        if addr == 0 {
            return self.zero;
        }
        let (keys, values) = (self.keys.as_ref(), self.values.as_ref());
        let mut s = hash(addr, self.mask);
        loop {
            let k = *keys.get(s)?;
            if k == addr {
                return values.get(s).copied();
            }
            if k == 0 {
                return None;
            }
            s = (s + 1) & self.mask;
        }
    }

    /// The slots, and the index stored for address 0.
    pub fn parts(&self) -> (&[u64], &[u32], Option<u32>) {
        (self.keys.as_ref(), self.values.as_ref(), self.zero)
    }

    pub fn heap_bytes(&self) -> u64 {
        u64::try_from(self.keys.as_ref().len() * 12).unwrap_or(u64::MAX)
    }
}

/// Rank → file order, for dumps whose objects are not in ascending address order.
#[derive(Debug, Clone)]
pub(crate) struct Permutation<S: Storage = Owned> {
    /// `file_index[rank]`: position in file order of the object with that rank.
    pub(crate) file_index: S::Arr<u32>,
    /// `rank[file index]`, for raw id → address.
    pub(crate) rank: S::Arr<u32>,
}

/// Address → raw id and back, for every object of the dump.
///
/// Raw ids: class objects `0..classes` (class table order), non-class objects
/// `classes..classes + n` in file order, then the synthetic system class loader (address 0).
#[derive(Debug, Clone)]
pub struct AddressIndex<S: Storage = Owned> {
    pub(crate) bitmap: AddressBitmap<S>,
    pub(crate) perm: Option<Permutation<S>>,
    pub(crate) classes: ClassAddressMap<S>,
    /// Addresses of the class objects by class index.
    pub(crate) class_addresses: S::Arr<u64>,
    pub(crate) class_count: u32,
}

/// The arrays and scalars of an [`AddressIndex`], for storing it and reading it back.
#[derive(Debug, Clone, Copy)]
pub struct AddressIndexParts<'a> {
    pub bitmap: AddressBitmapParts<'a>,
    /// Rank → file order and back; both empty when objects are in address order.
    pub file_index: &'a [u32],
    pub rank: &'a [u32],
    pub class_keys: &'a [u64],
    pub class_values: &'a [u32],
    pub class_zero: Option<u32>,
    pub class_addresses: &'a [u64],
}

impl AddressIndex {
    /// The index over borrowed arrays (nothing is copied).
    pub fn view(&self) -> AddressIndex<Borrowed<'_>> {
        AddressIndex {
            bitmap: self.bitmap.view(),
            perm: self.perm.as_ref().map(|p| Permutation {
                file_index: p.file_index.as_slice(),
                rank: p.rank.as_slice(),
            }),
            classes: self.classes.view(),
            class_addresses: &self.class_addresses,
            class_count: self.class_count,
        }
    }
}

impl<'a> AddressIndex<Borrowed<'a>> {
    /// An index over stored arrays, checking that they fit together.
    pub fn from_parts(p: AddressIndexParts<'a>) -> Result<Self, crate::IndexError> {
        let bitmap = AddressBitmap::from_parts(p.bitmap)?;
        let n = bitmap.len() as usize;
        let perm = match (p.file_index.len(), p.rank.len()) {
            (0, 0) => None,
            (a, b) if a == n && b == n => Some(Permutation {
                file_index: p.file_index,
                rank: p.rank,
            }),
            _ => return Err(crate::IndexError::BadIndex("address permutation")),
        };
        let class_count = u32::try_from(p.class_addresses.len())
            .map_err(|_| crate::IndexError::BadIndex("class count"))?;
        Ok(Self {
            bitmap,
            perm,
            classes: ClassAddressMap::from_parts(p.class_keys, p.class_values, p.class_zero)?,
            class_addresses: p.class_addresses,
            class_count,
        })
    }
}

impl<S: Storage> AddressIndex<S> {
    /// The arrays to store.
    pub fn parts(&self) -> AddressIndexParts<'_> {
        let (class_keys, class_values, class_zero) = self.classes.parts();
        AddressIndexParts {
            bitmap: self.bitmap.parts(),
            file_index: self.perm.as_ref().map_or(&[], |p| p.file_index.as_ref()),
            rank: self.perm.as_ref().map_or(&[], |p| p.rank.as_ref()),
            class_keys,
            class_values,
            class_zero,
            class_addresses: self.class_addresses.as_ref(),
        }
    }

    /// Number of class objects (placeholders included).
    pub const fn class_count(&self) -> u32 {
        self.class_count
    }

    /// Number of non-class objects in the dump.
    pub const fn non_class_count(&self) -> u32 {
        self.bitmap.len
    }

    /// Raw id of the synthetic system class loader object (the last raw id).
    pub const fn system_loader(&self) -> u32 {
        self.class_count + self.bitmap.len
    }

    /// Total raw ids, synthetic object included.
    pub const fn len(&self) -> u32 {
        self.class_count + self.bitmap.len + 1
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether file order equals address order, so no permutation is used.
    pub const fn is_address_ordered(&self) -> bool {
        self.perm.is_none()
    }

    pub const fn bitmap(&self) -> &AddressBitmap<S> {
        &self.bitmap
    }

    /// Raw id of the object at `addr`; `None` for 0 (null) and addresses that are not objects.
    #[inline]
    pub fn raw_id(&self, addr: u64) -> Option<u32> {
        if let Some(r) = self.bitmap.rank(addr) {
            let file = match &self.perm {
                None => r,
                Some(p) => *p.file_index.as_ref().get(usize::try_from(r).ok()?)?,
            };
            return Some(self.class_count + file);
        }
        if addr == 0 {
            return None;
        }
        self.classes.get(addr)
    }

    /// Hints the CPU to load what a later `raw_id(addr)` reads first.
    #[inline]
    pub fn prefetch(&self, addr: u64) {
        self.bitmap.prefetch(addr);
    }

    /// Resolves `addrs` into `out` (same length), `u32::MAX` for addresses that are not
    /// objects; returns how many those were. Prefetches a few addresses ahead, since each
    /// lookup is about one cache miss.
    pub fn resolve(&self, addrs: &[u64], out: &mut [u32]) -> usize {
        const AHEAD: usize = 16;
        let mut missing = 0usize;
        let ahead = addrs.get(AHEAD..).unwrap_or_default();
        for (i, (&a, o)) in addrs.iter().zip(out.iter_mut()).enumerate() {
            if let Some(&next) = ahead.get(i) {
                self.bitmap.prefetch(next);
            }
            let r = self.raw_id(a);
            missing += usize::from(r.is_none());
            *o = r.unwrap_or(u32::MAX);
        }
        missing
    }

    /// Class index of the class object at `addr`.
    #[inline]
    pub fn class_index(&self, addr: u64) -> Option<u32> {
        self.classes.get(addr)
    }

    /// Address of raw id `id` (0 for the synthetic system class loader).
    pub fn address(&self, id: u32) -> Option<u64> {
        if id < self.class_count {
            return self
                .class_addresses
                .as_ref()
                .get(usize::try_from(id).ok()?)
                .copied();
        }
        let file = id - self.class_count;
        if file == self.bitmap.len {
            return Some(0);
        }
        let rank = match &self.perm {
            None => file,
            Some(p) => *p.rank.as_ref().get(usize::try_from(file).ok()?)?,
        };
        self.bitmap.select(rank)
    }

    /// Lowest and highest object address in the dump (class objects included, the synthetic
    /// loader excluded); `None` when there are no objects.
    pub fn address_range(&self) -> Option<(u64, u64)> {
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        let mut any = false;
        for a in self.class_addresses.as_ref().iter().copied().chain(
            self.bitmap.select(0).into_iter().chain(
                self.bitmap
                    .len
                    .checked_sub(1)
                    .and_then(|r| self.bitmap.select(r)),
            ),
        ) {
            lo = lo.min(a);
            hi = hi.max(a);
            any = true;
        }
        any.then_some((lo, hi))
    }

    /// Every address in raw-id order.
    pub fn addresses(&self) -> Box<dyn Iterator<Item = u64> + '_> {
        let classes = self.class_addresses.as_ref().iter().copied();
        match &self.perm {
            None => Box::new(classes.chain(self.bitmap.iter()).chain(std::iter::once(0))),
            Some(p) => Box::new(
                classes
                    .chain(
                        p.rank
                            .as_ref()
                            .iter()
                            .map(|&r| self.bitmap.select(r).unwrap_or(0)),
                    )
                    .chain(std::iter::once(0)),
            ),
        }
    }

    /// Bytes held by the index.
    pub fn heap_bytes(&self) -> u64 {
        let perm = self.perm.as_ref().map_or(0, |p| {
            (p.file_index.as_ref().len() + p.rank.as_ref().len()) * 4
        });
        self.bitmap
            .heap_bytes()
            .saturating_add(self.classes.heap_bytes())
            .saturating_add(
                u64::try_from(perm + self.class_addresses.as_ref().len() * 8).unwrap_or(0),
            )
    }
}

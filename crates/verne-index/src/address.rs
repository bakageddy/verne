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

use std::collections::BTreeMap;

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

/// Chunk bitmaps of the addresses one unit saw, built while walking it.
#[derive(Debug)]
pub(crate) struct FragmentBuilder {
    shift: u32,
    words: usize,
    chunks: Vec<(u64, Box<[u64]>)>,
    /// Index into `chunks` of the chunk the last address fell in.
    current: usize,
    pub(crate) duplicates: u64,
}

impl FragmentBuilder {
    pub(crate) fn new(shift: u32) -> Self {
        Self {
            shift,
            words: chunk_words(shift),
            chunks: Vec::new(),
            current: usize::MAX,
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
        if let Some(i) = self.chunks.iter().position(|c| c.0 == key) {
            self.current = i;
        } else {
            self.chunks
                .push((key, vec![0u64; self.words].into_boxed_slice()));
            self.current = self.chunks.len() - 1;
        }
    }

    pub(crate) fn take(&mut self) -> Vec<(u64, Box<[u64]>)> {
        self.current = usize::MAX;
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
}

/// How chunk keys (`address >> 20`) map to chunk indices.
#[derive(Debug, Clone)]
enum Directory {
    /// `table[key - min_key]` is the chunk index, `u32::MAX` when absent.
    Direct { min_key: u64, table: Vec<u32> },
    /// Chunk keys are far apart: binary search in the sorted keys.
    Sorted,
}

/// Sparse address bitmap with a rank directory: the set of non-class object addresses.
#[derive(Debug, Clone)]
pub struct AddressBitmap {
    shift: u32,
    words_per_chunk: usize,
    /// Sorted chunk keys.
    keys: Vec<u64>,
    dir: Directory,
    /// All chunk bitmaps back to back, starting at `bits[base]`, which is cache-line aligned.
    bits: Vec<u64>,
    base: usize,
    /// Per block of eight words: set bits before the block, and the set bits before each of
    /// words 1..8 within the block, 9 bits each (rank9 layout: one popcount per lookup).
    block_rank: Vec<[u64; 2]>,
    len: u32,
}

impl AddressBitmap {
    /// Builds the bitmap from merged chunks.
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
        let dir = match (keys.first(), keys.last()) {
            (Some(&lo), Some(&hi)) if hi - lo <= 4 * keys.len() as u64 + 4096 => {
                let span = usize::try_from(hi - lo + 1).unwrap_or(0);
                let mut table = vec![u32::MAX; span];
                for (i, &k) in keys.iter().enumerate() {
                    if let Some(slot) = table.get_mut(usize::try_from(k - lo).unwrap_or(usize::MAX))
                    {
                        *slot = u32::try_from(i).unwrap_or(u32::MAX);
                    }
                }
                Directory::Direct { min_key: lo, table }
            }
            _ => Directory::Sorted,
        };
        Ok(Self {
            shift,
            words_per_chunk,
            keys,
            dir,
            bits,
            base,
            block_rank,
            len,
        })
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
        self.keys.len()
    }

    /// Granule size in bytes (`1 << shift`).
    pub const fn granule(&self) -> u64 {
        1 << self.shift
    }

    /// Heap bytes held.
    pub fn heap_bytes(&self) -> u64 {
        let dir = match &self.dir {
            Directory::Direct { table, .. } => table.len() * 4,
            Directory::Sorted => 0,
        };
        u64::try_from(self.bits.len() * 8 + self.block_rank.len() * 16 + self.keys.len() * 8 + dir)
            .unwrap_or(u64::MAX)
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn chunk_index(&self, key: u64) -> Option<usize> {
        match &self.dir {
            Directory::Direct { min_key, table } => {
                let i = key.wrapping_sub(*min_key);
                if i >= table.len() as u64 {
                    return None;
                }
                // `i` is below the table length, so it fits a usize.
                let c = *table.get(i as usize)?;
                (c != u32::MAX).then_some(c as usize)
            }
            Directory::Sorted => self.keys.binary_search(&key).ok(),
        }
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
        let word = *self.bits.get(w)?;
        if (word >> b) & 1 == 0 {
            return None;
        }
        let [abs, packed] = *self.block_rank.get(block)?;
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
            verne_store::hint::prefetch_read(&self.bits, w);
            verne_store::hint::prefetch_read(&self.block_rank, block);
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
        let block = self
            .block_rank
            .partition_point(|e| e[0] <= r)
            .checked_sub(1)?;
        let mut left = r - self.block_rank.get(block)?[0];
        let start = block * BLOCK_WORDS;
        for rel in start..start + BLOCK_WORDS {
            let mut word = *self.bits.get(self.base + rel)?;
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
        let key = self.keys.get(chunk).copied().unwrap_or(0);
        (key << CHUNK_SHIFT) | ((word_in_chunk * 64 + u64::from(bit_in_word)) << self.shift)
    }

    /// All addresses in ascending order (rank order).
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        let total = self.keys.len() * self.words_per_chunk;
        self.bits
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
pub struct ClassAddressMap {
    keys: Vec<u64>,
    values: Vec<u32>,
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

    /// Class index of the class object at `addr`.
    #[inline]
    pub fn get(&self, addr: u64) -> Option<u32> {
        if addr == 0 {
            return self.zero;
        }
        let mut s = hash(addr, self.mask);
        loop {
            let k = *self.keys.get(s)?;
            if k == addr {
                return self.values.get(s).copied();
            }
            if k == 0 {
                return None;
            }
            s = (s + 1) & self.mask;
        }
    }

    pub fn heap_bytes(&self) -> u64 {
        u64::try_from(self.keys.len() * 12).unwrap_or(u64::MAX)
    }
}

/// Rank → file order, for dumps whose objects are not in ascending address order.
#[derive(Debug, Clone)]
pub(crate) struct Permutation {
    /// `file_index[rank]`: position in file order of the object with that rank.
    pub(crate) file_index: Vec<u32>,
    /// `rank[file index]`, for raw id → address.
    pub(crate) rank: Vec<u32>,
}

/// Address → raw id and back, for every object of the dump.
///
/// Raw ids: class objects `0..classes` (class table order), non-class objects
/// `classes..classes + n` in file order, then the synthetic system class loader (address 0).
#[derive(Debug, Clone)]
pub struct AddressIndex {
    pub(crate) bitmap: AddressBitmap,
    pub(crate) perm: Option<Permutation>,
    pub(crate) classes: ClassAddressMap,
    /// Addresses of the class objects by class index.
    pub(crate) class_addresses: Vec<u64>,
    pub(crate) class_count: u32,
}

impl AddressIndex {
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

    pub const fn bitmap(&self) -> &AddressBitmap {
        &self.bitmap
    }

    /// Raw id of the object at `addr`; `None` for 0 (null) and addresses that are not objects.
    #[inline]
    pub fn raw_id(&self, addr: u64) -> Option<u32> {
        if let Some(r) = self.bitmap.rank(addr) {
            let file = match &self.perm {
                None => r,
                Some(p) => *p.file_index.get(usize::try_from(r).ok()?)?,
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
            return self.class_addresses.get(usize::try_from(id).ok()?).copied();
        }
        let file = id - self.class_count;
        if file == self.bitmap.len {
            return Some(0);
        }
        let rank = match &self.perm {
            None => file,
            Some(p) => *p.rank.get(usize::try_from(file).ok()?)?,
        };
        self.bitmap.select(rank)
    }

    /// Lowest and highest object address in the dump (class objects included, the synthetic
    /// loader excluded); `None` when there are no objects.
    pub fn address_range(&self) -> Option<(u64, u64)> {
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        let mut any = false;
        for a in self.class_addresses.iter().copied().chain(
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
        let classes = self.class_addresses.iter().copied();
        match &self.perm {
            None => Box::new(classes.chain(self.bitmap.iter()).chain(std::iter::once(0))),
            Some(p) => Box::new(
                classes
                    .chain(p.rank.iter().map(|&r| self.bitmap.select(r).unwrap_or(0)))
                    .chain(std::iter::once(0)),
            ),
        }
    }

    /// Heap bytes held by the index.
    pub fn heap_bytes(&self) -> u64 {
        let perm = self
            .perm
            .as_ref()
            .map_or(0, |p| (p.file_index.len() + p.rank.len()) * 4);
        self.bitmap
            .heap_bytes()
            .saturating_add(self.classes.heap_bytes())
            .saturating_add(u64::try_from(perm + self.class_addresses.len() * 8).unwrap_or(0))
    }
}

//! Fingerprints of heap dumps: which index folder belongs to which dump.
//!
//! A fingerprint is the dump's length, its modification time, and an XXH3 hash of its first
//! and last mebibyte (read through [`DumpSource`], so it works the same for files and for
//! in-memory dumps). Hashing the whole dump would take seconds on a large one; the two ends
//! hold the header, the string table start and the last heap segment, which is enough to tell
//! dumps apart in practice, together with the length and time. A change in the middle of the
//! file only is not detected (see the tests).
//!
//! The folder name is the XXH3-128 of those parts and [`INDEX_FORMAT_VERSION`], as 32 hex
//! digits, so a new format never reuses an old folder. XXH3 has a frozen specification, so
//! names are stable across crate versions and targets.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{DumpSource, StoreError};

/// Version of the on-disk index format. Bump on any change to the files or their meaning.
///
/// 2: the graph stage has `obj.checkpoints` (see `docs/index-format.md`). The version is part
/// of the folder name, so an index of an older version is never opened by this build: the
/// dump is indexed again into a new folder, and the old one is left to `verne cache gc`.
pub const INDEX_FORMAT_VERSION: u32 = 2;

/// Bytes hashed at each end of the dump.
pub const EDGE_BYTES: u64 = 1 << 20;

/// Identity of a dump for index lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    len: u64,
    modified_ns: i64,
    edges_hash: u64,
    format_version: u32,
}

/// Nanoseconds since the Unix epoch (negative before it), saturating outside about
/// 1678..2262.
pub fn unix_nanos(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

impl Fingerprint {
    /// Fingerprints `source`, whose modification time is `modified`.
    pub fn compute<S: DumpSource + ?Sized>(
        source: &S,
        modified: SystemTime,
    ) -> Result<Self, StoreError> {
        let len = source.len();
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        let head = 0..len.min(EDGE_BYTES);
        let tail = len.saturating_sub(EDGE_BYTES)..len;
        if let Some(bytes) = source.as_slice() {
            // Mapped or in memory: hash the bytes where they are.
            for range in [head, tail] {
                let r = usize::try_from(range.start).unwrap_or(usize::MAX)
                    ..usize::try_from(range.end).unwrap_or(usize::MAX);
                hasher.update(bytes.get(r).ok_or(StoreError::OutOfRange {
                    offset: range.start,
                    len: range.end - range.start,
                    source_len: len,
                })?);
            }
            return Ok(Self {
                len,
                modified_ns: unix_nanos(modified),
                edges_hash: hasher.digest(),
                format_version: INDEX_FORMAT_VERSION,
            });
        }
        // Positional reads go through a buffer because `DumpSource` copies into the caller's
        // memory; 256 KiB keeps it to 8 reads while staying small.
        let mut buf = vec![0u8; 256 << 10];
        for range in [head, tail] {
            let mut at = range.start;
            while at < range.end {
                let n = usize::try_from((range.end - at).min(buf.len() as u64)).unwrap_or(0);
                let chunk = buf.get_mut(..n).unwrap_or_default();
                source.read_exact_at(at, chunk)?;
                hasher.update(chunk);
                at += n as u64;
            }
        }
        Ok(Self {
            len,
            modified_ns: unix_nanos(modified),
            edges_hash: hasher.digest(),
            format_version: INDEX_FORMAT_VERSION,
        })
    }

    /// Fingerprints a dump file, using the modification time taken when it was opened (the
    /// Unix epoch where the platform reports none).
    #[cfg(not(target_family = "wasm"))]
    pub fn of_file(source: &crate::FileSource) -> Result<Self, StoreError> {
        Self::compute(source, source.modified().unwrap_or(UNIX_EPOCH))
    }

    /// Length of the dump in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the dump is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Modification time of the dump, in nanoseconds since the Unix epoch.
    pub fn modified_unix_nanos(&self) -> i64 {
        self.modified_ns
    }

    /// The folder name: 32 lowercase hex digits.
    pub fn folder_name(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = [0u8; 28];
        let fields: [&[u8]; 4] = [
            &self.format_version.to_le_bytes(),
            &self.len.to_le_bytes(),
            &self.modified_ns.to_le_bytes(),
            &self.edges_hash.to_le_bytes(),
        ];
        let mut at = 0;
        for field in fields {
            if let Some(dst) = parts.get_mut(at..at + field.len()) {
                dst.copy_from_slice(field);
            }
            at += field.len();
        }
        write!(f, "{:032x}", xxhash_rust::xxh3::xxh3_128(&parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemorySource;
    use std::time::Duration;

    fn fp(data: &[u8], secs: u64) -> Fingerprint {
        let t = UNIX_EPOCH + Duration::from_secs(secs);
        Fingerprint::compute(&MemorySource::new(data.to_vec()), t).unwrap()
    }

    /// A source with positional reads only.
    struct Positional(MemorySource);

    impl DumpSource for Positional {
        fn len(&self) -> u64 {
            self.0.len()
        }
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
            self.0.read_exact_at(offset, buf)
        }
    }

    #[test]
    fn slices_and_positional_reads_give_one_fingerprint() {
        for n in [0usize, 10, 1 << 20, (1 << 20) + 1, 3 << 20] {
            let data: Vec<u8> = (0..n).map(|i| u8::try_from(i % 249).unwrap()).collect();
            let mem = MemorySource::new(data);
            assert!(mem.as_slice().is_some());
            let t = UNIX_EPOCH + Duration::from_secs(5);
            let a = Fingerprint::compute(&mem, t).unwrap();
            let b = Fingerprint::compute(&Positional(mem.clone()), t).unwrap();
            assert_eq!(a, b, "{n} bytes");
        }
    }

    #[test]
    fn fingerprints_track_length_time_and_both_ends() {
        let data: Vec<u8> = (0..5u32 << 20).map(|i| (i % 253) as u8).collect();
        let base = fp(&data, 1000);
        assert_eq!(base, fp(&data, 1000));
        assert_eq!(base.folder_name(), fp(&data, 1000).folder_name());
        assert_eq!(base.folder_name().len(), 32);
        assert_eq!(base.len(), 5 << 20);
        assert_eq!(base.modified_unix_nanos(), 1_000_000_000_000);

        let mut names = vec![base.folder_name()];
        names.push(fp(&data[..data.len() - 1], 1000).folder_name());
        names.push(fp(&data, 1001).folder_name());
        for at in [0, (1 << 20) - 1, data.len() - (1 << 20), data.len() - 1] {
            let mut d = data.clone();
            d[at] ^= 1;
            names.push(fp(&d, 1000).folder_name());
        }
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");

        // Outside the two hashed mebibytes only the length and time count.
        let mut d = data.clone();
        d[2 << 20] ^= 1;
        assert_eq!(fp(&d, 1000), base);
    }

    #[test]
    fn small_and_empty_dumps_fingerprint() {
        assert!(fp(&[], 0).is_empty());
        assert_ne!(fp(&[1, 2, 3], 0), fp(&[1, 2, 4], 0));
        let before_epoch = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(unix_nanos(before_epoch), -1_000_000_000);
    }
}

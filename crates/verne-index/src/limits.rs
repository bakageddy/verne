//! Size caps for tables whose size a dump can drive far beyond its own.
//!
//! Most of what the indexer builds grows with the bytes of the dump (objects, references). The
//! address index grows with the number of distinct 1 MiB address ranges holding an object,
//! which a small dump can make huge (`address`:
//! [`IndexError::AddressIndexTooLarge`](crate::IndexError::AddressIndexTooLarge)). It may take
//! at most [`size_cap`] bytes, checked before the memory is allocated.

/// Smallest [`size_cap`]: 64 MiB.
pub const MIN_SIZE_CAP: u64 = 64 << 20;

/// The most bytes a capped table may take for a dump of `file_len` bytes:
/// `max(file_len, 64 MiB)`.
pub fn size_cap(file_len: u64) -> u64 {
    file_len.max(MIN_SIZE_CAP)
}

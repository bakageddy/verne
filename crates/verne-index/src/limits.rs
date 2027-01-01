//! Size caps for tables whose size a dump can drive far beyond its own.
//!
//! Most of what the indexer builds grows with the bytes of the dump (objects, references). Two
//! tables can grow with something a small dump can make huge:
//!
//! - the address index, with the number of distinct 1 MiB address ranges holding an object
//!   (`address`: [`IndexError::AddressIndexTooLarge`](crate::IndexError::AddressIndexTooLarge));
//! - the class layout table, with hierarchy depth times reference fields (`ClassTable`:
//!   [`IndexError::ClassLayoutTooLarge`](crate::IndexError::ClassLayoutTooLarge)).
//!
//! Each may take at most [`size_cap`] bytes, checked before the memory is allocated.

/// Smallest [`size_cap`]: 64 MiB.
pub const MIN_SIZE_CAP: u64 = 64 << 20;

/// The most bytes either capped table may take for a dump of `file_len` bytes:
/// `max(file_len, 64 MiB)`.
pub fn size_cap(file_len: u64) -> u64 {
    file_len.max(MIN_SIZE_CAP)
}

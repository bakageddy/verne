//! The encoding of the index's small tables (`tables`, `full.tables`): a compact binary
//! format, little-endian, written and read field by field.
//!
//! ```text
//! magic "VRNT" | kind u32 (1 graph, 2 full) | version u32 | fields in a fixed order
//! ```
//!
//! Why not JSON or a serde format: the tables hold tens of thousands of class records (25,000
//! classes and 200,000 field declarations on a 2.7 GB dump); JSON would be several times
//! larger and slower to decode, and a serde binary format would need a new dependency and
//! `Serialize` on the parser's types, which has no dependencies on purpose. This encoding is
//! about 100 lines, deterministic (the same tables give the same bytes, so a stage built twice
//! is identical), and versioned: `version` is bumped with any change, and readers refuse
//! other versions (the index is then rebuilt).
//!
//! Decoding never panics: every read is checked, and lengths are bounded by the bytes left,
//! so a damaged blob is an error, not a huge allocation.

use crate::error::IndexError;

pub(crate) const MAGIC: &[u8; 4] = b"VRNT";

/// Appends fields to a buffer.
#[derive(Debug, Default)]
pub(crate) struct Enc {
    pub(crate) buf: Vec<u8>,
}

impl Enc {
    pub(crate) fn new(kind: u32, version: u32) -> Self {
        let mut e = Self::default();
        e.buf.extend_from_slice(MAGIC);
        e.u32(kind);
        e.u32(version);
        e
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn opt_u32(&mut self, v: Option<u32>) {
        self.bool(v.is_some());
        self.u32(v.unwrap_or(0));
    }

    pub(crate) fn opt_u64(&mut self, v: Option<u64>) {
        self.bool(v.is_some());
        self.u64(v.unwrap_or(0));
    }

    /// A count (of elements that follow).
    pub(crate) fn len(&mut self, n: usize) {
        self.u64(n as u64);
    }

    pub(crate) fn str(&mut self, s: &str) {
        self.len(s.len());
        self.buf.extend_from_slice(s.as_bytes());
    }

    pub(crate) fn u32s(&mut self, v: &[u32]) {
        self.len(v.len());
        for &x in v {
            self.u32(x);
        }
    }

    pub(crate) fn u64s(&mut self, v: &[u64]) {
        self.len(v.len());
        for &x in v {
            self.u64(x);
        }
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Reads fields back, checking every step.
#[derive(Debug)]
pub(crate) struct Dec<'a> {
    data: &'a [u8],
}

const fn bad() -> IndexError {
    IndexError::BadIndex("table encoding")
}

impl<'a> Dec<'a> {
    /// Checks the magic, kind and version.
    pub(crate) fn new(data: &'a [u8], kind: u32, version: u32) -> Result<Self, IndexError> {
        let mut d = Self { data };
        if d.take(4)? != MAGIC || d.u32()? != kind {
            return Err(bad());
        }
        if d.u32()? != version {
            return Err(IndexError::BadIndex("table version"));
        }
        Ok(d)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], IndexError> {
        let (head, rest) = self.data.split_at_checked(n).ok_or_else(bad)?;
        self.data = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], IndexError> {
        self.take(N)?.try_into().map_err(|_| bad())
    }

    pub(crate) fn u8(&mut self) -> Result<u8, IndexError> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn bool(&mut self) -> Result<bool, IndexError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(bad()),
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32, IndexError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn i32(&mut self) -> Result<i32, IndexError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, IndexError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(crate) fn opt_u32(&mut self) -> Result<Option<u32>, IndexError> {
        let some = self.bool()?;
        let v = self.u32()?;
        Ok(some.then_some(v))
    }

    pub(crate) fn opt_u64(&mut self) -> Result<Option<u64>, IndexError> {
        let some = self.bool()?;
        let v = self.u64()?;
        Ok(some.then_some(v))
    }

    /// A count of elements of at least `min_bytes` each, bounded by the bytes left.
    pub(crate) fn len(&mut self, min_bytes: usize) -> Result<usize, IndexError> {
        let n = usize::try_from(self.u64()?).map_err(|_| bad())?;
        if n.saturating_mul(min_bytes.max(1)) > self.data.len() {
            return Err(bad());
        }
        Ok(n)
    }

    /// A string, borrowed from the blob.
    pub(crate) fn str(&mut self) -> Result<&'a str, IndexError> {
        let n = self.len(1)?;
        std::str::from_utf8(self.take(n)?).map_err(|_| bad())
    }

    pub(crate) fn u32s(&mut self) -> Result<Vec<u32>, IndexError> {
        let n = self.len(4)?;
        (0..n).map(|_| self.u32()).collect()
    }

    pub(crate) fn u64s(&mut self) -> Result<Vec<u64>, IndexError> {
        let n = self.len(8)?;
        (0..n).map(|_| self.u64()).collect()
    }

    /// Checks that nothing is left.
    pub(crate) fn end(self) -> Result<(), IndexError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(bad())
        }
    }
}

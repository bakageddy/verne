//! The file header: `JAVA PROFILE 1.0.x\0`, identifier size, timestamp.

use crate::error::{Error, ErrorKind, Result, len_u64};
use crate::reader::Reader;

/// Size of object and string identifiers in the dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdSize {
    U4,
    U8,
}

impl IdSize {
    /// Identifier size in bytes.
    pub const fn bytes(self) -> u64 {
        match self {
            Self::U4 => 4,
            Self::U8 => 8,
        }
    }

    /// Identifier size in bytes, for in-memory slice arithmetic.
    pub const fn bytes_usize(self) -> usize {
        match self {
            Self::U4 => 4,
            Self::U8 => 8,
        }
    }

    pub const fn from_u32(n: u32) -> Option<Self> {
        match n {
            4 => Some(Self::U4),
            8 => Some(Self::U8),
            _ => None,
        }
    }
}

/// HPROF format version, from the format string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Version {
    /// `JAVA PROFILE 1.0.1`
    V1_0_1,
    /// `JAVA PROFILE 1.0.2` (written by `HotSpot`, with `HEAP_DUMP_SEGMENT` records)
    V1_0_2,
    /// `JAVA PROFILE 1.0.3` (Android)
    V1_0_3,
}

impl Version {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1_0_1 => "JAVA PROFILE 1.0.1",
            Self::V1_0_2 => "JAVA PROFILE 1.0.2",
            Self::V1_0_3 => "JAVA PROFILE 1.0.3",
        }
    }
}

/// The parsed file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: Version,
    pub id_size: IdSize,
    /// Milliseconds since the Unix epoch when the dump was written.
    pub timestamp_ms: u64,
}

const MAGIC_PREFIX: &[u8] = b"JAVA PROFILE 1.0.";
/// Longest format string we look at before giving up on finding the NUL.
const MAX_FORMAT_LEN: usize = 32;

/// Parses the header. Returns it with its length in bytes (where the first record starts).
pub fn parse_header(data: &[u8]) -> Result<(Header, usize)> {
    let window = data.get(..MAX_FORMAT_LEN).unwrap_or(data);
    let Some(nul) = window.iter().position(|&b| b == 0) else {
        // A short input that matches so far is a truncated header, anything else is not HPROF.
        let could_be_prefix = MAGIC_PREFIX.starts_with(window) || window.starts_with(MAGIC_PREFIX);
        return Err(if window.len() < MAX_FORMAT_LEN && could_be_prefix {
            Error::new(
                ErrorKind::UnexpectedEof {
                    needed: len_u64(window.len()).saturating_add(1),
                },
                0,
            )
        } else {
            Error::new(ErrorKind::BadMagic, 0)
        });
    };
    let (format, after_format) = data.split_at_checked(nul).unwrap_or((data, &[]));
    let Some(suffix) = format.strip_prefix(MAGIC_PREFIX) else {
        return Err(Error::new(ErrorKind::BadMagic, 0));
    };
    let version = match suffix {
        b"1" => Version::V1_0_1,
        b"2" => Version::V1_0_2,
        b"3" => Version::V1_0_3,
        _ => return Err(Error::new(ErrorKind::UnsupportedVersion, 0)),
    };
    // Skip the NUL.
    let mut r = Reader::new(after_format);
    let base = len_u64(nul);
    r.u1().map_err(|e| e.rebased(base))?;
    let raw_id = r.u4().map_err(|e| e.rebased(base))?;
    let id_size = IdSize::from_u32(raw_id)
        .ok_or_else(|| Error::new(ErrorKind::InvalidIdSize(raw_id), base.saturating_add(1)))?;
    // Two big-endian u4 words (high, low) are one big-endian u8.
    let timestamp_ms = r.u8().map_err(|e| e.rebased(base))?;
    let len = nul
        .checked_add(r.pos())
        .ok_or(Error::new(ErrorKind::LengthOverflow, 0))?;
    Ok((
        Header {
            version,
            id_size,
            timestamp_ms,
        },
        len,
    ))
}

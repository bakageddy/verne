//! Parse errors. Hand-written so this crate keeps zero dependencies.

use core::fmt;

/// What went wrong while parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The input ended early: `needed` bytes were wanted starting at the error offset.
    UnexpectedEof { needed: u64 },
    /// The file does not start with `JAVA PROFILE 1.0.`.
    BadMagic,
    /// The format string is `JAVA PROFILE 1.0.x` with an `x` other than 1, 2 or 3.
    UnsupportedVersion,
    /// The identifier size is neither 4 nor 8.
    InvalidIdSize(u32),
    /// A heap dump sub-record tag that is neither standard nor a known Android extension.
    UnknownSubRecordTag(u8),
    /// A basic type code outside the HPROF set (or `object` where only primitives are allowed).
    InvalidBasicType(u8),
    /// A record body whose length does not match its contents.
    InvalidRecordLength { tag: u8, len: u64 },
    /// A length computed from the input does not fit in `u64` or `usize`.
    LengthOverflow,
}

/// A parse error at a byte offset.
///
/// The offset is relative to the slice handed to the parser. Callers that parse a window of a
/// larger file rebase it with [`Error::rebased`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub offset: u64,
}

impl Error {
    pub const fn new(kind: ErrorKind, offset: u64) -> Self {
        Self { kind, offset }
    }

    /// The same error with `base` added to its offset (saturating).
    #[must_use]
    pub const fn rebased(self, base: u64) -> Self {
        Self {
            kind: self.kind,
            offset: self.offset.saturating_add(base),
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnexpectedEof { needed } => {
                write!(f, "unexpected end of input ({needed} bytes needed)")
            }
            Self::BadMagic => f.write_str("not an HPROF file (bad format string)"),
            Self::UnsupportedVersion => f.write_str("unsupported HPROF version"),
            Self::InvalidIdSize(n) => write!(f, "invalid identifier size {n}"),
            Self::UnknownSubRecordTag(t) => write!(f, "unknown heap dump sub-record tag 0x{t:02x}"),
            Self::InvalidBasicType(t) => write!(f, "invalid basic type {t}"),
            Self::InvalidRecordLength { tag, len } => {
                write!(f, "record 0x{tag:02x} has inconsistent length {len}")
            }
            Self::LengthOverflow => f.write_str("length overflows"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at offset {}", self.kind, self.offset)
    }
}

impl std::error::Error for Error {}

/// Result alias for this crate.
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// `usize` to `u64` without a cast lint; lossless on every supported target.
pub(crate) fn len_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

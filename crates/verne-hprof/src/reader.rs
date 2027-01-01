//! Bounds-checked big-endian cursor over a byte slice. Every read returns `Err` at the end of
//! input; nothing here indexes, panics or does unchecked arithmetic.

use crate::error::{Error, ErrorKind, Result, len_u64};
use crate::header::IdSize;

#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
    /// Length of the original slice, so positions can be reported.
    total: usize,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(data: &'a [u8]) -> Self {
        Self {
            rest: data,
            total: data.len(),
        }
    }

    /// Position within the original slice.
    pub(crate) const fn pos(&self) -> usize {
        // `rest` is always a suffix of the original slice, so this never wraps.
        self.total.wrapping_sub(self.rest.len())
    }

    pub(crate) fn pos_u64(&self) -> u64 {
        len_u64(self.pos())
    }

    pub(crate) const fn remaining(&self) -> &'a [u8] {
        self.rest
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    pub(crate) fn eof(&self, needed: u64) -> Error {
        Error::new(ErrorKind::UnexpectedEof { needed }, self.pos_u64())
    }

    pub(crate) fn err(&self, kind: ErrorKind) -> Error {
        Error::new(kind, self.pos_u64())
    }

    #[inline]
    pub(crate) fn array<const N: usize>(&mut self) -> Result<&'a [u8; N]> {
        match self.rest.split_first_chunk::<N>() {
            Some((head, tail)) => {
                self.rest = tail;
                Ok(head)
            }
            None => Err(self.eof(len_u64(N))),
        }
    }

    #[inline]
    pub(crate) fn u1(&mut self) -> Result<u8> {
        self.array::<1>().map(|b| u8::from_be_bytes(*b))
    }

    #[inline]
    pub(crate) fn u2(&mut self) -> Result<u16> {
        self.array::<2>().map(|b| u16::from_be_bytes(*b))
    }

    #[inline]
    pub(crate) fn u4(&mut self) -> Result<u32> {
        self.array::<4>().map(|b| u32::from_be_bytes(*b))
    }

    #[inline]
    pub(crate) fn u8(&mut self) -> Result<u64> {
        self.array::<8>().map(|b| u64::from_be_bytes(*b))
    }

    #[inline]
    pub(crate) fn id(&mut self, id_size: IdSize) -> Result<u64> {
        match id_size {
            IdSize::U4 => self.u4().map(u64::from),
            IdSize::U8 => self.u8(),
        }
    }

    /// Takes `n` bytes.
    #[inline]
    pub(crate) fn bytes(&mut self, n: u64) -> Result<&'a [u8]> {
        let split = usize::try_from(n)
            .ok()
            .and_then(|k| self.rest.split_at_checked(k));
        match split {
            Some((head, tail)) => {
                self.rest = tail;
                Ok(head)
            }
            None => Err(self.eof(n)),
        }
    }

    /// Takes `count * size` bytes, with overflow checked.
    #[inline]
    pub(crate) fn bytes_times(&mut self, count: u64, size: u64) -> Result<&'a [u8]> {
        match count.checked_mul(size) {
            Some(n) => self.bytes(n),
            None => Err(self.err(ErrorKind::LengthOverflow)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_big_endian_and_stops_at_end() {
        let mut r = Reader::new(&[0, 1, 0, 0, 0, 2, 9]);
        assert_eq!(r.u2(), Ok(1));
        assert_eq!(r.u4(), Ok(2));
        assert_eq!(r.pos(), 6);
        let e = r.u4().unwrap_err();
        assert_eq!(e.kind, ErrorKind::UnexpectedEof { needed: 4 });
        assert_eq!(e.offset, 6);
        assert_eq!(r.u1(), Ok(9));
        assert!(r.is_empty());
        assert!(r.bytes(u64::MAX).is_err());
        assert!(r.bytes_times(u64::MAX, 2).is_err());
    }
}

//! Basic types, values and identifier slices.

use crate::error::{Error, ErrorKind, Result, len_u64};
use crate::header::IdSize;
use crate::reader::Reader;

/// HPROF basic type codes, used for fields, statics, constants and primitive arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum BasicType {
    Object = 2,
    Boolean = 4,
    Char = 5,
    Float = 6,
    Double = 7,
    Byte = 8,
    Short = 9,
    Int = 10,
    Long = 11,
}

impl BasicType {
    /// All types, in code order.
    pub const ALL: [Self; 9] = [
        Self::Object,
        Self::Boolean,
        Self::Char,
        Self::Float,
        Self::Double,
        Self::Byte,
        Self::Short,
        Self::Int,
        Self::Long,
    ];

    /// The eight primitive types, in code order.
    pub const PRIMITIVES: [Self; 8] = [
        Self::Boolean,
        Self::Char,
        Self::Float,
        Self::Double,
        Self::Byte,
        Self::Short,
        Self::Int,
        Self::Long,
    ];

    pub const fn from_u8(code: u8) -> Option<Self> {
        Some(match code {
            2 => Self::Object,
            4 => Self::Boolean,
            5 => Self::Char,
            6 => Self::Float,
            7 => Self::Double,
            8 => Self::Byte,
            9 => Self::Short,
            10 => Self::Int,
            11 => Self::Long,
            _ => return None,
        })
    }

    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Size in bytes of one value of this type.
    pub const fn size(self, id_size: IdSize) -> u8 {
        match self {
            Self::Object => match id_size {
                IdSize::U4 => 4,
                IdSize::U8 => 8,
            },
            Self::Boolean | Self::Byte => 1,
            Self::Char | Self::Short => 2,
            Self::Float | Self::Int => 4,
            Self::Double | Self::Long => 8,
        }
    }

    /// Dense index 0..9 in code order, for per-type tables.
    pub const fn index(self) -> usize {
        match self {
            Self::Object => 0,
            Self::Boolean => 1,
            Self::Char => 2,
            Self::Float => 3,
            Self::Double => 4,
            Self::Byte => 5,
            Self::Short => 6,
            Self::Int => 7,
            Self::Long => 8,
        }
    }

    /// Java name of the type (`boolean`, `int`, ...; `object` for references).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Boolean => "boolean",
            Self::Char => "char",
            Self::Float => "float",
            Self::Double => "double",
            Self::Byte => "byte",
            Self::Short => "short",
            Self::Int => "int",
            Self::Long => "long",
        }
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Result<Self> {
        let at = r.pos_u64();
        let code = r.u1()?;
        Self::from_u8(code).ok_or(Error::new(ErrorKind::InvalidBasicType(code), at))
    }
}

/// One decoded value (static field, constant pool entry or instance field).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Object(u64),
    Boolean(bool),
    Char(u16),
    Float(f32),
    Double(f64),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
}

impl Value {
    pub const fn basic_type(&self) -> BasicType {
        match self {
            Self::Object(_) => BasicType::Object,
            Self::Boolean(_) => BasicType::Boolean,
            Self::Char(_) => BasicType::Char,
            Self::Float(_) => BasicType::Float,
            Self::Double(_) => BasicType::Double,
            Self::Byte(_) => BasicType::Byte,
            Self::Short(_) => BasicType::Short,
            Self::Int(_) => BasicType::Int,
            Self::Long(_) => BasicType::Long,
        }
    }

    /// Decodes a value of type `ty` from the front of `data`, returning it and the rest.
    pub fn decode(ty: BasicType, data: &[u8], id_size: IdSize) -> Result<(Self, &[u8])> {
        let mut r = Reader::new(data);
        let v = Self::read(ty, &mut r, id_size)?;
        Ok((v, r.remaining()))
    }

    pub(crate) fn read(ty: BasicType, r: &mut Reader<'_>, id_size: IdSize) -> Result<Self> {
        Ok(match ty {
            BasicType::Object => Self::Object(r.id(id_size)?),
            BasicType::Boolean => Self::Boolean(r.u1()? != 0),
            BasicType::Char => Self::Char(r.u2()?),
            BasicType::Float => Self::Float(f32::from_bits(r.u4()?)),
            BasicType::Double => Self::Double(f64::from_bits(r.u8()?)),
            BasicType::Byte => Self::Byte(i8::from_be_bytes(*r.array::<1>()?)),
            BasicType::Short => Self::Short(i16::from_be_bytes(*r.array::<2>()?)),
            BasicType::Int => Self::Int(i32::from_be_bytes(*r.array::<4>()?)),
            BasicType::Long => Self::Long(i64::from_be_bytes(*r.array::<8>()?)),
        })
    }
}

/// A borrowed run of identifiers (object array elements, stack trace frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdSlice<'a> {
    bytes: &'a [u8],
    id_size: IdSize,
}

impl<'a> IdSlice<'a> {
    /// Wraps `bytes`; a trailing partial identifier is ignored.
    pub const fn new(bytes: &'a [u8], id_size: IdSize) -> Self {
        Self { bytes, id_size }
    }

    /// Number of identifiers.
    pub const fn len(&self) -> usize {
        match self.id_size {
            IdSize::U4 => self.bytes.len() / 4,
            IdSize::U8 => self.bytes.len() / 8,
        }
    }

    pub fn len_u64(&self) -> u64 {
        len_u64(self.len())
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn id_size(&self) -> IdSize {
        self.id_size
    }

    /// The raw big-endian bytes.
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn get(&self, index: usize) -> Option<u64> {
        match self.id_size {
            IdSize::U4 => {
                let start = index.checked_mul(4)?;
                let chunk = self.bytes.get(start..)?.first_chunk::<4>()?;
                Some(u64::from(u32::from_be_bytes(*chunk)))
            }
            IdSize::U8 => {
                let start = index.checked_mul(8)?;
                let chunk = self.bytes.get(start..)?.first_chunk::<8>()?;
                Some(u64::from_be_bytes(*chunk))
            }
        }
    }

    pub fn iter(&self) -> IdIter<'a> {
        IdIter {
            rest: self.bytes,
            id_size: self.id_size,
        }
    }
}

impl<'a> IntoIterator for IdSlice<'a> {
    type Item = u64;
    type IntoIter = IdIter<'a>;
    fn into_iter(self) -> IdIter<'a> {
        self.iter()
    }
}

impl<'a> IntoIterator for &IdSlice<'a> {
    type Item = u64;
    type IntoIter = IdIter<'a>;
    fn into_iter(self) -> IdIter<'a> {
        self.iter()
    }
}

/// Iterator over an [`IdSlice`].
#[derive(Debug, Clone)]
pub struct IdIter<'a> {
    rest: &'a [u8],
    id_size: IdSize,
}

impl Iterator for IdIter<'_> {
    type Item = u64;

    #[inline]
    fn next(&mut self) -> Option<u64> {
        match self.id_size {
            IdSize::U4 => {
                let (head, tail) = self.rest.split_first_chunk::<4>()?;
                self.rest = tail;
                Some(u64::from(u32::from_be_bytes(*head)))
            }
            IdSize::U8 => {
                let (head, tail) = self.rest.split_first_chunk::<8>()?;
                self.rest = tail;
                Some(u64::from_be_bytes(*head))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = IdSlice::new(self.rest, self.id_size).len();
        (n, Some(n))
    }
}

impl ExactSizeIterator for IdIter<'_> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_type_codes_round_trip() {
        for ty in BasicType::ALL {
            assert_eq!(BasicType::from_u8(ty.code()), Some(ty));
            assert_eq!(BasicType::ALL[ty.index()], ty);
        }
        for code in [0, 1, 3, 12, 255] {
            assert_eq!(BasicType::from_u8(code), None);
        }
        assert_eq!(BasicType::Object.size(IdSize::U4), 4);
        assert_eq!(BasicType::Object.size(IdSize::U8), 8);
        assert_eq!(BasicType::Long.size(IdSize::U4), 8);
    }

    #[test]
    fn id_slice_reads_both_sizes() {
        let b = [0, 0, 0, 1, 0, 0, 0, 2, 0xff];
        let s = IdSlice::new(&b, IdSize::U4);
        assert_eq!(s.len(), 2);
        assert_eq!(s.iter().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(s.get(1), Some(2));
        assert_eq!(s.get(2), None);
        let s = IdSlice::new(&b, IdSize::U8);
        assert_eq!(s.iter().collect::<Vec<_>>(), [(1 << 32) | 2]);
        assert_eq!(s.get(usize::MAX), None);
    }
}

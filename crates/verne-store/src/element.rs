//! Element types of index arrays, and the casts between them and bytes.
//!
//! [`Element`] is implemented only for the fixed-width integers. `usize` and `isize` are left
//! out on purpose: their width differs between the native build and wasm32, and index files
//! must mean the same thing everywhere. Every bit pattern of these types is a valid value and
//! they have no padding, which is what makes the casts below sound.
//!
//! Casts reinterpret memory in place and never copy. They fail (return `None`) when the byte
//! slice is not aligned for `T` or its length is not a multiple of `size_of::<T>()`; memory
//! mappings are page-aligned, so index arrays always pass.

use crate::Zeroable;

/// Element type of an index array, as recorded in the metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElementType {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
}

impl ElementType {
    /// Size of one element in bytes.
    pub const fn size(self) -> u64 {
        match self {
            Self::U8 | Self::I8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 => 4,
            Self::U64 | Self::I64 => 8,
        }
    }

    /// The name used in the metadata (`"u32"`, ...).
    pub const fn name(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
        }
    }
}

impl std::fmt::Display for ElementType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A fixed-width integer that can be stored in an index array and viewed as bytes.
///
/// Sealed: it can only be implemented for types that implement [`Zeroable`], which is sealed.
pub trait Element: Zeroable {
    /// The type tag stored in the metadata.
    const TYPE: ElementType;
}

macro_rules! element {
    ($($t:ty => $v:ident),*) => {$(
        impl Element for $t { const TYPE: ElementType = ElementType::$v; }
    )*};
}
element!(u8 => U8, u16 => U16, u32 => U32, u64 => U64, i8 => I8, i16 => I16, i32 => I32, i64 => I64);

/// Views a slice of elements as its bytes (in memory order, so little-endian on every target
/// the index supports).
pub fn as_bytes<T: Element>(s: &[T]) -> &[u8] {
    casts::as_bytes(s)
}

/// Views a mutable slice of elements as its bytes. Any bytes written are valid elements.
pub fn as_bytes_mut<T: Element>(s: &mut [T]) -> &mut [u8] {
    casts::as_bytes_mut(s)
}

/// Views bytes as elements, in place. `None` if `bytes` is misaligned for `T` or its length is
/// not a multiple of the element size.
pub fn from_bytes<T: Element>(bytes: &[u8]) -> Option<&[T]> {
    casts::from_bytes(bytes)
}

/// Mutable form of [`from_bytes`].
pub fn from_bytes_mut<T: Element>(bytes: &mut [u8]) -> Option<&mut [T]> {
    casts::from_bytes_mut(bytes)
}

#[allow(unsafe_code)]
mod casts {
    use super::Element;

    pub(super) fn as_bytes<T: Element>(s: &[T]) -> &[u8] {
        // SAFETY: `T` is a plain integer (sealed `Element`): no padding, so every byte of the
        // slice is initialised; `u8` has alignment 1; the length in bytes cannot overflow
        // because the slice already occupies that much memory. The borrow is carried over.
        unsafe { std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), size_of_val(s)) }
    }

    pub(super) fn as_bytes_mut<T: Element>(s: &mut [T]) -> &mut [u8] {
        let len = size_of_val(s);
        // SAFETY: as in `as_bytes`, and every byte pattern written through the result is a
        // valid `T`, so the elements stay valid. The exclusive borrow is carried over.
        unsafe { std::slice::from_raw_parts_mut(s.as_mut_ptr().cast::<u8>(), len) }
    }

    pub(super) fn from_bytes<T: Element>(bytes: &[u8]) -> Option<&[T]> {
        // SAFETY: every bit pattern is a valid `T` (plain integer); `align_to` only puts
        // correctly aligned, whole elements in the middle part, and we require the other two
        // parts to be empty so no byte is dropped.
        let (head, mid, tail) = unsafe { bytes.align_to::<T>() };
        (head.is_empty() && tail.is_empty()).then_some(mid)
    }

    pub(super) fn from_bytes_mut<T: Element>(bytes: &mut [u8]) -> Option<&mut [T]> {
        // SAFETY: as in `from_bytes`; any value written through the `&mut [T]` is a valid
        // sequence of bytes, so the memory stays valid as `[u8]` afterwards.
        let (head, mid, tail) = unsafe { bytes.align_to_mut::<T>() };
        (head.is_empty() && tail.is_empty()).then_some(mid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Element + PartialEq + std::fmt::Debug>(values: &[T]) {
        let bytes = as_bytes(values);
        assert_eq!(bytes.len() as u64, values.len() as u64 * T::TYPE.size());
        assert_eq!(T::TYPE.size(), size_of::<T>() as u64);
        assert_eq!(from_bytes::<T>(bytes), Some(values));
    }

    #[test]
    fn every_type_round_trips() {
        round_trip(&[0u8, 1, 255]);
        round_trip(&[0u16, 1, u16::MAX]);
        round_trip(&[0u32, 1, u32::MAX]);
        round_trip(&[0u64, 1, u64::MAX]);
        round_trip(&[0i8, -1, i8::MIN]);
        round_trip(&[0i16, -1, i16::MIN]);
        round_trip(&[0i32, -1, i32::MIN]);
        round_trip(&[0i64, -1, i64::MIN]);
    }

    #[test]
    fn bytes_are_little_endian() {
        assert_eq!(as_bytes(&[0x0403_0201u32]), &[1, 2, 3, 4]);
    }

    #[test]
    fn misaligned_or_ragged_bytes_are_refused() {
        let words = [0u64; 4];
        let bytes = as_bytes(&words);
        assert!(from_bytes::<u32>(&bytes[1..9]).is_none());
        assert!(from_bytes::<u32>(&bytes[..6]).is_none());
        assert_eq!(from_bytes::<u32>(&bytes[..8]).map(<[u32]>::len), Some(2));
        let mut words = [0u64; 2];
        let m = from_bytes_mut::<u16>(as_bytes_mut(&mut words)).unwrap();
        m[0] = 7;
        assert_eq!(words[0], 7);
    }
}

//! Fixed-length zeroed arrays backed by transparent huge pages.
//!
//! Graph kernels make random accesses over arrays of hundreds of megabytes. With 4 KiB pages
//! almost every such access also misses the TLB; with 2 MiB pages the page walk mostly hits the
//! cache. Linux only hands out huge pages to regions that ask for them when THP is in `madvise`
//! mode (the common default), so [`HugePageArray`] maps anonymous memory aligned to 2 MiB and
//! advises it with `MADV_HUGEPAGE`. Each array starts at a different small offset into its first
//! huge page, so that arrays walked together do not alias in the caches. Everywhere else (macOS, Windows, wasm32), or when the mapping
//! fails, it is a plain zeroed `Vec`. Contents and behaviour are identical either way.

use std::fmt;
use std::ops::{Deref, DerefMut};

mod sealed {
    pub trait Sealed {}
}

/// Plain integer types for which the all-zero bit pattern is a valid value.
pub trait Zeroable: Copy + Send + Sync + sealed::Sealed + 'static {
    /// The zero value.
    const ZERO: Self;
}

macro_rules! zeroable {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {}
        impl Zeroable for $t { const ZERO: Self = 0; }
    )*};
}
zeroable!(u8, u16, u32, u64, i8, i16, i32, i64, usize, isize);

/// How a [`HugePageArray`] is backed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    /// Anonymous mapping advised for transparent huge pages.
    HugePages,
    /// Ordinary heap allocation.
    Heap,
}

/// A fixed-length, zero-initialised array that derefs to a slice.
pub struct HugePageArray<T: Zeroable> {
    inner: Inner<T>,
}

enum Inner<T: Zeroable> {
    #[cfg(target_os = "linux")]
    Mapped(mapped::Mapping<T>),
    Heap(Vec<T>),
}

impl<T: Zeroable> HugePageArray<T> {
    /// Minimum size for which a huge-page mapping is attempted; smaller arrays use the heap.
    pub const MIN_MAPPED_BYTES: usize = 4 << 20;

    /// A zeroed array of `len` elements, backed by huge pages where available.
    pub fn zeroed(len: usize) -> Self {
        Self::with_backing(len, Backing::HugePages)
    }

    /// A zeroed array of `len` elements on the ordinary heap (for comparisons).
    pub fn zeroed_heap(len: usize) -> Self {
        Self::with_backing(len, Backing::Heap)
    }

    /// A zeroed array with the requested backing. `HugePages` silently falls back to the heap
    /// when the platform has no such mapping, the array is small, or the mapping fails.
    pub fn with_backing(len: usize, backing: Backing) -> Self {
        #[cfg(target_os = "linux")]
        if backing == Backing::HugePages
            && len.saturating_mul(size_of::<T>()) >= Self::MIN_MAPPED_BYTES
            && let Some(map) = mapped::Mapping::new(len)
        {
            return Self {
                inner: Inner::Mapped(map),
            };
        }
        let _ = backing;
        Self {
            inner: Inner::Heap(vec![T::ZERO; len]),
        }
    }

    /// Copies `src` into a new array with the requested backing.
    pub fn from_slice(src: &[T], backing: Backing) -> Self {
        let mut a = Self::with_backing(src.len(), backing);
        a.copy_from_slice(src);
        a
    }

    /// Shortens the array to `len` elements (no effect if it is not longer). Nothing is copied
    /// and the memory is kept until the array is dropped; pages past `len` that were never
    /// written were never resident in the first place.
    pub fn truncate(&mut self, len: usize) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            Inner::Mapped(m) => m.truncate(len),
            Inner::Heap(v) => v.truncate(len),
        }
    }

    /// The backing actually in use.
    pub fn backing(&self) -> Backing {
        match &self.inner {
            #[cfg(target_os = "linux")]
            Inner::Mapped(_) => Backing::HugePages,
            Inner::Heap(_) => Backing::Heap,
        }
    }
}

impl<T: Zeroable> Deref for HugePageArray<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        match &self.inner {
            #[cfg(target_os = "linux")]
            Inner::Mapped(m) => m.as_slice(),
            Inner::Heap(v) => v,
        }
    }
}

impl<T: Zeroable> DerefMut for HugePageArray<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            Inner::Mapped(m) => m.as_mut_slice(),
            Inner::Heap(v) => v,
        }
    }
}

impl<T: Zeroable> AsRef<[T]> for HugePageArray<T> {
    #[inline]
    fn as_ref(&self) -> &[T] {
        self
    }
}

impl<T: Zeroable> AsMut<[T]> for HugePageArray<T> {
    #[inline]
    fn as_mut(&mut self) -> &mut [T] {
        self
    }
}

impl<T: Zeroable> fmt::Debug for HugePageArray<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HugePageArray")
            .field("len", &self.len())
            .field("backing", &self.backing())
            .finish()
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod mapped {
    use super::Zeroable;
    use std::marker::PhantomData;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HUGE: usize = 2 << 20;

    /// Arrays created so far, to stagger their start addresses (see `color`).
    static CREATED: AtomicUsize = AtomicUsize::new(0);

    /// Byte offset of the data inside the first huge page. Kernels walk several arrays at the
    /// same index; if every array started on a 2 MiB boundary, those elements would share
    /// their low 21 address bits, competing for the same cache sets and triggering 4 KiB
    /// aliasing stalls between loads and stores. Measured: the retained-size sweep ran 2.8x
    /// slower with aligned starts. Offsets step by 4 KiB + 64 B over 61 values (< 256 KiB).
    fn color() -> usize {
        (CREATED.fetch_add(1, Ordering::Relaxed) % 61) * (4096 + 64)
    }

    /// An anonymous private mapping holding `len` elements of `T`, starting `color()` bytes
    /// into a 2 MiB-aligned region.
    pub(super) struct Mapping<T> {
        ptr: NonNull<T>,
        len: usize,
        base: usize,
        map_len: usize,
        _owns: PhantomData<T>,
    }

    // SAFETY: the mapping is owned exclusively by this value (like a `Vec<T>`), and `T` is a
    // plain integer type, so moving it to or sharing it between threads is sound.
    unsafe impl<T: Send> Send for Mapping<T> {}
    // SAFETY: as above; shared access only hands out `&[T]`.
    unsafe impl<T: Sync> Sync for Mapping<T> {}

    impl<T: Zeroable> Mapping<T> {
        pub(super) fn new(len: usize) -> Option<Self> {
            let offset = color();
            let bytes = len.checked_mul(size_of::<T>())?.checked_add(offset)?;
            let map_len = bytes.checked_add(HUGE - 1)? & !(HUGE - 1);
            let reserve = map_len.checked_add(HUGE)?;
            // SAFETY: an anonymous private mapping with no address hint has no preconditions;
            // the result is checked for MAP_FAILED below.
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    reserve,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                return None;
            }
            let start = raw as usize;
            let aligned = (start + HUGE - 1) & !(HUGE - 1);
            let head = aligned - start;
            let tail = reserve - head - map_len;
            // SAFETY: both ranges lie inside the mapping created above and are not used again.
            // Failure to trim only leaves some address space mapped, which is harmless.
            unsafe {
                if head > 0 {
                    libc::munmap(raw, head);
                }
                if tail > 0 {
                    libc::munmap((aligned + map_len) as *mut libc::c_void, tail);
                }
                // Advice is best effort: without it the memory still works with small pages.
                libc::madvise(aligned as *mut libc::c_void, map_len, libc::MADV_HUGEPAGE);
            }
            Some(Self {
                ptr: NonNull::new((aligned + offset) as *mut T)?,
                len,
                base: aligned,
                map_len,
                _owns: PhantomData,
            })
        }

        pub(super) fn as_slice(&self) -> &[T] {
            // SAFETY: the mapping holds `len` elements after `ptr`, is readable, `ptr` is aligned
            // to 64 bytes (more than any `T` needs), the memory is zero-filled by the kernel (a
            // valid `T`), and it lives as long as `self`.
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }

        pub(super) fn truncate(&mut self, len: usize) {
            // Only the visible length shrinks; `Drop` unmaps `base..base + map_len` as before.
            self.len = self.len.min(len);
        }

        pub(super) fn as_mut_slice(&mut self) -> &mut [T] {
            // SAFETY: as in `as_slice`; `&mut self` guarantees exclusive access.
            unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
        }
    }

    impl<T> Drop for Mapping<T> {
        fn drop(&mut self) {
            // SAFETY: `base..base + map_len` is exactly the range kept mapped by `new`, and no
            // slice borrowed from it can outlive `self`.
            unsafe {
                libc::munmap(self.base as *mut libc::c_void, self.map_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Backing, HugePageArray};

    #[test]
    fn zeroed_and_writable_in_both_backings() {
        for backing in [Backing::HugePages, Backing::Heap] {
            for len in [0usize, 1, 1000, 3 << 20] {
                let mut a = HugePageArray::<u32>::with_backing(len, backing);
                assert_eq!(a.len(), len);
                assert!(a.iter().all(|&x| x == 0));
                for (i, x) in a.iter_mut().enumerate() {
                    *x = u32::try_from(i % 1000).unwrap();
                }
                assert!(a.iter().enumerate().all(|(i, &x)| x as usize == i % 1000));
            }
        }
    }

    #[test]
    fn large_arrays_are_mapped_on_linux() {
        let a = HugePageArray::<u64>::zeroed(1 << 20);
        if cfg!(target_os = "linux") {
            assert_eq!(a.backing(), Backing::HugePages);
            assert_eq!(a.as_ptr() as usize % 64, 0);
        } else {
            assert_eq!(a.backing(), Backing::Heap);
        }
        let b = HugePageArray::from_slice(&[1u16, 2, 3], Backing::HugePages);
        assert_eq!(&*b, &[1, 2, 3]);
    }

    #[test]
    fn truncate_keeps_the_prefix_in_both_backings() {
        for backing in [Backing::HugePages, Backing::Heap] {
            let mut a = HugePageArray::<u32>::with_backing(3 << 20, backing);
            a[5] = 7;
            a.truncate(10);
            assert_eq!(a.len(), 10);
            assert_eq!(a[5], 7);
            a.truncate(100);
            assert_eq!(a.len(), 10);
            a.truncate(0);
            assert!(a.is_empty());
        }
    }
}

//! CPU hints for memory-bound kernels.
//!
//! [`prefetch_read`] asks the CPU to start loading the cache line that holds `slice[index]`, so a
//! kernel that knows its future accesses (for example the predecessors of the next few nodes)
//! can overlap their cache misses with useful work. It never changes a result: out of range it
//! does nothing, and on targets without a prefetch instruction (wasm32) it compiles to nothing.

// These wrappers must disappear into the caller's loop.
#![allow(clippy::inline_always)]

/// Hints that `slice[index]` will be read soon. Bounds-checked; a no-op when `index` is out of
/// range or the target has no prefetch instruction.
#[inline(always)]
pub fn prefetch_read<T>(slice: &[T], index: usize) {
    if let Some(item) = slice.get(index) {
        prefetch_ptr(std::ptr::from_ref(item));
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline(always)]
fn prefetch_ptr<T>(ptr: *const T) {
    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
    // SAFETY: `_mm_prefetch` needs SSE, which every x86_64 CPU has (it is in the x86_64
    // baseline). A prefetch is only a hint: it never faults and never writes, and `ptr` points
    // at a live element of a borrowed slice anyway.
    unsafe { _mm_prefetch::<_MM_HINT_T0>(ptr.cast::<i8>()) }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[inline(always)]
fn prefetch_ptr<T>(ptr: *const T) {
    // SAFETY: `prfm` is a hint: it never faults, writes nothing and touches no registers other
    // than reading the address operand, which points at a live element of a borrowed slice.
    unsafe {
        std::arch::asm!(
            "prfm pldl1keep, [{0}]",
            in(reg) ptr,
            options(nostack, readonly, preserves_flags)
        );
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline(always)]
fn prefetch_ptr<T>(_ptr: *const T) {}

#[cfg(test)]
mod tests {
    use super::prefetch_read;

    #[test]
    fn prefetch_is_a_no_op_for_results() {
        let data = vec![7u32; 1000];
        for i in 0..2000 {
            prefetch_read(&data, i);
        }
        prefetch_read::<u64>(&[], 0);
        assert!(data.iter().all(|&x| x == 7));
    }
}

//! The only place that knows whether rayon is present. With the `parallel` feature off (wasm32),
//! every helper runs its work items in order on the calling thread.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Runs `f(i)` for every `i in 0..tasks`, possibly in parallel, and collects the results in
/// task order.
pub(crate) fn map_tasks<R, F>(tasks: usize, f: F) -> Vec<R>
where
    R: Send,
    F: Fn(usize) -> R + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        (0..tasks).into_par_iter().map(f).collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..tasks).map(f).collect()
    }
}

/// Runs `f(i)` for every `i in 0..tasks`, possibly in parallel.
pub(crate) fn for_tasks<F>(tasks: usize, f: F)
where
    F: Fn(usize) + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        (0..tasks).into_par_iter().for_each(f);
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..tasks).for_each(f);
    }
}

/// Runs `f(i, item)` for every item, possibly in parallel.
pub(crate) fn for_each_item<T, F>(items: Vec<T>, f: F)
where
    T: Send,
    F: Fn(usize, T) + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        items.into_par_iter().enumerate().for_each(|(i, t)| f(i, t));
    }
    #[cfg(not(feature = "parallel"))]
    {
        items.into_iter().enumerate().for_each(|(i, t)| f(i, t));
    }
}

/// Like [`for_each_item`], with per-worker state from `init` reused across items.
pub(crate) fn for_each_item_init<T, S, I, F>(items: Vec<T>, init: I, f: F)
where
    T: Send,
    I: Fn() -> S + Sync + Send,
    F: Fn(&mut S, usize, T) + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        items
            .into_par_iter()
            .enumerate()
            .for_each_init(init, |s, (i, t)| f(s, i, t));
    }
    #[cfg(not(feature = "parallel"))]
    {
        let mut s = init();
        items
            .into_iter()
            .enumerate()
            .for_each(|(i, t)| f(&mut s, i, t));
    }
}

/// Runs `f(chunk_index, chunk)` over `slice.chunks_mut(chunk)`, possibly in parallel.
pub(crate) fn for_chunks_mut<T, F>(slice: &mut [T], chunk: usize, f: F)
where
    T: Send,
    F: Fn(usize, &mut [T]) + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        slice
            .par_chunks_mut(chunk.max(1))
            .enumerate()
            .for_each(|(i, c)| f(i, c));
    }
    #[cfg(not(feature = "parallel"))]
    {
        slice
            .chunks_mut(chunk.max(1))
            .enumerate()
            .for_each(|(i, c)| f(i, c));
    }
}

/// Runs two closures, possibly in parallel.
pub(crate) fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    #[cfg(feature = "parallel")]
    {
        rayon::join(a, b)
    }
    #[cfg(not(feature = "parallel"))]
    {
        (a(), b())
    }
}

/// Fills a slice with one value, in parallel chunks.
pub(crate) fn fill<T: Copy + Send + Sync>(slice: &mut [T], value: T) {
    for_chunks_mut(slice, 1 << 20, |_, c| c.fill(value));
}

/// Splits `slice` into consecutive pieces whose lengths are `bounds[i+1] - bounds[i]`
/// (`bounds` ascending, starting at 0 and ending at `slice.len()`).
pub(crate) fn split_by_bounds<'a, T>(mut slice: &'a mut [T], bounds: &[usize]) -> Vec<&'a mut [T]> {
    let mut out = Vec::with_capacity(bounds.len().saturating_sub(1));
    for w in bounds.windows(2) {
        let (head, tail) = slice.split_at_mut(w[1] - w[0]);
        out.push(head);
        slice = tail;
    }
    out
}

/// Shared view of a `u32` slice for scatters to distinct indices from several threads.
pub(crate) fn atomic_u32(slice: &mut [u32]) -> &[AtomicU32] {
    AtomicU32::from_mut_slice(slice)
}

/// Shared view of a `u64` slice for scatters to distinct indices from several threads.
pub(crate) fn atomic_u64(slice: &mut [u64]) -> &[AtomicU64] {
    AtomicU64::from_mut_slice(slice)
}

/// Relaxed store: a plain store on every target we care about.
#[inline(always)]
pub(crate) fn put32(a: &[AtomicU32], i: usize, v: u32) {
    a[i].store(v, Ordering::Relaxed);
}

/// Relaxed store: a plain store on every target we care about.
#[inline(always)]
pub(crate) fn put64(a: &[AtomicU64], i: usize, v: u64) {
    a[i].store(v, Ordering::Relaxed);
}

/// Worker threads for `requested` threads: `0` means one per physical core
/// ([`verne_store::cpu::physical_cores`]; the kernels are bound by memory bandwidth, so a second
/// hardware thread per core does not help). Always 1 without the `parallel` feature.
pub fn worker_threads(requested: usize) -> usize {
    if cfg!(feature = "parallel") {
        if requested == 0 {
            verne_store::cpu::physical_cores()
        } else {
            requested
        }
    } else {
        1
    }
}

/// Runs `f` on a new pool of [`worker_threads`]`(threads)` threads, so every kernel `f` calls
/// uses that many (the kernels otherwise use the current rayon pool, whose default size is the
/// logical CPU count). Without the `parallel` feature `f` runs on the calling thread (and
/// cannot fail; the `Result` is the parallel build's).
#[cfg_attr(not(feature = "parallel"), allow(clippy::unnecessary_wraps))]
pub fn with_threads<R, F>(threads: usize, f: F) -> Result<R, crate::GraphError>
where
    R: Send,
    F: FnOnce() -> R + Send,
{
    #[cfg(feature = "parallel")]
    {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_threads(threads))
            .thread_name(|i| format!("verne-graph-{i}"))
            .build()
            .map_err(|e| crate::GraphError::ThreadPool(e.to_string()))?;
        Ok(pool.install(f))
    }
    #[cfg(not(feature = "parallel"))]
    {
        let _ = threads;
        Ok(f())
    }
}

/// Number of worker threads the kernels will use.
pub fn threads() -> usize {
    #[cfg(feature = "parallel")]
    {
        rayon::current_num_threads()
    }
    #[cfg(not(feature = "parallel"))]
    {
        1
    }
}

/// Sorts ascending; in parallel for long slices.
pub(crate) fn sort_u128(keys: &mut [u128]) {
    #[cfg(feature = "parallel")]
    if keys.len() > 1 << 16 {
        use rayon::prelude::*;
        keys.par_sort_unstable();
        return;
    }
    keys.sort_unstable();
}

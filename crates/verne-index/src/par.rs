//! Work distribution over units (pieces of heap dump bodies).
//!
//! Workers claim units in file order from a shared counter, so units finish roughly in order and
//! an ordered sink needs to hold back only a few results. Each worker owns its state (read buffer,
//! scratch vectors), created once and reused for every unit it processes.
//!
//! Without the `parallel` feature the same code runs the units one after another on the calling
//! thread, which is what wasm32 does.

use crate::error::IndexError;

/// Number of workers for `requested` threads (`0` = one per physical core, see
/// [`verne_store::cpu::physical_cores`]) and `units` units.
#[cfg(feature = "parallel")]
pub(crate) fn worker_count(requested: usize, units: usize) -> usize {
    let want = if requested == 0 {
        verne_store::cpu::physical_cores()
    } else {
        requested
    };
    want.clamp(1, units.max(1))
}

/// Runs `work` on every unit index `0..units` and hands each result to `sink`, possibly from
/// several threads and out of order. Returns the number of workers used.
///
/// On error, workers stop claiming new units and the error of the lowest failing unit is
/// returned, so the reported error does not depend on scheduling.
pub(crate) fn run_units<W, T>(
    threads: usize,
    units: usize,
    init: impl Fn() -> W + Sync,
    work: impl Fn(&mut W, usize) -> Result<T, IndexError> + Sync,
    sink: impl Fn(usize, T) -> Result<(), IndexError> + Sync,
) -> Result<usize, IndexError>
where
    W: Send,
    T: Send,
{
    run_units_keep(threads, units, init, work, sink).map(|states| states.len())
}

/// [`run_units`], returning every worker's final state (one per worker used), for results a
/// worker accumulates over all its units.
#[cfg(feature = "parallel")]
pub(crate) fn run_units_keep<W, T>(
    threads: usize,
    units: usize,
    init: impl Fn() -> W + Sync,
    work: impl Fn(&mut W, usize) -> Result<T, IndexError> + Sync,
    sink: impl Fn(usize, T) -> Result<(), IndexError> + Sync,
) -> Result<Vec<W>, IndexError>
where
    W: Send,
    T: Send,
{
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};

    let workers = worker_count(threads, units);
    if workers == 1 {
        return run_sequential(units, &init, &work, &sink).map(|w| vec![w]);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|i| format!("verne-index-{i}"))
        .build()
        .map_err(|e| IndexError::ThreadPool(e.to_string()))?;
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let states: Mutex<Vec<W>> = Mutex::new(Vec::with_capacity(workers));
    let failure: Mutex<Option<(usize, IndexError)>> = Mutex::new(None);
    let fail = |unit: usize, e: IndexError| {
        stop.store(true, Ordering::Relaxed);
        let mut f = failure.lock().unwrap_or_else(PoisonError::into_inner);
        if f.as_ref().is_none_or(|(u, _)| unit < *u) {
            *f = Some((unit, e));
        }
    };
    pool.scope(|s| {
        for _ in 0..workers {
            s.spawn(|_| {
                let mut state = init();
                while !stop.load(Ordering::Relaxed) {
                    let unit = next.fetch_add(1, Ordering::Relaxed);
                    if unit >= units {
                        break;
                    }
                    if let Err(e) = work(&mut state, unit).and_then(|t| sink(unit, t)) {
                        fail(unit, e);
                        break;
                    }
                }
                states
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(state);
            });
        }
    });
    match failure.into_inner().unwrap_or_else(PoisonError::into_inner) {
        Some((_, e)) => Err(e),
        None => Ok(states.into_inner().unwrap_or_else(PoisonError::into_inner)),
    }
}

#[cfg(not(feature = "parallel"))]
pub(crate) fn run_units_keep<W, T>(
    _threads: usize,
    units: usize,
    init: impl Fn() -> W + Sync,
    work: impl Fn(&mut W, usize) -> Result<T, IndexError> + Sync,
    sink: impl Fn(usize, T) -> Result<(), IndexError> + Sync,
) -> Result<Vec<W>, IndexError>
where
    W: Send,
    T: Send,
{
    run_sequential(units, &init, &work, &sink).map(|w| vec![w])
}

fn run_sequential<W, T>(
    units: usize,
    init: &impl Fn() -> W,
    work: &impl Fn(&mut W, usize) -> Result<T, IndexError>,
    sink: &impl Fn(usize, T) -> Result<(), IndexError>,
) -> Result<W, IndexError> {
    let mut state = init();
    for unit in 0..units {
        let t = work(&mut state, unit)?;
        sink(unit, t)?;
    }
    Ok(state)
}

/// Elements per task in [`fill_with`].
#[cfg(feature = "parallel")]
const FILL_CHUNK: usize = 1 << 16;

/// Sets `out[i] = f(i)` for every index, in parallel chunks on the current rayon pool
/// (sequentially without the `parallel` feature).
pub(crate) fn fill_with<T: Send>(out: &mut [T], f: impl Fn(usize) -> T + Sync) {
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        out.par_chunks_mut(FILL_CHUNK)
            .enumerate()
            .for_each(|(c, chunk)| {
                let base = c * FILL_CHUNK;
                for (k, x) in chunk.iter_mut().enumerate() {
                    *x = f(base + k);
                }
            });
    }
    #[cfg(not(feature = "parallel"))]
    for (i, x) in out.iter_mut().enumerate() {
        *x = f(i);
    }
}

/// Runs `f` on a pool of `threads` workers (`0` = rayon's global pool, one per core), so that
/// the rayon-parallel code inside it uses that many threads. Without the `parallel` feature it
/// just calls `f`.
pub(crate) fn with_pool<R: Send>(
    threads: usize,
    f: impl FnOnce() -> R + Send,
) -> Result<R, IndexError> {
    #[cfg(feature = "parallel")]
    if threads > 0 {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("verne-kernel-{i}"))
            .build()
            .map_err(|e| IndexError::ThreadPool(e.to_string()))?;
        return Ok(pool.install(f));
    }
    let _ = threads;
    Ok(f())
}

//! Work distribution over units (pieces of heap dump bodies).
//!
//! Workers claim units in file order from a shared counter, so units finish roughly in order and
//! an ordered sink needs to hold back only a few results. Each worker owns its state (read buffer,
//! scratch vectors), created once and reused for every unit it processes.
//!
//! Without the `parallel` feature the same code runs the units one after another on the calling
//! thread, which is what wasm32 does.

use crate::error::IndexError;

/// Number of workers for `requested` threads (`0` = one per available core) and `units` units.
#[cfg(feature = "parallel")]
pub(crate) fn worker_count(requested: usize, units: usize) -> usize {
    let want = if requested == 0 {
        available_cores()
    } else {
        requested
    };
    want.clamp(1, units.max(1))
}

#[cfg(feature = "parallel")]
fn available_cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// Runs `work` on every unit index `0..units` and hands each result to `sink`, possibly from
/// several threads and out of order. Returns the number of workers used.
///
/// On error, workers stop claiming new units and the error of the lowest failing unit is
/// returned, so the reported error does not depend on scheduling.
#[cfg(feature = "parallel")]
pub(crate) fn run_units<W, T>(
    threads: usize,
    units: usize,
    init: impl Fn() -> W + Sync,
    work: impl Fn(&mut W, usize) -> Result<T, IndexError> + Sync,
    sink: impl Fn(usize, T) -> Result<(), IndexError> + Sync,
) -> Result<usize, IndexError>
where
    T: Send,
{
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};

    let workers = worker_count(threads, units);
    if workers == 1 {
        run_sequential(units, &init, &work, &sink)?;
        return Ok(1);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|i| format!("verne-index-{i}"))
        .build()
        .map_err(|e| IndexError::ThreadPool(e.to_string()))?;
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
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
            });
        }
    });
    match failure.into_inner().unwrap_or_else(PoisonError::into_inner) {
        Some((_, e)) => Err(e),
        None => Ok(workers),
    }
}

#[cfg(not(feature = "parallel"))]
pub(crate) fn run_units<W, T>(
    _threads: usize,
    units: usize,
    init: impl Fn() -> W + Sync,
    work: impl Fn(&mut W, usize) -> Result<T, IndexError> + Sync,
    sink: impl Fn(usize, T) -> Result<(), IndexError> + Sync,
) -> Result<usize, IndexError>
where
    T: Send,
{
    run_sequential(units, &init, &work, &sink)?;
    Ok(1)
}

fn run_sequential<W, T>(
    units: usize,
    init: &impl Fn() -> W,
    work: &impl Fn(&mut W, usize) -> Result<T, IndexError>,
    sink: &impl Fn(usize, T) -> Result<(), IndexError>,
) -> Result<(), IndexError> {
    let mut state = init();
    for unit in 0..units {
        let t = work(&mut state, unit)?;
        sink(unit, t)?;
    }
    Ok(())
}

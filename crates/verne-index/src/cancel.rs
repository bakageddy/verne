//! Cancelling a build from another thread.
//!
//! The caller keeps a [`Cancel`] and hands a reference to the `*_cancellable` entry points
//! ([`crate::scan_cancellable`], [`crate::build_index_cancellable`],
//! `disk::ensure_index_cancellable`). Setting it makes the build return
//! [`IndexError::Cancelled`] at its next check: the passes check before every unit (a few MiB of
//! the dump), the scan every [`SCAN_EVERY`] records, the stages between each other and the write
//! between arrays.
//!
//! The dominator kernels ([`verne_graph::dominance::dominance`]) take no cancel flag; they are
//! checked at each of their stage boundaries (see [`Cancel::unwind_if_cancelled`]), so a cancel
//! during one of them takes effect when that kernel stage ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::IndexError;

/// Records between two checks in the scan.
pub(crate) const SCAN_EVERY: u64 = 1024;

/// A cancel flag shared between the caller and a build. Cloning it shares the flag.
#[derive(Debug, Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
}

impl Cancel {
    /// A flag that is not set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks every build holding this flag to stop. Cannot be undone.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) was called.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// `Err(Cancelled)` once the flag is set.
    #[inline]
    pub(crate) fn check(&self) -> Result<(), IndexError> {
        if self.is_cancelled() {
            Err(IndexError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Unwinds out of a kernel that offers no way to stop it (called from its stage observer)
    /// once the flag is set; [`catch_cancelled`] turns the unwind back into
    /// [`IndexError::Cancelled`]. Uses [`std::panic::resume_unwind`], which does not run the
    /// panic hook, so nothing is printed. A no-op where panics abort (wasm32): the kernel then
    /// runs to its end and the check after it reports the cancel.
    #[cfg_attr(not(panic = "unwind"), expect(clippy::unused_self))] // same shape everywhere
    pub(crate) fn unwind_if_cancelled(&self) {
        #[cfg(panic = "unwind")]
        if self.is_cancelled() {
            std::panic::resume_unwind(Box::new(Unwound));
        }
    }
}

/// The payload of [`Cancel::unwind_if_cancelled`].
#[cfg(panic = "unwind")]
struct Unwound;

/// Runs `f`, turning an unwind from [`Cancel::unwind_if_cancelled`] into
/// [`IndexError::Cancelled`]. Any other panic continues unwinding.
#[cfg_attr(not(panic = "unwind"), expect(clippy::unnecessary_wraps))] // same shape everywhere
pub(crate) fn catch_cancelled<R>(f: impl FnOnce() -> R) -> Result<R, IndexError> {
    #[cfg(panic = "unwind")]
    {
        // The state `f` touched is dropped or thrown away by the caller on `Cancelled`.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(r) => Ok(r),
            Err(payload) if payload.is::<Unwound>() => Err(IndexError::Cancelled),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
    #[cfg(not(panic = "unwind"))]
    {
        Ok(f())
    }
}

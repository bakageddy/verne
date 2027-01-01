//! The read-only mapping of a dump file (`memmap2`), for native builds.
//!
//! Mapping is unsafe because the mapped bytes change if the file is written, and vanish
//! (`SIGBUS` on Unix) if it is truncated, while mapped. The user's decision is to take no lock
//! and assume nobody changes a dump while verne reads it; for when it happens anyway:
//!
//! - Truncation on Linux and macOS: [`crate::sigbus`] turns the fault into a message and exit
//!   code 3. A mapping is only made when its range could be registered with that handler.
//! - Truncation on Windows: impossible while the file is mapped (`ERROR_USER_MAPPED_FILE`).
//! - Overwriting in place: the bytes change under the parser. The parser is written for
//!   untrusted bytes (no panic, no undefined behaviour on any input), so this gives wrong
//!   results or an error, and the length and modification time check at the end of a build
//!   (`ensure_index`) reports it.
//!
//! Where neither a handler nor Windows' guarantee exists (other Unix systems), dumps are not
//! mapped.

#![allow(unsafe_code)]

use std::fs::File;

use memmap2::Mmap;

/// A mapped dump. Field order matters: the registration is dropped (unregistered) before the
/// mapping is removed.
#[derive(Debug)]
pub(crate) struct DumpMap {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    _registration: crate::sigbus::Registration,
    map: Mmap,
}

/// Whether dumps can be mapped on this platform (see the module doc).
pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));

impl DumpMap {
    /// Maps `file`, of `len` bytes. `None` if mapping is not supported here, fails, or the
    /// truncation handler cannot cover it; the caller then reads positionally.
    pub(crate) fn new(file: &File, len: u64) -> Option<Self> {
        if !SUPPORTED || len == 0 {
            return None;
        }
        let want = usize::try_from(len).ok()?;
        // SAFETY: see the module doc. The mapping is read-only, so nothing in this process can
        // write through it; outside changes are reported as described there.
        let map = unsafe { memmap2::MmapOptions::new().len(want).map(file) }.ok()?;
        if map.len() != want {
            return None;
        }
        // Indexing reads the dump front to back (each thread its own units), so ask for
        // aggressive readahead. On the 2.7 GB sample dump with a cold page cache this halved
        // pass 1 (1.9-2.1 s to 0.8-1.1 s); with a warm cache it made no measurable difference.
        // Only a hint: if refused, reads stay correct, just slower when cold.
        #[cfg(unix)]
        let _ = map.advise(memmap2::Advice::Sequential);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let registration = crate::sigbus::register(map.as_ptr().addr(), map.len())?;
        Some(Self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            _registration: registration,
            map,
        })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.map
    }

    /// Tells the OS how the mapping will be read from now on. Only a hint: `false` if it was
    /// refused or this platform takes none (reads stay correct either way).
    pub(crate) fn advise(&self, pattern: crate::AccessPattern) -> bool {
        #[cfg(unix)]
        {
            let advice = match pattern {
                crate::AccessPattern::Sequential => memmap2::Advice::Sequential,
                crate::AccessPattern::Random => memmap2::Advice::Random,
                crate::AccessPattern::Normal => memmap2::Advice::Normal,
            };
            self.map.advise(advice).is_ok()
        }
        #[cfg(not(unix))]
        {
            let _ = pattern;
            false
        }
    }
}

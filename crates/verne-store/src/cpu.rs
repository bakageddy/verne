//! Processor counts, for choosing how many worker threads to start.
//!
//! The indexing passes and graph kernels are bound by memory bandwidth, not by instruction
//! throughput, so a second hardware thread on a core adds little and costs cache: on an 8-core,
//! 16-thread machine 8 workers beat 16. [`physical_cores`] is therefore the default worker count.
//!
//! How the physical core count is found:
//!
//! - Linux and Android: the CPUs this process may run on (`Cpus_allowed_list` in
//!   `/proc/self/status`), grouped by core with
//!   `/sys/devices/system/cpu/cpuN/topology/core_cpus_list` (`thread_siblings_list` on older
//!   kernels). No system call, no `unsafe`.
//! - macOS: `sysctlbyname("hw.physicalcpu")`.
//! - Windows: `GetLogicalProcessorInformationEx(RelationProcessorCore)`, one record per core.
//! - wasm32: 1 (no threads).
//! - Anything else, or when the above fails: the logical count.
//!
//! The result never exceeds [`logical_cpus`], which also honours CPU quotas (cgroups) and
//! affinity where the standard library does.

/// Logical CPUs available to this process (`std::thread::available_parallelism`), at least 1.
pub fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// Physical cores available to this process, at least 1; the logical count where the
/// physical count cannot be determined (see the module doc).
pub fn physical_cores() -> usize {
    if cfg!(target_family = "wasm") {
        return 1;
    }
    let logical = logical_cpus();
    os::physical_cores().map_or(logical, |p| p.clamp(1, logical))
}

/// Parses a Linux CPU list such as `0-3,8,10-11`.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
fn parse_cpu_list(s: &str) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
                if b < a || b - a > 1 << 16 {
                    return None;
                }
                out.extend(a..=b);
            }
            None => out.push(part.trim().parse().ok()?),
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod os {
    use std::collections::BTreeSet;

    pub(super) fn physical_cores() -> Option<usize> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let allowed = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
        let cpus = super::parse_cpu_list(allowed)?;
        let mut cores = BTreeSet::new();
        for cpu in cpus {
            let dir = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
            let mut siblings = std::fs::read_to_string(format!("{dir}/core_cpus_list"))
                .or_else(|_| std::fs::read_to_string(format!("{dir}/thread_siblings_list")))
                .ok()?;
            // The sibling list names the core: the kernel prints the same list for every
            // hardware thread of a core. The string read is kept (moved) as the key.
            super::parse_cpu_list(&siblings)?;
            siblings.truncate(siblings.trim_end().len());
            cores.insert(siblings);
        }
        (!cores.is_empty()).then_some(cores.len())
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod os {
    pub(super) fn physical_cores() -> Option<usize> {
        let mut value: libc::c_int = 0;
        let mut len: libc::size_t = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is a NUL-terminated C string; `value` and `len` are live locals and
        // `len` holds the size of `value`, which is what `hw.physicalcpu` returns (an int). No
        // new value is set (null pointer, length 0).
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.physicalcpu".as_ptr(),
                std::ptr::from_mut(&mut value).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len != std::mem::size_of::<libc::c_int>() {
            return None;
        }
        usize::try_from(value).ok().filter(|&n| n > 0)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    /// `LOGICAL_PROCESSOR_RELATIONSHIP::RelationProcessorCore`.
    const RELATION_PROCESSOR_CORE: i32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalProcessorInformationEx(
            relationship: i32,
            buffer: *mut u8,
            returned_length: *mut u32,
        ) -> i32;
    }

    pub(super) fn physical_cores() -> Option<usize> {
        let mut len = 0u32;
        // SAFETY: a null buffer with length 0 is the documented way to ask for the size; the
        // call fails with ERROR_INSUFFICIENT_BUFFER and writes the size into `len`.
        unsafe {
            GetLogicalProcessorInformationEx(
                RELATION_PROCESSOR_CORE,
                std::ptr::null_mut(),
                &raw mut len,
            );
        }
        if len == 0 {
            return None;
        }
        // u64 words: the records need 8-byte alignment.
        let mut words = vec![0u64; usize::try_from(len).ok()?.div_ceil(8)];
        let mut got = u32::try_from(words.len() * 8).ok()?;
        // SAFETY: `words` is a live, writable buffer of `got` bytes, aligned for the records.
        let ok = unsafe {
            GetLogicalProcessorInformationEx(
                RELATION_PROCESSOR_CORE,
                words.as_mut_ptr().cast::<u8>(),
                &raw mut got,
            )
        };
        if ok == 0 {
            return None;
        }
        let got = usize::try_from(got).ok()?;
        // Each record starts with `Relationship: u32` and `Size: u32` (its length in bytes).
        // Read in place from the u64 words (records are 4-byte aligned, Windows is
        // little-endian), so the buffer is not copied into bytes.
        let u32_at = |off: usize| -> Option<u32> {
            let w = *words.get(off / 8)?;
            match off % 8 {
                0 => u32::try_from(w & 0xffff_ffff).ok(),
                4 => u32::try_from(w >> 32).ok(),
                _ => None,
            }
        };
        let mut cores = 0usize;
        let mut off = 0usize;
        while off + 8 <= got {
            let relationship = u32_at(off)?;
            let size = u32_at(off + 4)?;
            if size < 8 {
                return None;
            }
            if relationship == 0 {
                cores += 1;
            }
            off += usize::try_from(size).ok()?;
        }
        (cores > 0).then_some(cores)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
mod os {
    pub(super) fn physical_cores() -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_lists_parse() {
        assert_eq!(
            parse_cpu_list("0-3,8,10-11\n"),
            Some(vec![0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(parse_cpu_list("5"), Some(vec![5]));
        assert_eq!(parse_cpu_list(""), None);
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(parse_cpu_list("x"), None);
    }

    #[test]
    fn physical_cores_are_at_least_one_and_at_most_logical() {
        let p = physical_cores();
        assert!(p >= 1);
        assert!(p <= logical_cpus());
    }
}

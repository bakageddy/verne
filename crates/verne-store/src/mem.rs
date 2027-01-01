//! Physical memory, for resolving the `auto` memory budget.
//!
//! How the total is found:
//!
//! - Linux and Android: `MemTotal` in `/proc/meminfo`, lowered to the process's cgroup memory
//!   limit when one is set (`memory.max` for cgroup v2, `memory.limit_in_bytes` for v1), so a
//!   container is not told it owns the host. No system call, no `unsafe`.
//! - macOS: `sysctlbyname("hw.memsize")`.
//! - Windows: `GlobalMemoryStatusEx`, field `ullTotalPhys`.
//! - Anything else (including wasm32): unknown (`None`).

/// Total physical memory available to this process in bytes, or `None` if it cannot be found.
pub fn physical_memory() -> Option<u64> {
    os::physical_memory().filter(|&n| n > 0)
}

/// Parses the `MemTotal:` line of `/proc/meminfo` (in KiB) into bytes.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
fn parse_meminfo(s: &str) -> Option<u64> {
    let rest = s.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib = rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Parses a cgroup memory limit file: a byte count, or `max` (no limit, `None`).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
fn parse_cgroup_limit(s: &str) -> Option<u64> {
    let s = s.trim();
    if s == "max" {
        return None;
    }
    // cgroup v1 reports "no limit" as a huge number near i64::MAX; keeping it is harmless
    // because the smaller of it and MemTotal is used.
    s.parse().ok()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod os {
    use super::{parse_cgroup_limit, parse_meminfo};

    pub(super) fn physical_memory() -> Option<u64> {
        let total = parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        Some(cgroup_limit().map_or(total, |limit| limit.min(total)))
    }

    /// The memory limit of this process's cgroup, if any.
    fn cgroup_limit() -> Option<u64> {
        let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        for line in cgroups.lines() {
            // v2: "0::/path"; v1: "N:memory:/path" (the controller list may hold several).
            let mut parts = line.splitn(3, ':');
            let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
            let path = path.trim_start_matches('/');
            let file = if controllers.is_empty() {
                format!("/sys/fs/cgroup/{path}/memory.max")
            } else if controllers.split(',').any(|c| c == "memory") {
                format!("/sys/fs/cgroup/memory/{path}/memory.limit_in_bytes")
            } else {
                continue;
            };
            if let Some(limit) = std::fs::read_to_string(file)
                .ok()
                .and_then(|s| parse_cgroup_limit(&s))
            {
                return Some(limit);
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod os {
    pub(super) fn physical_memory() -> Option<u64> {
        let mut value: u64 = 0;
        let mut len: libc::size_t = std::mem::size_of::<u64>();
        // SAFETY: the name is a NUL-terminated C string; `value` and `len` are live locals and
        // `len` holds the size of `value`, which is what `hw.memsize` returns (a 64-bit int).
        // No new value is set (null pointer, length 0).
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                std::ptr::from_mut(&mut value).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len == std::mem::size_of::<u64>()).then_some(value)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    /// `MEMORYSTATUSEX` from `sysinfoapi.h`. Only `total_phys` is read.
    #[repr(C)]
    #[allow(dead_code)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }

    pub(super) fn physical_memory() -> Option<u64> {
        let mut status = MemoryStatusEx {
            length: u32::try_from(std::mem::size_of::<MemoryStatusEx>()).ok()?,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        // SAFETY: `status` is a live, writable `MEMORYSTATUSEX` whose `dwLength` holds its
        // size, as the function requires.
        let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
        (ok != 0).then_some(status.total_phys)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
mod os {
    pub(super) fn physical_memory() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_parses() {
        let s = "MemTotal:       32594412 kB\nMemFree:         1000 kB\n";
        assert_eq!(parse_meminfo(s), Some(32_594_412 * 1024));
        assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo("MemTotal: x kB\n"), None);
    }

    #[test]
    fn cgroup_limits_parse() {
        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("1073741824\n"), Some(1 << 30));
        assert_eq!(parse_cgroup_limit("junk"), None);
    }

    #[test]
    fn physical_memory_is_found_here() {
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            assert!(physical_memory().is_some_and(|n| n >= 64 << 20));
        }
    }
}

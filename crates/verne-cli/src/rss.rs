//! Peak resident set size of this process, and machine load.

/// Peak RSS in bytes (`VmHWM` from `/proc/self/status`), or `None` where unavailable.
#[cfg(target_os = "linux")]
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    None
}

/// The 1, 5 and 15 minute load averages (`/proc/loadavg`), or `None` where unavailable.
#[cfg(target_os = "linux")]
pub(crate) fn load_average() -> Option<[f64; 3]> {
    let s = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut it = s.split_whitespace().map(|x| x.parse::<f64>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn load_average() -> Option<[f64; 3]> {
    None
}

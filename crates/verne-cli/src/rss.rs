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

/// Current RSS in bytes (`VmRSS` from `/proc/self/status`), or `None` where unavailable.
#[cfg(target_os = "linux")]
pub(crate) fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn current_rss_bytes() -> Option<u64> {
    None
}

/// Minor and major page faults of this process so far (`/proc/self/stat`).
#[cfg(target_os = "linux")]
pub(crate) fn page_faults() -> Option<[u64; 2]> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised command name; minflt and majflt are fields 10 and 12.
    let rest = stat.rsplit_once(')')?.1;
    let mut f = rest.split_whitespace();
    let minor = f.nth(7)?.parse().ok()?;
    let major = f.nth(1)?.parse().ok()?;
    Some([minor, major])
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn page_faults() -> Option<[u64; 2]> {
    None
}

/// Resets the peak RSS to the current RSS (writes `5` to `/proc/self/clear_refs`), so a later
/// [`peak_rss_bytes`] measures one phase. Returns whether it worked.
#[cfg(target_os = "linux")]
pub(crate) fn reset_peak_rss() -> bool {
    std::fs::write("/proc/self/clear_refs", "5").is_ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn reset_peak_rss() -> bool {
    false
}

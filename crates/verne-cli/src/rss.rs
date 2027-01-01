//! Resident set size of this process (total, and split into anonymous and file-backed memory),
//! and machine load.
//!
//! A mapped dump's pages count in RSS while they are resident, though the kernel can drop them
//! at any time (they are clean copies of the file). So the figure that says how much memory
//! indexing takes is the anonymous part (`RssAnon`: heap and the arrays built in RAM); the
//! file-backed part (`RssFile`) is mostly the dump's page cache, shared and reclaimable.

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

/// `[RssAnon, RssFile]` in bytes from `/proc/self/status`, or `None` where unavailable.
#[cfg(target_os = "linux")]
pub(crate) fn rss_kinds() -> Option<[u64; 2]> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| -> Option<u64> {
        let line = status.lines().find(|l| l.starts_with(name))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        kib.checked_mul(1024)
    };
    Some([field("RssAnon:")?, field("RssFile:")?])
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rss_kinds() -> Option<[u64; 2]> {
    None
}

/// Interval of [`Sampler`].
pub(crate) const SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

/// Samples [`rss_kinds`] on a thread of its own, keeping the peak of each (the kernel keeps a
/// peak of the total only, `VmHWM`).
#[derive(Debug)]
pub(crate) struct Sampler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<Option<[u64; 2]>>>,
}

impl Sampler {
    /// Starts sampling; does nothing where [`rss_kinds`] is unavailable.
    pub(crate) fn start() -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = rss_kinds().is_some().then(|| {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut peak = [0u64; 2];
                loop {
                    if let Some(k) = rss_kinds() {
                        peak = [peak[0].max(k[0]), peak[1].max(k[1])];
                    }
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return Some(peak);
                    }
                    std::thread::sleep(SAMPLE_INTERVAL);
                }
            })
        });
        Self { stop, thread }
    }

    /// Stops sampling: the peak `[RssAnon, RssFile]` seen, each at its own moment.
    pub(crate) fn stop(mut self) -> Option<[u64; 2]> {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take()?.join().ok().flatten()
    }
}

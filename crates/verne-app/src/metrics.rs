//! Process memory, machine load, and frame timing.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use web_time::Instant;

/// When `main` started, for [`mark`].
static STARTED: OnceLock<Instant> = OnceLock::new();
/// Start-up milestones: `(name, ms since main started)`.
static MARKS: Mutex<Vec<(&'static str, f64)>> = Mutex::new(Vec::new());

/// Sets the origin of [`mark`] (call first thing in `main`).
pub(crate) fn set_start(started: Instant) {
    let _ = STARTED.set(started);
}

/// Records a start-up milestone (the first time each name is seen).
pub(crate) fn mark(name: &'static str) {
    let Some(start) = STARTED.get() else { return };
    let ms = start.elapsed().as_secs_f64() * 1e3;
    if let Ok(mut m) = MARKS.lock()
        && !m.iter().any(|e| e.0 == name)
    {
        m.push((name, ms));
    }
}

/// The milestones so far, in the order they happened.
pub(crate) fn marks() -> Vec<(&'static str, f64)> {
    MARKS.lock().map_or_else(|_| Vec::new(), |m| m.clone())
}

/// Milliseconds from the process's start (as the kernel records it, in 10 ms ticks) to now.
#[cfg(target_os = "linux")]
pub(crate) fn ms_since_process_start() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the command name, which is in parentheses and may hold spaces.
    let rest = stat.rsplit_once(')')?.1;
    // `starttime` is field 22 overall, the 20th after the name.
    let ticks: f64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let uptime: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    // USER_HZ is 100 on every Linux the app runs on.
    Some((uptime - ticks / 100.0) * 1e3)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn ms_since_process_start() -> Option<f64> {
    None
}

/// With `VERNE_APP_STARTUP_MARKS=1`, prints the start-up milestones to stderr once, when the
/// first view is being drawn (`name`): how a launch with a dump on the command line is measured
/// (the self-checks open theirs from the start screen).
pub(crate) fn report_startup_once(name: &'static str) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Relaxed) || std::env::var_os("VERNE_APP_STARTUP_MARKS").is_none() {
        return;
    }
    DONE.store(true, Ordering::Relaxed);
    mark(name);
    let marks: Vec<String> = marks()
        .iter()
        .map(|(n, ms)| format!("{n} {ms:.1}"))
        .collect();
    crate::out::err(&format!(
        "startup (ms since main): {}; since process start: {:?}",
        marks.join(", "),
        ms_since_process_start()
    ));
}

/// Set once the first frame has been painted (read by the GPU watchdog).
pub(crate) static FIRST_FRAME: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
fn status_kib(key: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with(key))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Resident set size in bytes, where the OS tells.
#[cfg(target_os = "linux")]
pub(crate) fn rss_bytes() -> Option<u64> {
    status_kib("VmRSS:")?.checked_mul(1024)
}

/// Peak resident set size in bytes, where the OS tells.
#[cfg(target_os = "linux")]
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    status_kib("VmHWM:")?.checked_mul(1024)
}

/// `(anonymous, file-backed)` resident bytes, from `/proc/self/smaps_rollup`: the heap the
/// app allocated, and the mapped index and binary pages the kernel can drop and read again.
#[cfg(target_os = "linux")]
pub(crate) fn rss_split() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    let kib = |key: &str| -> Option<u64> {
        let line = s.lines().find(|l| l.starts_with(key))?;
        line.split_whitespace().nth(1)?.parse::<u64>().ok()
    };
    let rss = kib("Rss:")?;
    let anon = kib("Anonymous:")?;
    Some((anon * 1024, rss.saturating_sub(anon) * 1024))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rss_split() -> Option<(u64, u64)> {
    None
}

/// The 1, 5 and 15 minute load averages.
#[cfg(target_os = "linux")]
pub(crate) fn load_average() -> Option<[f64; 3]> {
    let s = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut it = s.split_whitespace().map(|x| x.parse::<f64>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rss_bytes() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn load_average() -> Option<[f64; 3]> {
    None
}

/// `(ns on a CPU, ns waiting for one)` of the calling thread so far, where the OS tells.
#[cfg(target_os = "linux")]
pub(crate) fn thread_sched_ns() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    let mut it = s.split_whitespace().map(|x| x.parse::<u64>().ok());
    Some((it.next()??, it.next()??))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn thread_sched_ns() -> Option<(u64, u64)> {
    None
}

/// One frame's timings in ms.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FrameTiming {
    /// Since the previous frame's render start.
    pub interval: f64,
    /// Render start to paint end.
    pub cpu: f64,
    /// Render start to the end of layout and prepaint (the rest is paint).
    pub layout: f64,
    /// Of `cpu`, the UI thread's time on a CPU and its time waiting for one (a busy machine).
    pub on_cpu: Option<f64>,
    pub runqueue: Option<f64>,
}

/// Times each frame from the start of the root view's render to the end of its paint.
#[derive(Debug)]
pub(crate) struct FrameClock {
    started: Instant,
    pub first_paint: Option<Duration>,
    render_start: Option<Instant>,
    prev_render_start: Option<Instant>,
    layout_end: Option<Instant>,
    /// Scheduler counters at render start, when [`FrameClock::detailed`].
    sched_start: Option<(u64, u64)>,
    /// Also read the scheduler counters each frame (the self-check).
    pub detailed: bool,
    pub last: Option<FrameTiming>,
    pub frames: u64,
}

impl FrameClock {
    pub(crate) fn new(started: Instant) -> Self {
        Self {
            started,
            first_paint: None,
            render_start: None,
            prev_render_start: None,
            layout_end: None,
            sched_start: None,
            detailed: false,
            last: None,
            frames: 0,
        }
    }

    pub(crate) fn render_start(&mut self) {
        mark("first_render_start");
        self.prev_render_start = self.render_start.replace(Instant::now());
        self.layout_end = None;
        self.sched_start = if self.detailed {
            thread_sched_ns()
        } else {
            None
        };
    }

    /// Layout and prepaint of the whole window are done (the last element's prepaint).
    pub(crate) fn layout_end(&mut self) {
        self.layout_end = Some(Instant::now());
    }

    pub(crate) fn paint_end(&mut self) {
        let now = Instant::now();
        if self.first_paint.is_none() {
            mark("first_paint_end");
            self.first_paint = Some(now - self.started);
            FIRST_FRAME.store(true, Ordering::Release);
        }
        self.frames += 1;
        if let Some(rs) = self.render_start {
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let sched = self
                .sched_start
                .zip(self.detailed.then(thread_sched_ns).flatten());
            #[allow(clippy::cast_precision_loss)] // nanoseconds of one frame
            let ns_ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / 1e6;
            self.last = Some(FrameTiming {
                interval: self.prev_render_start.map_or(0.0, |p| ms(rs - p)),
                cpu: ms(now - rs),
                layout: self.layout_end.map_or(0.0, |l| ms(l - rs)),
                on_cpu: sched.map(|(a, b)| ns_ms(a.0, b.0)),
                runqueue: sched.map(|(a, b)| ns_ms(a.1, b.1)),
            });
        }
    }
}

/// `p`-quantile (nearest rank) of sorted values.
pub(crate) fn quantile(sorted: &[f64], p: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0 <= index <= last
    let i = (crate::scroll::f64_of(last as u64) * p.clamp(0.0, 1.0)).round() as usize;
    sorted.get(i.min(last)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles() {
        let v: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(quantile(&v, 0.5), Some(51.0));
        assert_eq!(quantile(&v, 0.99), Some(99.0));
        assert_eq!(quantile(&v, 1.0), Some(100.0));
        assert_eq!(quantile(&[], 0.5), None);
    }
}

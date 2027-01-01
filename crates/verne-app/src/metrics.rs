//! Process memory, machine load, and frame timing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

/// Times each frame from the start of the root view's render to the end of its paint.
#[derive(Debug)]
pub(crate) struct FrameClock {
    started: Instant,
    pub first_paint: Option<Duration>,
    render_start: Option<Instant>,
    prev_render_start: Option<Instant>,
    /// `(interval since the previous frame, render start to paint end)` in ms, last frame.
    pub last: Option<(f64, f64)>,
    pub frames: u64,
}

impl FrameClock {
    pub(crate) fn new(started: Instant) -> Self {
        Self {
            started,
            first_paint: None,
            render_start: None,
            prev_render_start: None,
            last: None,
            frames: 0,
        }
    }

    pub(crate) fn render_start(&mut self) {
        self.prev_render_start = self.render_start.replace(Instant::now());
    }

    pub(crate) fn paint_end(&mut self) {
        let now = Instant::now();
        if self.first_paint.is_none() {
            self.first_paint = Some(now - self.started);
            FIRST_FRAME.store(true, Ordering::Release);
        }
        self.frames += 1;
        if let Some(rs) = self.render_start {
            let cpu = (now - rs).as_secs_f64() * 1e3;
            let interval = self
                .prev_render_start
                .map_or(0.0, |p| (rs - p).as_secs_f64() * 1e3);
            self.last = Some((interval, cpu));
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

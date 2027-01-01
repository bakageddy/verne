//! Number formatting for cells: digits grouped by thousands (sizes are shown in bytes, as MAT
//! does), percentages, durations and human-readable sizes for the overview.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::scroll::f64_of;

/// `1234567` as `1,234,567`.
pub(crate) fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `part` as a percentage of `whole`, two decimals (`0.00%` for an empty whole).
pub(crate) fn percent(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0.00%".into();
    }
    format!("{:.2}%", 100.0 * f64_of(part) / f64_of(whole))
}

/// Whether tables show sizes in binary units (`1.5 MiB`) instead of exact bytes (the top bar
/// menu's switch, kept for the session).
static BINARY_SIZES: AtomicBool = AtomicBool::new(false);

pub(crate) fn binary_sizes() -> bool {
    BINARY_SIZES.load(Ordering::Relaxed)
}

pub(crate) fn set_binary_sizes(on: bool) {
    BINARY_SIZES.store(on, Ordering::Relaxed);
}

/// A size in a table: exact bytes with grouped digits, or binary units when the switch says so.
pub(crate) fn size(n: u64) -> String {
    if binary_sizes() {
        bytes(n)
    } else {
        group_digits(n)
    }
}

/// A signed size difference in a table (`+1,024`, `-3.5 MiB`, `0`).
pub(crate) fn signed_size(d: i64) -> String {
    let sign = match d.signum() {
        1 => "+",
        -1 => "-",
        _ => "",
    };
    format!("{sign}{}", size(d.unsigned_abs()))
}

/// A signed count difference (`+12`, `-1,024`, `0`).
pub(crate) fn signed_count(d: i64) -> String {
    let sign = match d.signum() {
        1 => "+",
        -1 => "-",
        _ => "",
    };
    format!("{sign}{}", group_digits(d.unsigned_abs()))
}

/// `bytes` in binary units with one decimal (`1.5 GiB`), exact below 1 KiB.
pub(crate) fn bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = f64_of(bytes) / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let mut s = String::new();
    let _ = write!(s, "{value:.1} {}", UNITS[unit]);
    s
}

/// Seconds with a precision that fits the magnitude (`0.012 s`, `4.21 s`).
pub(crate) fn seconds(s: f64) -> String {
    if s < 0.1 {
        format!("{s:.3} s")
    } else {
        format!("{s:.2} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_digits() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(46_235_721), "46,235,721");
        assert_eq!(group_digits(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn formats_percent_and_bytes() {
        assert_eq!(percent(1, 3), "33.33%");
        assert_eq!(percent(5, 0), "0.00%");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(3 << 30), "3.0 GiB");
        assert_eq!(seconds(0.0123), "0.012 s");
        assert_eq!(seconds(4.213), "4.21 s");
    }

    #[test]
    fn signed_differences() {
        assert_eq!(signed_count(0), "0");
        assert_eq!(signed_count(-1234), "-1,234");
        assert_eq!(signed_count(5), "+5");
        assert_eq!(signed_size(i64::MIN), "-9,223,372,036,854,775,808");
    }
}

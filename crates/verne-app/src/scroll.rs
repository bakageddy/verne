//! Row-index scrolling: the position is `first` (a row number) plus `offset`, the pixels of
//! that row already scrolled past. No pixel value here ever exceeds the viewport height, so the
//! `f32` pixels GPUI lays out with stay exact at any row count (the stock widgets keep the
//! offset as one `f32` and lose whole rows past a few hundred thousand).
//!
//! Everything is plain arithmetic on the row count passed in, so it is tested without a window.

use std::ops::Range;

/// `n` as `f64`. Row counts stay far below 2^53, where the conversion is exact.
#[allow(clippy::cast_precision_loss)] // exact below 2^53; row counts are u32-sized
pub(crate) fn f64_of(n: u64) -> f64 {
    n as f64
}

/// `x` rounded down to a row number: negative and NaN give 0, huge values saturate.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // `as` saturates, as wanted
pub(crate) fn floor_u64(x: f64) -> u64 {
    x.floor() as u64
}

/// Scroll position and geometry of one table body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Scroll {
    /// First row intersecting the viewport.
    pub first: u64,
    /// Pixels of `first` above the viewport's top edge, `0 <= offset < row_h`.
    pub offset: f64,
    pub row_h: f64,
    pub viewport_h: f64,
}

impl Scroll {
    pub(crate) fn new(row_h: f64, viewport_h: f64) -> Self {
        Self {
            first: 0,
            offset: 0.0,
            row_h,
            viewport_h,
        }
    }

    /// Rows that fit in the viewport, fractional.
    fn rows_in_view(&self) -> f64 {
        self.viewport_h / self.row_h
    }

    /// Whole rows that fit in the viewport (at least 1).
    pub(crate) fn full_rows(&self) -> u64 {
        floor_u64(self.rows_in_view()).max(1)
    }

    /// Largest position: the last row's bottom on the viewport's bottom edge. Computed without
    /// forming `count * row_h`.
    pub(crate) fn max_pos(&self, count: u64) -> (u64, f64) {
        let view = self.rows_in_view();
        let whole = floor_u64(view);
        if count <= whole {
            return (0, 0.0);
        }
        let frac = view - f64_of(whole);
        if frac == 0.0 {
            (count - whole, 0.0)
        } else {
            (count - whole - 1, (1.0 - frac) * self.row_h)
        }
    }

    pub(crate) fn clamp(&mut self, count: u64) {
        let (max_first, max_off) = self.max_pos(count);
        if self.first > max_first || (self.first == max_first && self.offset > max_off) {
            self.first = max_first;
            self.offset = max_off;
        }
        if self.offset < 0.0 {
            self.offset = 0.0;
        }
    }

    /// Scrolls by `dy` pixels (positive = down).
    pub(crate) fn by_px(&mut self, dy: f64, count: u64) {
        let total = self.offset + dy;
        let rows = (total / self.row_h).floor();
        let rest = total - rows * self.row_h;
        if rows < 0.0 {
            let back = floor_u64(-rows);
            if back > self.first {
                self.first = 0;
                self.offset = 0.0;
            } else {
                self.first -= back;
                self.offset = rest;
            }
        } else {
            self.first = self.first.saturating_add(floor_u64(rows));
            self.offset = rest;
        }
        self.clamp(count);
    }

    pub(crate) fn jump_to(&mut self, row: u64, count: u64) {
        self.first = row;
        self.offset = 0.0;
        self.clamp(count);
    }

    pub(crate) fn jump_end(&mut self, count: u64) {
        (self.first, self.offset) = self.max_pos(count);
    }

    /// Position as a fraction of the scroll range (for the scrollbar).
    pub(crate) fn fraction(&self, count: u64) -> f64 {
        let (mf, mo) = self.max_pos(count);
        let max = f64_of(mf) + mo / self.row_h;
        if max <= 0.0 {
            0.0
        } else {
            (f64_of(self.first) + self.offset / self.row_h) / max
        }
    }

    pub(crate) fn set_fraction(&mut self, f: f64, count: u64) {
        let (mf, mo) = self.max_pos(count);
        let pos = f.clamp(0.0, 1.0) * (f64_of(mf) + mo / self.row_h);
        self.first = floor_u64(pos);
        self.offset = (pos - pos.floor()) * self.row_h;
        self.clamp(count);
    }

    /// Rows intersecting the viewport.
    pub(crate) fn visible(&self, count: u64) -> Range<u64> {
        let n = ((self.offset + self.viewport_h) / self.row_h).ceil();
        let end = self.first.saturating_add(floor_u64(n)).min(count);
        self.first.min(end)..end
    }

    /// Scrolls the least amount that shows all of `row`.
    pub(crate) fn ensure_visible(&mut self, row: u64, count: u64) {
        if row < self.first || (row == self.first && self.offset > 0.0) {
            self.jump_to(row, count);
            return;
        }
        let bottom = f64_of(row - self.first + 1) - self.offset / self.row_h;
        let view = self.rows_in_view();
        if bottom > view {
            let whole = floor_u64(view);
            let frac = view - f64_of(whole);
            let top_of_next = row + 1;
            if frac == 0.0 {
                self.first = top_of_next.saturating_sub(whole);
                self.offset = 0.0;
            } else {
                self.first = top_of_next.saturating_sub(whole + 1);
                self.offset = (1.0 - frac) * self.row_h;
            }
            self.clamp(count);
        }
    }

    /// Scrollbar thumb `(top, height)` in a track of `track_h` pixels: proportional size with a
    /// 24 px minimum, position linear in the fraction, so it works for any row count.
    pub(crate) fn thumb(&self, track_h: f64, count: u64) -> (f64, f64) {
        let content = f64_of(count.max(1)) * self.row_h;
        let h = (track_h * (self.viewport_h / content)).clamp(24.0_f64.min(track_h), track_h);
        ((track_h - h) * self.fraction(count), h)
    }

    /// The fraction a thumb whose top is at `top` stands for.
    pub(crate) fn fraction_at(&self, top: f64, track_h: f64, count: u64) -> f64 {
        let h = self.thumb(track_h, count).1;
        top / (track_h - h).max(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIG: u64 = 46_235_721;

    fn s() -> Scroll {
        Scroll::new(28.0, 600.0)
    }

    #[test]
    fn end_position_is_flush_and_exact_at_46m_rows() {
        let mut sc = s();
        sc.jump_end(BIG);
        // 600 / 28 = 21.43 rows: the last 22 rows intersect, the first of them partly.
        assert_eq!(sc.visible(BIG), BIG - 22..BIG);
        let bottom = f64_of(sc.visible(BIG).end - sc.first) * sc.row_h - sc.offset;
        assert!((bottom - sc.viewport_h).abs() < 1e-9, "bottom {bottom}");
        assert!((sc.fraction(BIG) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn one_pixel_steps_move_one_pixel_near_the_end() {
        let mut sc = s();
        sc.jump_to(BIG - 100, BIG);
        for _ in 0..5 {
            let before = (sc.first, sc.offset);
            sc.by_px(1.0, BIG);
            let moved = f64_of(sc.first - before.0) * sc.row_h + (sc.offset - before.1);
            assert!((moved - 1.0).abs() < 1e-9);
        }
        sc.by_px(-1.0e12, BIG);
        assert_eq!((sc.first, sc.offset), (0, 0.0));
        sc.by_px(1.0e12, BIG);
        assert_eq!((sc.first, sc.offset), sc.max_pos(BIG));
    }

    #[test]
    fn fraction_round_trips() {
        let mut sc = s();
        for f in [0.0, 0.25, 0.5, 0.999, 1.0] {
            sc.set_fraction(f, BIG);
            assert!((sc.fraction(BIG) - f).abs() < 1e-9, "{f}");
        }
    }

    #[test]
    fn few_rows_never_scroll() {
        let mut sc = s();
        sc.by_px(500.0, 5);
        assert_eq!((sc.first, sc.offset), (0, 0.0));
        assert_eq!(sc.visible(5), 0..5);
        assert_eq!(sc.visible(0), 0..0);
        assert!((sc.fraction(0)).abs() < 1e-12);
    }

    #[test]
    fn ensure_visible_scrolls_minimally() {
        let mut sc = s();
        sc.ensure_visible(10, BIG);
        assert_eq!(sc.first, 0, "already visible");
        sc.ensure_visible(100, BIG);
        let v = sc.visible(BIG);
        assert_eq!(v.end, 101, "row 100 is the last row");
        let bottom = f64_of(v.end - sc.first) * sc.row_h - sc.offset;
        assert!((bottom - sc.viewport_h).abs() < 1e-9);
        sc.ensure_visible(50, BIG);
        assert_eq!((sc.first, sc.offset), (50, 0.0));
    }

    #[test]
    fn thumb_stays_in_track() {
        let mut sc = s();
        let (top, h) = sc.thumb(600.0, BIG);
        assert!((top).abs() < 1e-9 && (h - 24.0).abs() < 1e-9);
        sc.jump_end(BIG);
        let (top, h) = sc.thumb(600.0, BIG);
        assert!((top + h - 600.0).abs() < 1e-9);
        assert!((sc.fraction_at(top, 600.0, BIG) - 1.0).abs() < 1e-9);
    }
}

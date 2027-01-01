//! The overview's pie of the biggest objects: its geometry (the slices' angles, which slice is
//! under a point), where its size labels go (outside the pie on leader lines, never over each
//! other nor past the chart's edges: a label that does not fit is left out), and its painting.
//!
//! Angles are in radians from the top, clockwise. Coordinates are relative to the chart's
//! top left corner unless they say otherwise.

#![allow(clippy::many_single_char_names)] // geometry: c, r, angles s and e, as in the formulas

use std::f32::consts::{PI, TAU};

use gpui_kit::{
    App, Bounds, Hsla, PathBuilder, Pixels, Point, SharedString, TextAlign, TextRun, Window,
    bounds, font, point, px, size,
};

use crate::ui::style::{Palette, TEXT_SM};

/// The pie's diameter: it follows the window between these.
pub(crate) const MIN_D: f32 = 160.0;
pub(crate) const MAX_D: f32 = 300.0;
/// Room above and below the pie for the labels of its top and bottom slices.
pub(crate) const PAD_Y: f32 = 24.0;
/// A leader line: out from the pie along the slice's middle, then across to the label.
const LEAD: f32 = 14.0;
const ACROSS: f32 = 14.0;
/// Between a leader line's end and its label's text.
const TEXT_GAP: f32 = 4.0;
/// A label's line height.
pub(crate) const LABEL_H: f32 = 16.0;
/// Room beside the pie kept for the labels when the chart is narrow (a size is "999.9 MB").
pub(crate) const LABEL_W: f32 = 64.0;
/// How far the hovered or selected slice moves out.
pub(crate) const LIFT: f32 = 5.0;
/// The gap between slices, in the chart's background colour.
const GAP: f32 = 1.5;

/// The height of the chart for a pie of diameter `d`.
pub(crate) fn chart_h(d: f32) -> f32 {
    d + 2.0 * PAD_Y
}

/// The pie's diameter for a window of `w` x `h`.
pub(crate) fn diameter(w: f32, h: f32) -> f32 {
    (w * 0.28).min(h * 0.34).clamp(MIN_D, MAX_D)
}

/// The pie's radius in a chart of `w` x `h` laid out for diameter `d`: smaller when the chart
/// is too narrow for the pie and its labels.
pub(crate) fn radius(w: f32, h: f32, d: f32) -> f32 {
    let by_w = w / 2.0 - LEAD - ACROSS - TEXT_GAP - LABEL_W;
    let by_h = h / 2.0 - PAD_Y;
    (d / 2.0).min(by_w).min(by_h).max(MIN_D / 4.0)
}

/// Where each slice starts and ends: `values` as shares of their sum, clockwise from the top.
pub(crate) fn angles(values: &[u64]) -> Vec<(f32, f32)> {
    let total: u128 = values.iter().map(|&v| u128::from(v)).sum();
    let mut acc: u128 = 0;
    values
        .iter()
        .map(|&v| {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            // an angle to draw
            let at = |x: u128| {
                if total == 0 {
                    0.0
                } else {
                    (x as f64 / total as f64 * f64::from(TAU)) as f32
                }
            };
            let a = at(acc);
            acc += u128::from(v);
            (a, at(acc))
        })
        .collect()
}

/// The point at `angle` and distance `r` from `c`.
pub(crate) fn polar(c: (f32, f32), r: f32, angle: f32) -> (f32, f32) {
    (c.0 + r * angle.sin(), c.1 - r * angle.cos())
}

/// The slice under `at` (relative to the centre `c`), when it is on the pie.
pub(crate) fn slice_at(
    angles: &[(f32, f32)],
    c: (f32, f32),
    r: f32,
    at: (f32, f32),
) -> Option<usize> {
    let (dx, dy) = (at.0 - c.0, at.1 - c.1);
    if dx.hypot(dy) > r + LIFT {
        return None;
    }
    let a = dx.atan2(-dy).rem_euclid(TAU);
    angles.iter().position(|&(s, e)| e > s && a >= s && a < e)
}

/// Which of the palette's kind hues slice `i` of `n` object slices takes: they cycle, and the
/// last one differs from the first when no remainder slice sits between them.
pub(crate) fn hue(i: usize, n: usize, remainder_drawn: bool) -> usize {
    let h = i % HUES;
    if !remainder_drawn && n > 1 && i == n - 1 && h == 0 {
        1
    } else {
        h
    }
}

/// The hues the slices cycle through.
pub(crate) const HUES: usize = 6;

pub(crate) fn hues(p: &Palette) -> [Hsla; HUES] {
    [
        p.kind_class,
        p.kind_instance,
        p.kind_array,
        p.kind_thread,
        p.kind_loader,
        p.kind_root,
    ]
}

/// One label laid out: its slice, where its leader line runs and where its text goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Placed {
    pub slice: usize,
    /// The leader line: on the pie's edge, the bend, the end by the text.
    pub line: [(f32, f32); 3],
    /// The text's box.
    pub text: Bounds<Pixels>,
    pub right: bool,
}

/// Lays out one label per slice of `angles` (`widths` are the texts' widths) in a chart of
/// `area` for a pie of radius `r` at `c`, in two columns beside the pie. Labels are spread
/// apart vertically so none overlaps another; when a side has more than fit, the smallest
/// slices' labels are left out, as is any label that would leave the chart.
pub(crate) fn place_labels(
    angles: &[(f32, f32)],
    widths: &[f32],
    c: (f32, f32),
    r: f32,
    area: (f32, f32),
) -> Vec<Placed> {
    let mut out = Vec::new();
    for right in [true, false] {
        // (slice, wanted y, the slice's angle)
        let mut side: Vec<(usize, f32, f32)> = angles
            .iter()
            .enumerate()
            .filter(|&(_, &(s, e))| e - s > 0.0)
            .filter_map(|(i, &(s, e))| {
                let m = f32::midpoint(s, e);
                let on_right = m < PI;
                (on_right == right).then(|| (i, polar(c, r + LEAD, m).1, m))
            })
            .filter(|&(i, _, _)| {
                let w = widths.get(i).copied().unwrap_or(0.0);
                let col = if right {
                    c.0 + r + LEAD + ACROSS + TEXT_GAP + w
                } else {
                    c.0 - r - LEAD - ACROSS - TEXT_GAP - w
                };
                col <= area.0 && col >= 0.0
            })
            .collect();
        let top = LABEL_H / 2.0;
        let bottom = area.1 - LABEL_H / 2.0;
        // Too many for the height: the smallest slices go first.
        #[allow(clippy::cast_precision_loss)] // a handful of labels
        while !side.is_empty() && (side.len() - 1) as f32 * LABEL_H > bottom - top {
            let smallest = side
                .iter()
                .enumerate()
                .min_by(|a, b| {
                    let sweep = |i: usize| angles[i].1 - angles[i].0;
                    sweep(a.1.0).total_cmp(&sweep(b.1.0))
                })
                .map(|(k, _)| k);
            if let Some(k) = smallest {
                side.remove(k);
            }
        }
        side.sort_by(|a, b| a.1.total_cmp(&b.1));
        let mut ys: Vec<f32> = side.iter().map(|s| s.1.clamp(top, bottom)).collect();
        for k in 1..ys.len() {
            ys[k] = ys[k].max(ys[k - 1] + LABEL_H);
        }
        if let Some(last) = ys.last_mut() {
            *last = last.min(bottom);
        }
        for k in (0..ys.len().saturating_sub(1)).rev() {
            ys[k] = ys[k].min(ys[k + 1] - LABEL_H);
        }
        let sign = if right { 1.0 } else { -1.0 };
        let col = c.0 + sign * (r + LEAD + ACROSS);
        for (&(i, _, m), &y) in side.iter().zip(&ys) {
            let edge = polar(c, r + 1.0, m);
            let wanted = polar(c, r + LEAD, m);
            // The bend stays outside the pie when the label moved up or down.
            let dy = y - c.1;
            let clear = ((r + LEAD / 2.0).powi(2) - dy * dy).max(0.0).sqrt();
            let bend_x = c.0 + sign * (wanted.0 - c.0).abs().max(clear);
            let w = widths.get(i).copied().unwrap_or(0.0);
            let x = if right {
                col + TEXT_GAP
            } else {
                col - TEXT_GAP - w
            };
            out.push(Placed {
                slice: i,
                line: [edge, (bend_x, y), (col, y)],
                text: bounds(
                    point(px(x), px(y - LABEL_H / 2.0)),
                    size(px(w), px(LABEL_H)),
                ),
                right,
            });
        }
    }
    out
}

/// What the chart paints, in the frame's order.
pub(crate) struct Paint<'a> {
    /// The pie's centre and radius.
    pub c: (f32, f32),
    pub r: f32,
    pub placed: &'a [Placed],
    pub family: &'a SharedString,
    pub angles: &'a [(f32, f32)],
    pub colors: &'a [Hsla],
    /// The slices moved out (hovered, selected, the keyboard's).
    pub lifted: &'a [usize],
    /// The selected slice, outlined in the accent colour.
    pub selected: Option<usize>,
    pub labels: &'a [SharedString],
    pub p: &'a Palette,
}

fn pt(origin: Point<Pixels>, a: (f32, f32)) -> Point<Pixels> {
    point(origin.x + px(a.0), origin.y + px(a.1))
}

/// One slice, moved out by `lift` along its middle.
fn slice_path(
    origin: Point<Pixels>,
    c: (f32, f32),
    r: f32,
    (s, e): (f32, f32),
    lift: f32,
) -> Option<gpui_kit::Path> {
    let m = f32::midpoint(s, e);
    let c = polar(c, lift, m);
    let mut b = PathBuilder::fill();
    if e - s >= TAU - 1e-4 {
        // A whole circle: two halves.
        b.move_to(pt(origin, polar(c, r, 0.0)));
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            false,
            true,
            pt(origin, polar(c, r, PI)),
        );
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            false,
            true,
            pt(origin, polar(c, r, 0.0)),
        );
    } else {
        b.move_to(pt(origin, c));
        b.line_to(pt(origin, polar(c, r, s)));
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            e - s > PI,
            true,
            pt(origin, polar(c, r, e)),
        );
    }
    b.close();
    b.build().ok()
}

fn line_path(origin: Point<Pixels>, pts: &[(f32, f32)], width: f32) -> Option<gpui_kit::Path> {
    let mut b = PathBuilder::stroke(px(width));
    let (first, rest) = pts.split_first()?;
    b.move_to(pt(origin, *first));
    for &q in rest {
        b.line_to(pt(origin, q));
    }
    b.build().ok()
}

/// A text run of `len` bytes in the interface font.
fn run(len: usize, family: SharedString, color: Hsla) -> TextRun {
    TextRun {
        len,
        font: font(family),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

/// The labels' widths, as `window` shapes them.
pub(crate) fn measure(labels: &[SharedString], family: &SharedString, window: &Window) -> Vec<f32> {
    labels
        .iter()
        .map(|l| {
            let line = window.text_system().shape_line(
                l.clone(),
                px(TEXT_SM),
                &[run(l.len(), family.clone(), Hsla::default())],
                None,
            );
            f32::from(line.width)
        })
        .collect()
}

/// Paints the pie and its labels in `b` (the chart's bounds in the window).
pub(crate) fn paint(b: Bounds<Pixels>, what: &Paint<'_>, window: &mut Window, cx: &mut App) {
    let o = b.origin;
    let (c, r, p, family) = (what.c, what.r, what.p, what.family);
    let lift = |i: usize| if what.lifted.contains(&i) { LIFT } else { 0.0 };
    for (i, &a) in what.angles.iter().enumerate() {
        if a.1 - a.0 <= 0.0 {
            continue;
        }
        if let Some(path) = slice_path(o, c, r, a, lift(i)) {
            window.paint_path(path, what.colors.get(i).copied().unwrap_or(p.track));
        }
    }
    // The gaps: a line in the background colour along every edge between two slices.
    let drawn = what.angles.iter().filter(|a| a.1 - a.0 > 0.0).count();
    if drawn > 1 {
        for (i, &(s, e)) in what.angles.iter().enumerate() {
            if e - s <= 0.0 {
                continue;
            }
            for edge in [s, e] {
                let reach = r + lift(i) + 2.0;
                let from = polar(c, lift(i), f32::midpoint(s, e));
                if let Some(path) = line_path(o, &[from, polar(from, reach, edge)], GAP) {
                    window.paint_path(path, p.canvas);
                }
            }
        }
    }
    if let Some(i) = what.selected
        && let Some(&(s, e)) = what.angles.get(i)
        && e - s > 0.0
    {
        let m = f32::midpoint(s, e);
        let cc = polar(c, lift(i), m);
        let steps = ((e - s) * r / 3.0).ceil().max(2.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // a few hundred
        let n = steps as usize;
        #[allow(clippy::cast_precision_loss)]
        let arc: Vec<(f32, f32)> = (0..=n)
            .map(|k| polar(cc, r + 3.0, s + (e - s) * k as f32 / n as f32))
            .collect();
        if let Some(path) = line_path(o, &arc, 2.0) {
            window.paint_path(path, p.accent);
        }
    }
    for l in what.placed {
        if let Some(path) = line_path(o, &l.line, 1.0) {
            window.paint_path(path, p.border_strong);
        }
        let Some(text) = what.labels.get(l.slice) else {
            continue;
        };
        let color = if what.lifted.contains(&l.slice) {
            p.text
        } else {
            p.text_muted
        };
        let line = window.text_system().shape_line(
            text.clone(),
            px(TEXT_SM),
            &[run(text.len(), family.clone(), color)],
            None,
        );
        let at = point(o.x + l.text.origin.x, o.y + l.text.origin.y);
        let _ = line.paint(at, px(LABEL_H), TextAlign::Left, None, window, cx);
    }
}

/// The placeholder: a ring in the track colour where the pie will be.
pub(crate) fn paint_ring(
    b: Bounds<Pixels>,
    c: (f32, f32),
    r: f32,
    p: &Palette,
    window: &mut Window,
) {
    let o = b.origin;
    if let Some(path) = slice_path(o, c, r, (0.0, TAU), 0.0) {
        window.paint_path(path, p.track);
    }
    if let Some(path) = slice_path(o, c, r * 0.72, (0.0, TAU), 0.0) {
        window.paint_path(path, p.canvas);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
        a.origin.x < b.origin.x + b.size.width
            && b.origin.x < a.origin.x + a.size.width
            && a.origin.y < b.origin.y + b.size.height
            && b.origin.y < a.origin.y + a.size.height
    }

    #[test]
    fn angles_cover_the_circle_in_order() {
        let a = angles(&[50, 30, 20]);
        assert_eq!(a[0].0, 0.0);
        assert!((a[2].1 - TAU).abs() < 1e-5);
        assert!(a.windows(2).all(|w| (w[0].1 - w[1].0).abs() < 1e-6));
        assert!((a[0].1 - PI).abs() < 1e-5);
    }

    #[test]
    fn the_slice_under_a_point() {
        let a = angles(&[1, 1, 2]);
        let c = (100.0, 100.0);
        // Right of the centre: a quarter turn, the end of the first slice's half.
        assert_eq!(slice_at(&a, c, 50.0, (140.0, 99.0)), Some(0));
        assert_eq!(slice_at(&a, c, 50.0, (140.0, 101.0)), Some(1));
        assert_eq!(slice_at(&a, c, 50.0, (60.0, 100.0)), Some(2));
        assert_eq!(slice_at(&a, c, 50.0, (200.0, 100.0)), None);
    }

    #[test]
    fn neighbouring_slices_differ_in_hue() {
        for n in 1..=12 {
            for remainder in [true, false] {
                let h: Vec<usize> = (0..n).map(|i| hue(i, n, remainder)).collect();
                assert!(h.windows(2).all(|w| w[0] != w[1]), "{n} {h:?}");
                if !remainder && n > 1 {
                    assert_ne!(h[0], h[n - 1], "{n}");
                }
            }
        }
    }

    #[test]
    fn labels_never_overlap_nor_leave_the_chart() {
        // Many thin slices on one side, a big one on the other.
        let mut values = vec![1000];
        values.extend(std::iter::repeat_n(12, 14));
        let a = angles(&values);
        let widths = vec![58.0; a.len()];
        for (w, h) in [(700.0, 348.0), (420.0, 260.0), (300.0, 200.0)] {
            let d = diameter(w, 2000.0).min(h - 2.0 * PAD_Y);
            let r = radius(w, h, d);
            let c = (w / 2.0, h / 2.0);
            let placed = place_labels(&a, &widths, c, r, (w, h));
            assert!(placed.len() > 2, "{}", placed.len());
            for (i, x) in placed.iter().enumerate() {
                let t = x.text;
                assert!(
                    t.origin.x >= px(0.) && t.origin.x + t.size.width <= px(w),
                    "{t:?}"
                );
                assert!(
                    t.origin.y >= px(0.) && t.origin.y + t.size.height <= px(h),
                    "{t:?}"
                );
                // Clear of the pie, lifted slices too.
                if x.right {
                    assert!(f32::from(t.origin.x) > c.0 + r + LIFT, "{t:?} in the pie");
                } else {
                    let end = f32::from(t.origin.x + t.size.width);
                    assert!(end < c.0 - r - LIFT, "{t:?} in the pie");
                }
                for y in &placed[i + 1..] {
                    assert!(!overlaps(t, y.text), "{t:?} {:?}", y.text);
                }
            }
        }
    }

    #[test]
    fn a_label_too_wide_for_the_chart_is_left_out() {
        let a = angles(&[1, 1]);
        let placed = place_labels(&a, &[20.0, 400.0], (150.0, 100.0), 60.0, (300.0, 200.0));
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].slice, 0);
    }
}

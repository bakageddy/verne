//! `--bench`: drives both tables programmatically for ~10 s, checks every
//! frame's layout (row indices and pixel positions), prints JSON and quits.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::*;

use crate::SpikeApp;
use crate::data::{PagedModel, TABLE_ROWS};
use crate::tree::{BIG_CHILDREN, CHAIN_DEPTH, TOP_LEVEL, TreeModel};
use crate::vtable::{LayoutProbe, TableModel, VTable};

// ---------------------------------------------------------------- frame clock

pub struct FrameClock {
    started: Instant,
    pub first_paint: Option<Duration>,
    render_start: Option<Instant>,
    prev_render_start: Option<Instant>,
    /// (interval since previous frame, render-start -> paint-end) of the last painted frame.
    pub last: Option<(f64, f64)>,
}

impl FrameClock {
    pub fn new(started: Instant) -> Self {
        Self { started, first_paint: None, render_start: None, prev_render_start: None, last: None }
    }
    pub fn render_start(&mut self) {
        self.prev_render_start = self.render_start.replace(Instant::now());
    }
    pub fn paint_end(&mut self) {
        let now = Instant::now();
        self.first_paint.get_or_insert(now - self.started);
        if let Some(rs) = self.render_start {
            let cpu = (now - rs).as_secs_f64() * 1e3;
            let interval = self.prev_render_start.map(|p| (rs - p).as_secs_f64() * 1e3).unwrap_or(0.0);
            self.last = Some((interval, cpu));
        }
    }
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg").unwrap_or_default().split_whitespace().take(3).collect::<Vec<_>>().join(" ")
}

pub fn rss_kb() -> u64 {
    rss().0
}

fn rss() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = |key: &str| {
        s.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (kb("VmRSS:"), kb("VmHWM:"))
}

// ---------------------------------------------------------------- layout check

#[derive(Clone, Copy, Debug)]
pub struct Vis {
    pub first: u64,
    pub last: u64,
    pub last_full: u64,
    pub bottom_gap: f64,
}

/// Verify the rows laid out last frame against the scroll state that produced them.
fn verify<M: TableModel>(t: &VTable<M>, p: &LayoutProbe) -> Result<Vis, String> {
    let body = p.body.ok_or("no body bounds")?;
    let want = t.visible_rows();
    if p.rows.len() as u64 != want.end - want.start {
        return Err(format!("laid out {} rows, expected {:?}", p.rows.len(), want));
    }
    let rh = f64::from(t.row_h);
    let off = f64::from(t.offset);
    let h = f64::from(body.size.height);
    let mut last_full = None;
    let mut prev_y: Option<f64> = None;
    for (i, (r, b)) in p.rows.iter().enumerate() {
        if *r != want.start + i as u64 {
            return Err(format!("row #{i} is {r}, expected {} (gap or repeat)", want.start + i as u64));
        }
        // GPUI snaps element origins to whole pixels, so a row may sit up to
        // 1 px from its exact fractional position; consecutive rows must still
        // be exactly one row height apart (checked when the snap is stable).
        let y = f64::from(b.origin.y - body.origin.y);
        let exp = i as f64 * rh - off;
        if (y - exp).abs() >= 1.0 || (f64::from(b.size.height) - (rh - 1.0)).abs() > 0.01 {
            return Err(format!("row {r} at y={y:.3} h={:.3}, expected y={exp:.3} h={}", f64::from(b.size.height), rh - 1.0));
        }
        if let Some(py) = prev_y {
            if ((y - py) - rh).abs() > 1.0 {
                return Err(format!("row {r} is {:.3}px below the previous row", y - py));
            }
        }
        prev_y = Some(y);
        if y + rh <= h + 0.01 {
            last_full = Some(*r);
        }
    }
    let (first, lastb) = match (p.rows.first(), p.rows.last()) {
        (Some(f), Some(l)) => (f, l),
        _ => return Err("no rows".into()),
    };
    if f64::from(lastb.1.origin.y - body.origin.y) >= h + 1.0 {
        return Err("last laid-out row is below the viewport".into());
    }
    let bottom = f64::from(lastb.1.origin.y - body.origin.y) + rh;
    Ok(Vis { first: first.0, last: lastb.0, last_full: last_full.unwrap_or(first.0), bottom_gap: h - bottom })
}

// ---------------------------------------------------------------- bench

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Warmup,
    TableSweep,
    TablePaging,
    WheelKeys,
    Fill,
    Tree,
    Done,
}

struct Sample {
    phase: Phase,
    interval: f64,
    cpu: f64,
}

pub struct Bench {
    table: Entity<VTable<PagedModel>>,
    tree: Entity<VTable<TreeModel>>,
    probe_table: Rc<RefCell<LayoutProbe>>,
    probe_tree: Rc<RefCell<LayoutProbe>>,
    phase: Phase,
    frame_in_phase: u64,
    phase_start: Instant,
    last_rendered_tab: Option<usize>,
    prev_vis: Option<Vis>,
    samples: Vec<Sample>,
    csv: String,
    errors: Vec<String>,
    checks: Vec<(String, bool, String)>,
    fields: Vec<(String, String)>,
    frames_checked: u64,
    error_count: u64,
    warmup_errors: Vec<String>,
    rss_idle: (u64, u64),
    chain_us: Vec<f64>,
    placeholder_cells: u64,
    frames_with_placeholders: u64,
    load_start: String,
    fill_started: Option<Instant>,
    done: bool,
}

impl Bench {
    pub fn new(table: &Entity<VTable<PagedModel>>, tree: &Entity<VTable<TreeModel>>) -> Self {
        Self {
            table: table.clone(),
            tree: tree.clone(),
            probe_table: Rc::default(),
            probe_tree: Rc::default(),
            phase: Phase::Warmup,
            frame_in_phase: 0,
            phase_start: Instant::now(),
            last_rendered_tab: None,
            prev_vis: None,
            samples: Vec::new(),
            csv: "phase,frame,first_visible,last_visible,offset_px,placeholders,interval_ms,cpu_ms\n".into(),
            errors: Vec::new(),
            checks: Vec::new(),
            fields: Vec::new(),
            frames_checked: 0,
            error_count: 0,
            warmup_errors: Vec::new(),
            rss_idle: (0, 0),
            chain_us: Vec::new(),
            placeholder_cells: 0,
            frames_with_placeholders: 0,
            load_start: loadavg(),
            fill_started: None,
            done: false,
        }
    }

    fn check(&mut self, name: &str, ok: bool, detail: String) {
        self.checks.push((name.into(), ok, detail));
    }

    fn next_phase(&mut self, p: Phase) {
        self.phase = p;
        self.frame_in_phase = 0;
        self.phase_start = Instant::now();
        self.prev_vis = None;
    }

    pub fn on_frame(&mut self, app: &mut SpikeApp, window: &mut Window, cx: &mut Context<SpikeApp>) {
        if self.done {
            return;
        }
        let first = self.frame_in_phase == 0 && self.phase == Phase::Warmup && self.samples.is_empty();
        if first {
            let (pt, pr) = (self.probe_table.clone(), self.probe_tree.clone());
            self.table.update(cx, |t, _| t.probe = Some(pt));
            self.tree.update(cx, |t, _| t.probe = Some(pr));
        }

        // 1. Check what the previous frame laid out.
        let mut vis = None;
        let mut placeholders = 0;
        if let Some(tab) = self.last_rendered_tab {
            let res = match tab {
                0 => {
                    let p = self.probe_table.borrow();
                    placeholders = p.placeholders;
                    if self.phase != Phase::Warmup {
                        self.placeholder_cells += placeholders;
                        self.frames_with_placeholders += (placeholders > 0) as u64;
                    }
                    verify(self.table.read(cx), &p)
                }
                _ => verify(self.tree.read(cx), &self.probe_tree.borrow()),
            };
            self.frames_checked += 1;
            match res {
                Ok(v) => vis = Some(v),
                Err(e) if self.phase == Phase::Warmup => {
                    self.warmup_errors.push(e);
                }
                Err(e) => {
                    self.error_count += 1;
                    if self.errors.len() < 20 {
                        self.errors.push(format!("{:?} frame {}: {e}", self.phase, self.frame_in_phase));
                    }
                }
            }
        }
        if let Some((interval, cpu)) = app.frame.borrow().last {
            if self.last_rendered_tab.is_some() {
                if self.phase != Phase::Warmup || self.frame_in_phase >= 10 {
                    self.samples.push(Sample { phase: self.phase, interval, cpu });
                }
                let (f, l) = vis.map(|v| (v.first as i64, v.last as i64)).unwrap_or((-1, -1));
                let off = if app.tab == 0 { self.table.read(cx).offset } else { self.tree.read(cx).offset };
                let _ = writeln!(self.csv, "{:?},{},{f},{l},{:.3},{placeholders},{interval:.3},{cpu:.3}",
                    self.phase, self.frame_in_phase, f64::from(off));
            }
        }

        // 2. Advance the script.
        let t = self.phase_start.elapsed().as_secs_f64();
        let n = self.frame_in_phase;
        self.frame_in_phase += 1;
        match self.phase {
            Phase::Warmup => {
                if n == 24 {
                    self.rss_idle = rss();
                    self.next_phase(Phase::TableSweep);
                }
            }
            Phase::TableSweep => {
                if let Some(v) = vis {
                    if let Some(p) = self.prev_vis {
                        if v.first < p.first {
                            self.errors.push(format!("sweep went backwards at frame {n}"));
                        }
                    }
                    self.prev_vis = Some(v);
                }
                if t < 2.5 {
                    self.table.update(cx, |tb, cx| { tb.set_fraction(t / 2.5); cx.notify(); });
                } else if t < 2.8 {
                    self.table.update(cx, |tb, cx| { tb.set_fraction(1.0); cx.notify(); });
                } else {
                    let v = vis.unwrap_or(Vis { first: 0, last: 0, last_full: 0, bottom_gap: -1.0 });
                    self.check("sweep_reaches_last_row", v.last == TABLE_ROWS - 1 && v.last_full == TABLE_ROWS - 1,
                        format!("last visible {} last fully visible {}", v.last, v.last_full));
                    self.check("last_row_bottom_flush_with_viewport", v.bottom_gap.abs() < 0.01,
                        format!("gap {:.4}px", v.bottom_gap));
                    self.fields.push(("table_sweep_frames".into(), n.to_string()));
                    self.next_phase(Phase::TablePaging);
                }
            }
            Phase::TablePaging => {
                // 3 regions x 20 frames, one exact page (fully visible rows) per frame.
                let full = self.table.read(cx).full_rows_in_view();
                let region = n / 20;
                let k = n % 20;
                // vis belongs to the step issued last frame; k == 1 is the first
                // frame of a new region, so it is not compared with the previous one.
                if let (Some(v), Some(p)) = (vis, self.prev_vis) {
                    let clamped_at_end = v.last == TABLE_ROWS - 1 && v.first <= p.last_full + 1;
                    if k != 1 && v.first != p.last_full + 1 && !clamped_at_end {
                        self.errors.push(format!("paging gap/repeat: prev last_full {} then first {}", p.last_full, v.first));
                    }
                }
                self.prev_vis = vis;
                if region < 3 {
                    let start = [0, TABLE_ROWS / 2, TABLE_ROWS - 15 * full][region as usize];
                    self.table.update(cx, |tb, cx| { tb.scroll_to_row(start + k * full); cx.notify(); });
                } else {
                    let v = vis.unwrap_or(Vis { first: 0, last: 0, last_full: 0, bottom_gap: -1.0 });
                    self.check("paging_ends_on_last_row", v.last == TABLE_ROWS - 1, format!("last visible {}", v.last));
                    self.next_phase(Phase::WheelKeys);
                }
            }
            Phase::WheelKeys => self.wheel_keys(n, vis, window, cx),
            Phase::Fill => {
                if n == 0 {
                    self.table.update(cx, |tb, cx| { tb.scroll_to_row(TABLE_ROWS / 3 + 12_345); cx.notify(); });
                    self.fill_started = Some(Instant::now());
                } else if n >= 2 && placeholders == 0 {
                    let ms = self.fill_started.map(|s| s.elapsed().as_secs_f64() * 1e3).unwrap_or(0.0);
                    self.fields.push(("fill_after_jump_ms".into(), format!("{ms:.1}")));
                    self.fields.push(("fill_after_jump_frames".into(), n.to_string()));
                    app.tab = 1;
                    let vh = self.table.read(cx).viewport_h;
                    self.tree.update(cx, |t, _| t.viewport_h = vh); // same glue as the demo's tab click
                    self.tree.read(cx).focus.clone().focus(window, cx);
                    self.next_phase(Phase::Tree);
                } else if n > 120 {
                    self.errors.push("visible rows never filled".into());
                    app.tab = 1;
                    self.next_phase(Phase::Tree);
                }
            }
            Phase::Tree => self.tree_script(n, t, vis, cx),
            Phase::Done => {
                self.finish(&app.frame.borrow(), "completed");
                cx.quit();
            }
        }
        self.last_rendered_tab = Some(app.tab);
    }

    fn wheel_keys(&mut self, n: u64, vis: Option<Vis>, window: &mut Window, cx: &mut Context<SpikeApp>) {
        let last = TABLE_ROWS - 1;
        let pos = |b: &Self, cx: &App| {
            let t = b.table.read(cx);
            (t.first_row, f64::from(t.offset), t.selected)
        };
        let center = self.probe_table.borrow().body.map(|b| b.center()).unwrap_or(point(px(300.), px(300.)));
        let wheel = |window: &mut Window, cx: &mut App, d: ScrollDelta| crate::stock::scroll_event(window, cx, center, d);
        let key = |window: &mut Window, cx: &mut App, k: &'static str| {
            window.dispatch_keystroke(Keystroke::parse(k).expect("keystroke"), cx);
        };
        thread_local! { static BEFORE: std::cell::Cell<(u64, f64)> = const { std::cell::Cell::new((0, 0.0)) }; }
        thread_local! { static DRAG: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) }; }
        let mouse = |window: &mut Window, cx: &mut App, e: PlatformInput| { window.dispatch_event(e, cx); };
        let click = |window: &mut Window, cx: &mut App, p: Point<Pixels>, b: MouseButton| {
            window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: p, ..Default::default() }), cx);
            window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent { button: b, position: p, click_count: 1, ..Default::default() }), cx);
            window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button: b, position: p, click_count: 1, ..Default::default() }), cx);
        };
        let lh = f64::from(window.line_height());
        match n {
            0 => {
                self.table.read(cx).focus.clone().focus(window, cx);
                self.table.update(cx, |tb, cx| { tb.scroll_to_row(last - 100); cx.notify(); });
            }
            1..=5 => {
                let (f, o, _) = pos(self, cx);
                if n > 1 {
                    let (bf, bo) = BEFORE.get();
                    let moved = (f as f64 - bf as f64) * 28.0 + (o - bo);
                    self.check(&format!("wheel_1px_near_end_{n}"), (moved - 1.0).abs() < 0.01, format!("moved {moved:.3}px"));
                }
                BEFORE.set((f, o));
                wheel(window, cx, ScrollDelta::Pixels(point(px(0.), px(-1.))));
            }
            6 => {
                let (f, o, _) = pos(self, cx);
                let (bf, bo) = BEFORE.get();
                let moved = (f as f64 - bf as f64) * 28.0 + (o - bo);
                self.check("wheel_1px_near_end_6", (moved - 1.0).abs() < 0.01, format!("moved {moved:.3}px"));
                BEFORE.set((f, o));
                wheel(window, cx, ScrollDelta::Lines(point(0., -3.)));
            }
            7 => {
                let (f, o, _) = pos(self, cx);
                let (bf, bo) = BEFORE.get();
                let moved = (f as f64 - bf as f64) * 28.0 + (o - bo);
                self.check("wheel_3_lines_near_end", (moved - 3.0 * lh).abs() < 0.01, format!("moved {moved:.3}px, line height {lh}"));
                wheel(window, cx, ScrollDelta::Pixels(point(px(0.), px(-1.0e7))));
            }
            8 => {
                let v = vis.map(|v| v.last).unwrap_or(0);
                self.check("wheel_huge_delta_clamps_to_last_row", v == last, format!("last visible {v}"));
                key(window, cx, "home");
            }
            9 => {
                let (f, o, s) = pos(self, cx);
                self.check("key_home", f == 0 && o == 0.0 && s == Some(0), format!("first {f} offset {o} sel {s:?}"));
                key(window, cx, "end");
            }
            10 => {
                let (_, _, s) = pos(self, cx);
                let v = vis.map(|v| v.last_full).unwrap_or(0);
                self.check("key_end_selects_and_shows_last_row", s == Some(last) && v == last, format!("sel {s:?} last fully visible {v}"));
                key(window, cx, "up");
            }
            11 | 12 => key(window, cx, "up"),
            13 => {
                let (_, _, s) = pos(self, cx);
                self.check("key_up_x3", s == Some(last - 3), format!("sel {s:?}"));
                key(window, cx, "pageup");
            }
            14 => {
                let (f, _, s) = pos(self, cx);
                let full = self.table.read(cx).full_rows_in_view();
                let v = vis.unwrap_or(Vis { first: 0, last: 0, last_full: 0, bottom_gap: 0.0 });
                let ok = s == Some(last - 3 - full) && s.is_some_and(|s| s >= v.first && s <= v.last_full);
                self.check("key_pageup_moves_one_page_and_keeps_selection_visible", ok, format!("sel {s:?} first {f} full {full}"));
                key(window, cx, "down");
            }
            15 => {
                let (_, _, s) = pos(self, cx);
                self.check("key_down", s == Some(last - 2 - self.table.read(cx).full_rows_in_view()), format!("sel {s:?}"));
                // Scrollbar: set by fraction as a thumb drag would.
                self.table.update(cx, |tb, cx| { tb.set_fraction(0.5); cx.notify(); });
            }
            16 => {
                let f = self.table.read(cx).fraction();
                let v = vis.map(|v| v.first).unwrap_or(0);
                let expect = (self.table.read(cx).max_pos().0 as f64 * 0.5) as u64;
                self.check("scrollbar_fraction_0.5", (f - 0.5).abs() < 1e-9 && v.abs_diff(expect) <= 1, format!("fraction {f} first {v}"));
                // Header click on "Retained" (column 3) -> sort request.
                let p = self.header_point(3, cx);
                click(window, cx, p, MouseButton::Left);
            }
            17 => {
                let t = self.table.read(cx);
                self.check("header_click_reports_sort_request", t.sort == Some((3, true)), format!("sort {:?} status '{}'", t.sort, t.status));
                let p = self.header_point(3, cx);
                click(window, cx, p, MouseButton::Left);
            }
            18 => {
                let s = self.table.read(cx).sort;
                self.check("header_click_again_toggles_direction", s == Some((3, false)), format!("sort {s:?}"));
                // Column resize: drag the right edge of column 1 by +80 px.
                let t = self.table.read(cx);
                let hb = t.header_bounds.get();
                let x = hb.origin.x + t.widths[0] + t.widths[1] - px(2.);
                let y = hb.center().y;
                BEFORE.set((0, f64::from(t.widths[1])));
                mouse(window, cx, PlatformInput::MouseDown(MouseDownEvent { button: MouseButton::Left, position: point(x, y), click_count: 1, ..Default::default() }));
                DRAG.set((f64::from(x), f64::from(y)));
            }
            19..=22 => {
                let (x, y) = DRAG.get();
                let pos = point(px((x + 20.0 * (n - 18) as f64) as f32), px(y as f32));
                mouse(window, cx, PlatformInput::MouseMove(MouseMoveEvent { position: pos, pressed_button: Some(MouseButton::Left), ..Default::default() }));
            }
            23 => {
                let (x, y) = DRAG.get();
                mouse(window, cx, PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position: point(px((x + 80.0) as f32), px(y as f32)), click_count: 1, ..Default::default() }));
            }
            24 => {
                let w = f64::from(self.table.read(cx).widths[1]);
                let before = BEFORE.get().1;
                self.check("column_resize_drag_plus_80px", (w - before - 80.0).abs() <= 1.0, format!("width {before} -> {w}"));
                // Scrollbar thumb drag: grab the thumb centre and drag it to 25% of the track.
                let t = self.table.read(cx);
                let tb = t.track_bounds.get();
                let (top, th) = t.thumb(f64::from(tb.size.height));
                let x = f64::from(tb.center().x);
                let y = f64::from(tb.origin.y) + top + th / 2.0;
                mouse(window, cx, PlatformInput::MouseDown(MouseDownEvent { button: MouseButton::Left, position: point(px(x as f32), px(y as f32)), click_count: 1, ..Default::default() }));
                let target = f64::from(tb.origin.y) + (f64::from(tb.size.height) - th) * 0.25 + th / 2.0;
                DRAG.set((x, y));
                BEFORE.set((0, target));
            }
            25..=28 => {
                let (x, y) = DRAG.get();
                let target = BEFORE.get().1;
                let yy = y + (target - y) * (n - 24) as f64 / 4.0;
                mouse(window, cx, PlatformInput::MouseMove(MouseMoveEvent { position: point(px(x as f32), px(yy as f32)), pressed_button: Some(MouseButton::Left), ..Default::default() }));
            }
            29 => {
                let (x, _) = DRAG.get();
                let target = BEFORE.get().1;
                mouse(window, cx, PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position: point(px(x as f32), px(target as f32)), click_count: 1, ..Default::default() }));
            }
            30 => {
                let f = self.table.read(cx).fraction();
                self.check("scrollbar_thumb_drag_to_25pct", (f - 0.25).abs() < 0.002, format!("fraction {f:.5} first {}", self.table.read(cx).first_row));
                // Right-click a row -> context menu for that row.
                let b = self.probe_table.borrow().body.unwrap_or_default();
                let p = point(b.origin.x + px(200.), b.origin.y + px(28. * 3. + 10.));
                click(window, cx, p, MouseButton::Right);
            }
            31 => {
                let t = self.table.read(cx);
                let expect = t.first_row + 3 + if f64::from(t.offset) > 10.0 { 1 } else { 0 };
                let _ = expect;
                self.check("right_click_selects_row_for_context_menu", t.selected.is_some_and(|s| s >= t.first_row && s <= t.first_row + 4),
                    format!("selected {:?} first {}", t.selected, t.first_row));
                key(window, cx, "escape");
                self.next_phase(Phase::Fill);
            }
            _ => {}
        }
    }

    fn header_point(&self, col: usize, cx: &App) -> Point<Pixels> {
        let t = self.table.read(cx);
        let hb = t.header_bounds.get();
        let left: Pixels = t.widths[..col].iter().copied().fold(px(0.), |a, b| a + b);
        point(hb.origin.x + left + t.widths[col] / 2., hb.center().y)
    }

    fn tree_script(&mut self, n: u64, t: f64, vis: Option<Vis>, cx: &mut Context<SpikeApp>) {
        let chain_row = BIG_CHILDREN + 1;
        let time_toggle = |b: &Self, row: u64, cx: &mut Context<SpikeApp>| {
            b.tree.update(cx, |tr, cx| {
                let s = Instant::now();
                let d = tr.toggle(row, cx);
                (s.elapsed().as_secs_f64() * 1e6, d)
            })
        };
        thread_local! { static T0: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) }; }
        match n {
            0 => {}
            1 => {
                let (us, d) = time_toggle(self, 0, cx);
                self.fields.push(("tree_expand_1M_children_us".into(), format!("{us:.1}")));
                self.check("tree_expand_big_adds_1M_rows", d == Some(BIG_CHILDREN as i64), format!("{d:?}"));
            }
            2 => {
                // Frame right after the big expand is the "did it stall" frame.
                let cpu = self.samples.last().map(|s| s.cpu).unwrap_or(0.0);
                self.fields.push(("tree_frame_after_expand_cpu_ms".into(), format!("{cpu:.3}")));
                T0.set(t);
            }
            _ if n < 1000 && t - T0.get() < 1.5 => {
                let f = (t - T0.get()) / 1.5;
                self.tree.update(cx, |tr, cx| { tr.set_fraction(f); cx.notify(); });
            }
            _ => self.tree_tail(n, chain_row, vis, cx),
        }
        let _ = time_toggle;
    }

    fn tree_tail(&mut self, _n: u64, chain_row: u64, vis: Option<Vis>, cx: &mut Context<SpikeApp>) {
        // Sub-steps keyed on a counter stored in frame_in_phase offsets.
        thread_local! { static STEP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
        let step = STEP.get();
        STEP.set(step + 1);
        let tree = self.tree.clone();
        let toggle = |row: u64, cx: &mut Context<SpikeApp>| {
            tree.update(cx, |tr, cx| {
                let s = Instant::now();
                let d = tr.toggle(row, cx);
                (s.elapsed().as_secs_f64() * 1e6, d)
            })
        };
        match step {
            0 => {
                self.tree.update(cx, |tr, cx| { tr.scroll_to_row(chain_row); cx.notify(); });
            }
            1..=10 => {
                for j in 0..5 {
                    let k = (step - 1) * 5 + j; // 0..50
                    let (us, d) = toggle(chain_row + k, cx);
                    if d != Some(3) {
                        self.errors.push(format!("chain expand {k} returned {d:?}"));
                    }
                    self.chain_us.push(us);
                }
                self.tree.update(cx, |tr, cx| { tr.select(chain_row + step * 5, cx); });
            }
            11 => {
                let deepest = chain_row + CHAIN_DEPTH as u64;
                let info = self.tree.read(cx).model.tree_info(deepest);
                let shown = vis.is_some_and(|v| v.first <= deepest && deepest <= v.last);
                self.check("tree_depth_50_row_visible", info.is_some_and(|i| i.depth == CHAIN_DEPTH) && shown,
                    format!("{info:?} visible {vis:?}"));
                let (us, d) = toggle(0, cx);
                self.fields.push(("tree_collapse_1M_children_us".into(), format!("{us:.1}")));
                self.check("tree_collapse_big_removes_1M_rows", d == Some(-(BIG_CHILDREN as i64)), format!("{d:?}"));
            }
            12 => {
                let cpu = self.samples.last().map(|s| s.cpu).unwrap_or(0.0);
                self.fields.push(("tree_frame_after_collapse_cpu_ms".into(), format!("{cpu:.3}")));
                let rows = self.tree.read(cx).model.row_count();
                self.check("tree_row_count_after", rows == TOP_LEVEL + 3 * CHAIN_DEPTH as u64, format!("{rows}"));
                self.tree.update(cx, |tr, cx| { tr.scroll_to_end(); cx.notify(); });
            }
            13 => {
                let mut c = self.chain_us.clone();
                c.sort_by(|a, b| a.total_cmp(b));
                if let (Some(lo), Some(hi)) = (c.first(), c.last()) {
                    self.fields.push(("tree_chain_50_expands_us".into(), format!("{{\"min\":{lo:.1},\"median\":{:.1},\"max\":{hi:.1}}}", c[c.len() / 2])));
                }
                let last = self.tree.read(cx).model.row_count() - 1;
                self.check("tree_end_shows_last_row", vis.is_some_and(|v| v.last == last && v.bottom_gap.abs() < 0.01),
                    format!("{vis:?} expected {last}"));
                let st = self.table.read(cx).model.stats.clone();
                self.fields.push(("table_fetch_stats".into(), format!(
                    "{{\"pages_requested\":{},\"cancelled_before_start\":{},\"stale_dropped\":{},\"applied\":{},\"mean_latency_ms\":{:.2},\"max_latency_ms\":{:.2},\"cached_pages_now\":{}}}",
                    st.requested, st.cancelled_before_start, st.stale_dropped, st.applied,
                    st.latency_ms_sum / st.applied.max(1) as f64, st.latency_ms_max, self.table.read(cx).model.cached_pages())));
                self.next_phase(Phase::Done);
            }
            _ => {}
        }
    }

    pub fn finish(&mut self, clock: &FrameClock, status: &str) {
        if self.done {
            return;
        }
        self.done = true;
        let after = rss();
        let stats = |f: &dyn Fn(&Sample) -> bool, g: &dyn Fn(&Sample) -> f64| {
            let mut v: Vec<f64> = self.samples.iter().filter(|s| f(s)).map(g).collect();
            v.sort_by(|a, b| a.total_cmp(b));
            if v.is_empty() {
                return "null".to_string();
            }
            let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
            format!("{{\"frames\":{},\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3}}}",
                v.len(), q(0.5), q(0.95), q(0.99), v[v.len() - 1])
        };
        let table = |s: &Sample| matches!(s.phase, Phase::TableSweep | Phase::TablePaging | Phase::WheelKeys | Phase::Fill);
        let tree = |s: &Sample| s.phase == Phase::Tree;
        let all = |s: &Sample| s.phase != Phase::Warmup;
        let idle = |s: &Sample| s.phase == Phase::Warmup;
        let cpu = |s: &Sample| s.cpu;
        let iv = |s: &Sample| s.interval;
        let _ = std::fs::write("bench-frames.csv", &self.csv);

        let mut j = String::from("{\n");
        let _ = writeln!(j, "  \"status\": \"{status}\",");
        let _ = writeln!(j, "  \"loadavg_start\": \"{}\", \"loadavg_end\": \"{}\",", self.load_start, loadavg());
        let _ = writeln!(j, "  \"time_to_first_frame_ms\": {:.1},", clock.first_paint.map(|d| d.as_secs_f64() * 1e3).unwrap_or(-1.0));
        let _ = writeln!(j, "  \"frame_cpu_ms\": {{\"all\": {}, \"table\": {}, \"tree\": {}, \"static_table_no_scrolling\": {}}},", stats(&all, &cpu), stats(&table, &cpu), stats(&tree, &cpu), stats(&idle, &cpu));
        let _ = writeln!(j, "  \"frame_interval_ms\": {{\"all\": {}, \"table\": {}, \"tree\": {}}},", stats(&all, &iv), stats(&table, &iv), stats(&tree, &iv));
        let _ = writeln!(j, "  \"rss_kb\": {{\"idle\": {}, \"after\": {}, \"peak_hwm\": {}}},", self.rss_idle.0, after.0, after.1);
        let _ = writeln!(j, "  \"frames_layout_checked\": {},", self.frames_checked);
        let _ = writeln!(j, "  \"table_placeholder_cells_drawn\": {}, \"table_frames_with_placeholders\": {},", self.placeholder_cells, self.frames_with_placeholders);
        let _ = writeln!(j, "  \"frames_with_layout_errors\": {},", self.error_count);
        let _ = writeln!(j, "  \"warmup_frames_while_window_settles\": {:?},", self.warmup_errors);
        let mut fs = String::new();
        for (k, v) in &self.fields {
            let _ = write!(fs, "\"{k}\": {v}, ");
        }
        let _ = writeln!(j, "  \"fields\": {{{}}},", fs.trim_end_matches(", "));
        let checks: Vec<String> = self.checks.iter()
            .map(|(n, ok, d)| format!("    {{\"check\": \"{n}\", \"ok\": {ok}, \"detail\": \"{}\"}}", d.replace('"', "'")))
            .collect();
        let _ = writeln!(j, "  \"checks\": [\n{}\n  ],", checks.join(",\n"));
        let errs: Vec<String> = self.errors.iter().map(|e| format!("\"{}\"", e.replace('"', "'"))).collect();
        let _ = writeln!(j, "  \"layout_errors\": [{}],", errs.join(", "));
        let _ = writeln!(j, "  \"all_ok\": {}", self.errors.is_empty() && self.error_count == 0 && self.checks.iter().all(|c| c.1));
        j.push('}');
        println!("{j}");
    }

}

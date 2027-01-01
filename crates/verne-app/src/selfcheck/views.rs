//! The self-check's scripts for the start screen, the table interactions done with the mouse
//! and the keyboard (column resize, scrollbar drag, context menu, copy, sorting every column,
//! theme switch), and the object views (instances, object panel, path to GC roots, dominator
//! tree navigation, history, threads). Each step sends the input a user would and then checks
//! the result against the index, not against the view's own state.

// Script code names its handful of entities by letter: `m` the main view, `h` the histogram
// table, `t` a table, `p` a probe or the panel.
#![allow(clippy::many_single_char_names)]

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    App, Bounds, Context, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, PlatformInput, Point, Window, point, px,
};
use serde_json::json;
use verne_index::verne_graph::{NONE, VIRTUAL_ROOT};

use super::{Phase, SelfCheck, key, round3};
use crate::adapter::Heap;
use crate::objects::{InstCol, dominators_of};
use crate::platform::Scripted;
use crate::ui::main_view::{
    HistTable, InstTable, MainView, TAB_DOMINATORS, TAB_HISTOGRAM, TAB_INSTANCES, TAB_THREADS,
};
use crate::ui::paged::RowSource as _;
use crate::ui::shell::{Screen, Shell};
use crate::ui::vtable::TableModel as _;

/// Pixels the column resize drags the column border by.
const RESIZE_BY: f32 = 60.0;
/// Referrers and references checked per object (all of them up to this many).
const REFS_CHECKED: u64 = 100_000;

/// What the view scripts remember between frames.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Sub-step of the current phase.
    step: u32,
    /// Frame of the phase the current step started at.
    since: u64,
    width_before: f32,
    resize_from: Option<Point<Pixels>>,
    thumb_from: Option<Point<Pixels>>,
    thumb_to_fraction: f64,
    copied_before: usize,
    expect_copy: Option<String>,
    /// Column and direction of the sort being checked.
    sort: (usize, bool),
    class: Option<u32>,
    object: Option<u32>,
    dark_before: Option<bool>,
    button_seen: Option<Bounds<Pixels>>,
}

fn scripted(cx: &App) -> Option<Scripted> {
    cx.try_global::<Scripted>().cloned()
}

fn mouse_move(window: &mut Window, cx: &mut App, at: Point<Pixels>, pressed: Option<MouseButton>) {
    window.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position: at,
            pressed_button: pressed,
            ..Default::default()
        }),
        cx,
    );
}

fn mouse_down(window: &mut Window, cx: &mut App, at: Point<Pixels>, button: MouseButton) {
    mouse_move(window, cx, at, None);
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: at,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
}

fn mouse_up(window: &mut Window, cx: &mut App, at: Point<Pixels>, button: MouseButton) {
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position: at,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
}

fn click(window: &mut Window, cx: &mut App, b: Bounds<Pixels>) {
    let at = b.center();
    mouse_down(window, cx, at, MouseButton::Left);
    mouse_up(window, cx, at, MouseButton::Left);
}

/// Whether `a`'s outbound references include `b`.
fn refers_to(heap: &Heap, a: u32, b: u32) -> bool {
    heap.heap_view().is_some_and(|v| {
        (a as usize) < v.outbound.num_nodes() && v.outbound.targets_of(a).contains(&b)
    })
}

fn degree(heap: &Heap, id: u32, inbound: bool) -> u64 {
    heap.heap_view().map_or(0, |v| {
        let csr = if inbound { v.inbound } else { v.outbound };
        if (id as usize) < csr.num_nodes() {
            csr.targets_of(id).len() as u64
        } else {
            0
        }
    })
}

/// Sorts the histogram by object count, largest first (the class the views run lists).
fn by_count(m: &Entity<MainView>, cx: &mut Context<Shell>) {
    let h = m.read(cx).hist.clone();
    h.update(cx, |t, _| t.sort = Some((1, true)));
    m.update(cx, |v, cx| {
        v.query.sort = crate::sources::HistCol::Objects;
        v.query.descending = true;
        v.requery(crate::ui::vtable::Anchor::Top, cx);
    });
}

/// Whether a histogram query's rows are in the order of column `col`.
fn hist_sorted(t: &HistTable, col: usize, desc: bool) -> (bool, u64) {
    let src = t.model.source();
    let n = src.row_count();
    let ordered = |a: std::cmp::Ordering| {
        if desc { a.is_ge() } else { a.is_le() }
    };
    let ok = (1..n).all(|r| {
        let (Some(a), Some(b)) = (src.values(r - 1), src.values(r)) else {
            return false;
        };
        match col {
            0 => match (src.name(r - 1), src.name(r)) {
                (Some(x), Some(y)) => ordered(x.cmp(y)),
                _ => false,
            },
            1 => ordered(a.0.cmp(&b.0)),
            3 => ordered(a.2.cmp(&b.2)),
            _ => ordered(a.1.cmp(&b.1)),
        }
    });
    (ok, n)
}

fn inst_sorted(heap: &Heap, ids: &[u32], col: InstCol, desc: bool) -> bool {
    let key = |id: u32| match col {
        InstCol::Object => u64::from(id),
        InstCol::Shallow => heap.shallow(id),
        InstCol::Retained => heap.retained(id),
    };
    ids.windows(2).all(|w| {
        let (a, b) = (key(w[0]), key(w[1]));
        if desc { a >= b } else { a <= b }
    })
}

impl SelfCheck {
    fn step_to(&mut self, step: u32) {
        self.vs.step = step;
        self.vs.since = self.n;
    }

    /// Frames since the current step started.
    fn in_step(&self) -> u64 {
        self.n.saturating_sub(self.vs.since)
    }

    /// The start screen: clicks "Open heap dump", which asks the file dialog seam; the
    /// scripted dialog answers with the dump given on the command line.
    pub(super) fn open(&mut self, shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
        if self.rss_before.is_none() {
            self.rss_before = crate::metrics::rss_bytes();
        }
        let Some(s) = scripted(cx) else {
            self.check("open_dialog", false, "no scripted seam".into());
            self.next(Phase::Done);
            return;
        };
        if self.vs.step == 0 {
            // Where the button was drawn, once the window has its final size (the
            // compositor may resize it after the first frames).
            let b = shell.open_button.get();
            let settled = b.is_some() && b == self.vs.button_seen;
            self.vs.button_seen = b;
            if let Some(b) = b.filter(|_| settled) {
                // After this frame: the button's handler updates the shell, which is
                // being drawn now.
                window.defer(cx, move |window, cx| click(window, cx, b));
                self.step_to(1);
            } else if self.timed_out("open_button_shown") {
                self.next(Phase::Done);
            }
        } else {
            let asked = s.dialogs_opened.borrow().len();
            let opts_ok = s
                .dialogs_opened
                .borrow()
                .first()
                .is_some_and(|o| o.files && !o.directories && !o.multiple);
            let left_start = !matches!(shell.screen, Screen::Start { .. });
            if asked == 1 && left_start {
                self.check("open_button_asks_the_file_dialog", opts_ok, String::new());
                self.check("dialog_answer_opens_the_dump", true, String::new());
                self.vs.step = 0;
                self.next(Phase::Indexing);
            } else if self.timed_out("open_button_asks_the_file_dialog") {
                self.check(
                    "dialog_answer_opens_the_dump",
                    false,
                    format!("dialogs asked {asked}, left start screen {left_start}"),
                );
                self.next(Phase::Done);
            }
        }
    }

    /// Column resize and scrollbar drags, the context menu, copy by key, all on the histogram.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn hist_ui(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        let Some(s) = scripted(cx) else { return };
        let (header, thumb, rows, first_cells) = {
            let p = self.probe_hist.borrow();
            (
                p.header_cells.clone(),
                p.thumb,
                p.rows.clone(),
                p.first_row_cells.clone(),
            )
        };
        match self.vs.step {
            // Column resize: press on the border of column 1, drag right, release.
            0 => {
                let Some(cell) = header.get(1).copied() else {
                    let _ = self.timed_out("column_resize_drag");
                    return;
                };
                self.vs.width_before = h.read(cx).widths[1];
                let at = point(cell.right() - px(2.), cell.center().y);
                self.vs.resize_from = Some(at);
                h.read(cx).focus.clone().focus(window, cx);
                mouse_down(window, cx, at, MouseButton::Left);
                self.step_to(1);
            }
            1 => {
                let at = self.vs.resize_from.unwrap_or_default();
                mouse_move(
                    window,
                    cx,
                    at + point(px(4.), px(0.)),
                    Some(MouseButton::Left),
                );
                self.step_to(2);
            }
            2 => {
                let at = self.vs.resize_from.unwrap_or_default() + point(px(RESIZE_BY), px(0.));
                mouse_move(window, cx, at, Some(MouseButton::Left));
                mouse_up(window, cx, at, MouseButton::Left);
                self.step_to(3);
            }
            3 | 6 | 8 if self.in_step() < 2 => {}
            3 => {
                let t = h.read(cx);
                let want = self.vs.width_before + RESIZE_BY;
                let w = t.widths[1];
                let drawn = header.get(1).map(|b| f32::from(b.size.width));
                let cell = first_cells.get(1).map(|b| f32::from(b.size.width));
                let ok = (w - want).abs() < 1.0
                    && drawn.is_some_and(|d| (d - w).abs() < 1.0)
                    && cell.is_some_and(|c| (c - w).abs() < 1.0);
                self.check(
                    "column_resize_drag_moves_header_and_cells",
                    ok,
                    format!("width {w}, want {want}, header {drawn:?}, cells {cell:?}"),
                );
                // Scrollbar: press on the thumb, drag to the middle of the track, release.
                let track = t.track_bounds.get();
                let Some(th) = thumb else {
                    self.check("scrollbar_thumb_drag", false, "no thumb drawn".into());
                    self.step_to(7);
                    return;
                };
                let from = th.center();
                self.vs.thumb_from = Some(from);
                let travel = f64::from(track.size.height - th.size.height);
                let dy = f64::from(track.center().y - from.y);
                let top = f64::from(th.origin.y - track.origin.y) + dy;
                self.vs.thumb_to_fraction = if travel > 0.0 { top / travel } else { 0.0 };
                mouse_down(window, cx, from, MouseButton::Left);
                self.step_to(4);
            }
            4 => {
                let from = self.vs.thumb_from.unwrap_or_default();
                mouse_move(
                    window,
                    cx,
                    from + point(px(0.), px(4.)),
                    Some(MouseButton::Left),
                );
                self.step_to(5);
            }
            5 => {
                let track = h.read(cx).track_bounds.get();
                let from = self.vs.thumb_from.unwrap_or_default();
                let to = point(from.x, track.center().y);
                mouse_move(window, cx, to, Some(MouseButton::Left));
                mouse_up(window, cx, to, MouseButton::Left);
                self.step_to(6);
            }
            6 => {
                let t = h.read(cx);
                let count = t.count();
                let span = count.saturating_sub(t.scroll.full_rows()).max(1);
                #[allow(clippy::cast_precision_loss)] // row counts, far below 2^52
                let f = t.scroll.first as f64 / span as f64;
                let want = self.vs.thumb_to_fraction;
                self.check(
                    "scrollbar_thumb_drag_scrolls_to_the_drop_point",
                    count <= t.scroll.full_rows() || (f - want).abs() < 0.02,
                    format!("at {f:.3} of the rows, thumb dropped at {want:.3}"),
                );
                self.step_to(7);
            }
            // Context menu: right-click a row, pick the first item (Copy cell) with the keys.
            7 => {
                let Some(&(row, b)) = rows.get(2).or(rows.first()) else {
                    let _ = self.timed_out("context_menu_copy_cell");
                    return;
                };
                let x = first_cells
                    .first()
                    .map_or(b.origin.x + px(20.), |c| c.center().x);
                let at = point(x, b.center().y);
                self.vs.copied_before = s.copied.borrow().len();
                self.vs.expect_copy = h.read(cx).cell_text(row, 0).map(|t| t.to_string());
                mouse_down(window, cx, at, MouseButton::Right);
                mouse_up(window, cx, at, MouseButton::Right);
                self.step_to(8);
            }
            8 => {
                key(window, cx, "down");
                self.step_to(9);
            }
            9 => {
                key(window, cx, "enter");
                self.step_to(10);
            }
            10 if self.in_step() < 1 => {}
            10 => {
                let got = s.copied.borrow().get(self.vs.copied_before).cloned();
                self.check(
                    "context_menu_copy_cell_copies_the_cell",
                    got.is_some() && got == self.vs.expect_copy,
                    format!(
                        "copied {:?} chars, expected {:?} chars",
                        got.map(|g| g.len()),
                        self.vs.expect_copy.as_ref().map(String::len)
                    ),
                );
                // Copy the selected cell and row with the keys.
                h.read(cx).focus.clone().focus(window, cx);
                let (sel, col) = (h.read(cx).selected, h.read(cx).sel_col);
                self.vs.copied_before = s.copied.borrow().len();
                self.vs.expect_copy = sel
                    .and_then(|r| h.read(cx).cell_text(r, col))
                    .map(|t| t.to_string());
                key(window, cx, "ctrl-c");
                self.step_to(11);
            }
            11 => {
                let got = s.copied.borrow().get(self.vs.copied_before).cloned();
                self.check(
                    "key_ctrl_c_copies_the_selected_cell",
                    got.is_some() && got == self.vs.expect_copy,
                    format!("{} copies", s.copied.borrow().len()),
                );
                let t = h.read(cx);
                let row = t.selected.and_then(|r| {
                    let n = t.columns.len();
                    (0..n)
                        .map(|c| t.cell_text(r, c).map(|x| x.to_string()))
                        .collect::<Option<Vec<String>>>()
                });
                self.vs.expect_copy = row.map(|r| r.join("\t"));
                self.vs.copied_before = s.copied.borrow().len();
                key(window, cx, "ctrl-shift-c");
                self.step_to(12);
            }
            _ => {
                let got = s.copied.borrow().get(self.vs.copied_before).cloned();
                self.check(
                    "key_ctrl_shift_c_copies_the_row_tab_separated",
                    got.is_some() && got == self.vs.expect_copy,
                    format!("{} copies", s.copied.borrow().len()),
                );
                self.vs = State::default();
                self.next(Phase::HistSortAll);
            }
        }
    }

    /// Sorts the histogram by every column, both ways, by clicking the headers.
    pub(super) fn hist_sort_all(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        let cols = h.read(cx).columns.len();
        let pending = m.read(cx).queries_pending;
        let header = self.probe_hist.borrow().header_cells.clone();
        let (col, desc) = self.vs.sort;
        match self.vs.step {
            0 => {
                let Some(b) = header.get(col).copied() else {
                    let _ = self.timed_out("histogram_sort_every_column");
                    return;
                };
                // A click away from the resize border.
                click(window, cx, Bounds::new(b.origin, b.size.map(|s| s * 0.5)));
                self.step_to(1);
            }
            _ if pending > 0 || self.in_step() < 2 => {
                let _ = self.timed_out("histogram_sort_every_column");
            }
            _ => {
                let t = h.read(cx);
                let Some((c, d)) = t.sort else { return };
                let (ok, n) = hist_sorted(t, c, d);
                let name = format!(
                    "histogram_sort_col{c}_{}",
                    if d { "descending" } else { "ascending" }
                );
                self.check(&name, ok && c == col, format!("{n} rows"));
                // Each column is clicked twice (both directions), then the next one.
                let clicked_twice = desc != d || self.vs.class == Some(1);
                if clicked_twice {
                    self.vs.class = None;
                    if col + 1 < cols {
                        self.vs.sort = (col + 1, false);
                        self.step_to(0);
                    } else {
                        by_count(m, cx);
                        self.vs = State::default();
                        self.next(Phase::Theme);
                    }
                } else {
                    self.vs.sort = (col, d);
                    self.vs.class = Some(1);
                    self.step_to(0);
                }
            }
        }
    }

    /// Switches the theme with its button and back; the tables must lay out in both.
    pub(super) fn theme(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let dark = cx.theme().mode.is_dark();
        let button = m.read(cx).theme_button.get();
        match self.vs.step {
            0 | 2 => {
                if m.read(cx).queries_pending > 0 {
                    return;
                }
                let Some(b) = button else {
                    let _ = self.timed_out("theme_button_switches_theme");
                    return;
                };
                if self.vs.step == 0 {
                    self.vs.dark_before = Some(dark);
                }
                click(window, cx, b);
                let next = self.vs.step + 1;
                self.step_to(next);
            }
            1 | 3 if self.in_step() < 3 => {}
            1 => {
                self.check(
                    "theme_button_switches_theme",
                    self.vs.dark_before == Some(!dark),
                    format!("dark before {:?}, now {dark}", self.vs.dark_before),
                );
                self.step_to(2);
            }
            _ => {
                self.check(
                    "theme_button_switches_back",
                    self.vs.dark_before == Some(dark),
                    String::new(),
                );
                self.vs = State::default();
                m.update(cx, |v, cx| v.set_tab(TAB_DOMINATORS, window, cx));
                self.next(Phase::DomLoad);
            }
        }
    }

    /// "List instances of the class" (Ctrl+I) on the histogram's largest class by count, then
    /// sorting the list by each column.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn instances(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        let heap = m.read(cx).heap.clone();
        match self.vs.step {
            0 => {
                m.update(cx, |v, cx| v.set_tab(TAB_HISTOGRAM, window, cx));
                if h.read(cx).sort != Some((1, true)) {
                    by_count(m, cx);
                }
                self.step_to(1);
            }
            1 => {
                let t = h.read(cx);
                if m.read(cx).queries_pending > 0 || t.sort != Some((1, true)) {
                    let _ = self.timed_out("list_instances");
                    return;
                }
                self.vs.class = t.model.source().class_at(0);
                h.update(cx, |t, cx| t.select(0, cx));
                h.read(cx).focus.clone().focus(window, cx);
                key(window, cx, "ctrl-i");
                self.step_to(2);
            }
            2 => {
                let mv = m.read(cx);
                let list = mv
                    .instances
                    .as_ref()
                    .map(|t| t.read(cx).model.source().clone());
                let Some(list) = list.filter(|l| Some(l.class) == self.vs.class) else {
                    if self.timed_out("list_instances") {
                        self.next(Phase::Done);
                    }
                    return;
                };
                let class = list.class;
                let want = heap.instances(class);
                let all_of_class = heap
                    .heap_view()
                    .is_some_and(|v| list.ids.iter().all(|&id| v.class_of(id) == Some(class)));
                let mut unique = list.ids.clone();
                unique.sort_unstable();
                unique.dedup();
                self.field("instances_listed", json!(list.ids.len()));
                self.field("instances_list_s", json!(round3(list.seconds)));
                self.check(
                    "instances_count_matches_histogram",
                    list.ids.len() as u64 == want && unique.len() == list.ids.len(),
                    format!("{} listed, {want} in the histogram", list.ids.len()),
                );
                self.check("instances_are_of_the_class", all_of_class, String::new());
                self.check(
                    "instances_largest_retained_first",
                    inst_sorted(&heap, &list.ids, InstCol::Retained, true),
                    String::new(),
                );
                self.check(
                    "instances_tab_shown",
                    mv.tab == TAB_INSTANCES,
                    format!("tab {}", mv.tab),
                );
                self.vs.sort = (0, false);
                self.step_to(3);
            }
            // Sort by each column once (the header click picks the direction).
            3 => {
                let Some(t) = m.read(cx).instances.clone() else {
                    return;
                };
                let (col, _) = self.vs.sort;
                t.update(cx, |t, cx| t.header_click(col, cx));
                self.step_to(4);
            }
            4 => {
                let Some(t) = m.read(cx).instances.clone() else {
                    return;
                };
                let (col, _) = self.vs.sort;
                let want = t.read(cx).sort;
                let list = t.read(cx).model.source().clone();
                let c = InstCol::from_index(col);
                let applied = want.is_some_and(|(_, d)| list.sort == (c, d));
                if m.read(cx).instances_pending.is_some() || !applied {
                    let _ = self.timed_out("instances_sort");
                    return;
                }
                let d = list.sort.1;
                self.check(
                    &format!(
                        "instances_sort_col{col}_{}",
                        if d { "descending" } else { "ascending" }
                    ),
                    inst_sorted(&heap, &list.ids, c, d)
                        && list.ids.len() as u64 == heap.instances(list.class),
                    format!("{} rows in {:.3} s", list.ids.len(), list.seconds),
                );
                let cols = t.read(cx).columns.len();
                if col + 1 < cols {
                    self.vs.sort = (col + 1, false);
                    self.step_to(3);
                } else {
                    // Select the first instance: the panel shows it.
                    self.vs.object = list.ids.first().copied();
                    t.read(cx).focus.clone().focus(window, cx);
                    t.update(cx, |t, cx| t.select(0, cx));
                    self.vs.step = 0;
                    self.next(Phase::Panel);
                }
            }
            _ => {}
        }
    }

    /// The object panel for the selected instance: its summary subject, its outgoing
    /// references (class first) and incoming ones, each checked against the index.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn panel(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap.clone();
        let panel = m.read(cx).panel.clone();
        let Some(obj) = self.vs.object else {
            self.check("object_panel", false, "no instance to inspect".into());
            self.next(Phase::Threads);
            return;
        };
        match self.vs.step {
            0 => {
                let p = panel.read(cx);
                // Loaded, and drawn once (cells are formatted for the rows on screen).
                let ready = p.subject == Some(obj)
                    && p.outgoing.as_ref().is_some_and(|t| {
                        let t = t.read(cx);
                        t.model.loaded() && (t.count() == 0 || t.cell_text(0, 1).is_some())
                    })
                    && p.incoming
                        .as_ref()
                        .is_some_and(|t| t.read(cx).model.loaded());
                if !ready {
                    if self.timed_out("object_panel_shows_selection") {
                        self.next(Phase::Threads);
                    }
                    return;
                }
                self.check(
                    "object_panel_shows_selection",
                    m.read(cx).current() == Some(obj),
                    String::new(),
                );
                let (Some(out), Some(inc)) = (p.outgoing.clone(), p.incoming.clone()) else {
                    return;
                };
                // Outgoing: the rows are the object's references in order, the first its class.
                let o = out.read(cx);
                let n = o.count();
                let mut ok = n == degree(&heap, obj, false);
                for r in 0..n.min(REFS_CHECKED) {
                    let Some(row) = o.model.row(r) else {
                        ok = false;
                        break;
                    };
                    ok &= row.depth == 0
                        && row.node.from == obj
                        && u64::from(row.node.slot) == r
                        && heap.heap_view().is_some_and(|v| {
                            v.outbound
                                .targets_of(obj)
                                .get(usize::try_from(r).unwrap_or(usize::MAX))
                                == Some(&row.node.id)
                        });
                }
                let class = heap.heap_view().and_then(|v| v.class_of(obj));
                let first = o.model.row(0).map(|r| r.node.id);
                let label = o.cell_text(0, 1).map(|s| s.to_string());
                self.check(
                    "outgoing_references_match_the_index",
                    ok,
                    format!("{n} references"),
                );
                self.check(
                    "outgoing_first_reference_is_the_class",
                    first.is_some() && first == class && label.as_deref() == Some("class"),
                    format!("label {label:?}"),
                );
                // Incoming: every referrer refers to the object.
                let i = inc.read(cx);
                let n = i.count();
                let mut ok = n == degree(&heap, obj, true);
                for r in 0..n.min(REFS_CHECKED) {
                    ok &= i
                        .model
                        .row(r)
                        .is_some_and(|row| refers_to(&heap, row.node.id, obj));
                }
                self.check(
                    "incoming_referrers_refer_to_the_object",
                    ok,
                    format!("{n} referrers"),
                );
                let stored = o.model.stored().1 + i.model.stored().1;
                self.check(
                    "reference_lists_read_in_place",
                    stored == 0,
                    format!("{stored} entries stored"),
                );
                // Expand the class row: its own references appear under it.
                out.update(cx, |t, cx| t.toggle(0, cx));
                self.step_to(1);
            }
            1 => {
                let Some(out) = panel.read(cx).outgoing.clone() else {
                    return;
                };
                let o = out.read(cx);
                let Some(class) = o.model.row(0).map(|r| r.node.id) else {
                    return;
                };
                let kids = degree(&heap, class, false);
                let mut ok = o.model.row(0).is_some_and(|r| r.expanded || kids == 0);
                for k in 0..kids.min(REFS_CHECKED) {
                    ok &= o
                        .model
                        .row(1 + k)
                        .is_some_and(|r| r.depth == 1 && r.node.from == class);
                }
                self.check(
                    "outgoing_expand_follows_the_reference",
                    ok,
                    format!("{kids} references of the class"),
                );
                // The path tab, by key.
                key(window, cx, "alt-p");
                self.step_to(2);
            }
            _ => {
                let p = panel.read(cx);
                let Some(path) = p.path.as_ref().map(|t| t.read(cx).model.source().clone()) else {
                    if self.timed_out("path_to_gc_root_found") {
                        self.vs.step = 0;
                        self.next(Phase::Reveal);
                    }
                    return;
                };
                self.field(
                    "path_search_ms",
                    json!(round3(self.phase_start.elapsed().as_secs_f64() * 1e3)),
                );
                let ids = &path.ids;
                let reachable = heap.heap_view().is_some_and(|v| v.idom_of(obj) != NONE);
                let ok = match path.status {
                    verne_engine::PathStatus::Found => {
                        let root = ids.first().is_some_and(|&r| {
                            heap.heap_view()
                                .is_some_and(|v| v.roots.iter().any(|x| x.object == r))
                        });
                        root && ids.last() == Some(&obj)
                            && ids.windows(2).all(|w| refers_to(&heap, w[0], w[1]))
                            && !path.root_kinds.is_empty()
                    }
                    verne_engine::PathStatus::NotFound => !reachable,
                    verne_engine::PathStatus::SearchLimit => true,
                };
                self.field("path_length", json!(ids.len()));
                self.check(
                    "path_starts_at_a_root_and_each_step_is_a_reference",
                    ok,
                    format!("{:?}, {} objects", path.status, ids.len()),
                );
                self.vs.step = 0;
                self.next(Phase::Reveal);
            }
        }
    }

    /// "Show in dominator tree" (Ctrl+D) from the instance list: the tree expands down to the
    /// object and selects it; then Back and Forward walk the panel's history.
    pub(super) fn reveal(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap.clone();
        let Some(obj) = self.vs.object else {
            self.next(Phase::Threads);
            return;
        };
        match self.vs.step {
            0 => {
                let Some(t) = m.read(cx).instances.clone() else {
                    return;
                };
                m.update(cx, |v, cx| v.set_tab(TAB_INSTANCES, window, cx));
                t.read(cx).focus.clone().focus(window, cx);
                key(window, cx, "ctrl-d");
                self.step_to(1);
            }
            1 => {
                let d = Self::dom(m, cx);
                let t = d.read(cx);
                let reachable = heap.heap_view().is_some_and(|v| v.idom_of(obj) != NONE);
                if !reachable {
                    self.check(
                        "show_in_dominator_tree",
                        m.read(cx).tab == TAB_INSTANCES,
                        "unreachable object: stays put".into(),
                    );
                    self.step_to(2);
                    return;
                }
                let Some(done) = t.model.revealed.clone().filter(|_| !t.model.revealing()) else {
                    let _ = self.timed_out("show_in_dominator_tree");
                    return;
                };
                let chain = dominators_of(&heap, obj).unwrap_or_default();
                let chain_ok = chain.last() == Some(&obj)
                    && heap.heap_view().is_some_and(|v| {
                        chain.first().is_some_and(|&f| v.idom_of(f) == VIRTUAL_ROOT)
                            && chain.windows(2).all(|w| v.idom_of(w[1]) == w[0])
                    });
                let row = done.row;
                let on_row = row.and_then(|r| t.model.row(r)).map(|r| (r.node, r.depth));
                let visible = row.is_some_and(|r| t.visible_rows().contains(&r));
                self.field("dominator_chain_length", json!(chain.len()));
                self.check(
                    "dominator_chain_ends_at_the_object",
                    chain_ok,
                    format!("{} dominators", chain.len()),
                );
                self.check(
                    "show_in_dominator_tree_selects_the_object",
                    done.node == obj
                        && on_row.map(|x| x.0) == Some(obj)
                        && on_row.map(|x| x.1 as usize + 1) == Some(chain.len())
                        && t.selected == row
                        && visible
                        && m.read(cx).tab == TAB_DOMINATORS,
                    format!("row {row:?}, visible {visible}"),
                );
                self.step_to(2);
            }
            // History: Back shows the class row selected before, Forward the object again.
            2 => {
                let hist = m.read(cx).history.clone();
                self.field("history_entries", json!(hist.len()));
                key(window, cx, "alt-left");
                self.step_to(3);
            }
            3 => {
                let mv = m.read(cx);
                let want = self.vs.class;
                let shown = mv.panel.read(cx).subject;
                self.check(
                    "back_shows_the_previous_object",
                    mv.current() == want && shown == want,
                    format!("history position {}", mv.history_pos),
                );
                key(window, cx, "alt-right");
                self.step_to(4);
            }
            _ => {
                let mv = m.read(cx);
                let shown = mv.panel.read(cx).subject;
                self.check(
                    "forward_shows_the_next_object",
                    mv.current() == Some(obj) && shown == Some(obj),
                    String::new(),
                );
                self.vs.step = 0;
                self.next(Phase::Threads);
            }
        }
    }

    /// The threads tab (Ctrl+5): largest retained first, one row per thread of the report, and
    /// what each frame holds is a real object, retained by the thread when it says so.
    pub(super) fn threads(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap.clone();
        match self.vs.step {
            0 => {
                if m.read(cx).threads.is_none() {
                    if self.timed_out("threads_tab") {
                        self.next(Phase::Leaks);
                    }
                    return;
                }
                // From the tab on screen (the dominator tree), by key.
                Self::dom(m, cx).read(cx).focus.clone().focus(window, cx);
                key(window, cx, "ctrl-5");
                self.step_to(1);
            }
            1 => {
                let Some(t) = m.read(cx).threads.clone() else {
                    return;
                };
                if !t.read(cx).model.loaded() {
                    let _ = self.timed_out("threads_tab");
                    return;
                }
                let tb = t.read(cx);
                let src = tb.model.source().clone();
                let rows = &src.threads.rows;
                let sorted = rows
                    .windows(2)
                    .all(|w| heap.retained(w[0].id) >= heap.retained(w[1].id));
                let objects = heap.counts().objects;
                let v = heap.heap_view();
                let (mut held, mut ok) = (0u64, true);
                for r in rows {
                    for f in &r.frames {
                        for o in &f.held {
                            held += 1;
                            ok &= u64::from(o.id) < objects;
                            if o.retained_by_thread {
                                ok &= v.as_ref().is_some_and(|v| v.idom_of(o.id) == r.id);
                            }
                        }
                    }
                }
                self.field("threads", json!(rows.len()));
                self.field("objects_held_by_frames", json!(held));
                self.check(
                    "threads_largest_retained_first",
                    sorted && tb.count() == rows.len() as u64,
                    format!("{} threads", rows.len()),
                );
                self.check(
                    "threads_held_objects_are_dominated_as_reported",
                    ok,
                    format!("{held} objects held"),
                );
                self.check(
                    "threads_tab_shown_by_key",
                    m.read(cx).tab == TAB_THREADS,
                    String::new(),
                );
                let expandable = tb.model.tree_info(0).is_some_and(|i| i.expandable);
                let before = tb.count();
                if expandable {
                    t.update(cx, |t, cx| {
                        t.select(0, cx);
                        t.toggle(0, cx);
                    });
                }
                self.vs.class = Some(u32::try_from(before).unwrap_or(u32::MAX));
                self.vs.dark_before = Some(expandable);
                self.step_to(2);
            }
            _ => {
                let Some(t) = m.read(cx).threads.clone() else {
                    return;
                };
                let tb = t.read(cx);
                let before = u64::from(self.vs.class.unwrap_or(0));
                let frames = tb
                    .model
                    .source()
                    .threads
                    .rows
                    .first()
                    .map_or(0, |r| r.frames.len() as u64);
                let ok = self.vs.dark_before != Some(true) || tb.count() == before + frames;
                self.check(
                    "threads_expand_shows_the_frames",
                    ok,
                    format!("{frames} frames"),
                );
                self.vs = State::default();
                self.next(Phase::Leaks);
            }
        }
    }

    /// Gives tables created after the start their probes.
    pub(super) fn attach_probes(&mut self, m: &Entity<MainView>, cx: &mut Context<Shell>) {
        let (inst, leak) = {
            let mv = m.read(cx);
            (
                mv.instances.clone(),
                match &mv.leak {
                    Some(Ok(t)) => Some(t.clone()),
                    _ => None,
                },
            )
        };
        if let Some(t) = inst {
            set_probe(&t, &self.probe_inst, cx);
        }
        if let Some(t) = leak
            && t.read(cx).probe.is_none()
        {
            let p = self.probe_leak.clone();
            t.update(cx, |t, _| t.probe = Some(p));
        }
    }
}

fn set_probe(
    t: &Entity<InstTable>,
    p: &std::rc::Rc<std::cell::RefCell<crate::ui::vtable::LayoutProbe>>,
    cx: &mut Context<Shell>,
) {
    if t.read(cx).probe.is_none() {
        let p = p.clone();
        t.update(cx, |t, _| t.probe = Some(p));
    }
}

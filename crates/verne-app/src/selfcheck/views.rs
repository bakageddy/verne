//! The self-check's scripts for the start screen, the table interactions done with the mouse
//! and the keyboard (column resize, scrollbar drag, context menu, copy, sorting every column,
//! theme switch), and the object views (instances, object panel, path to GC roots, dominator
//! tree navigation, history, threads). Each step sends the input a user would and then checks
//! the result against the index, not against the view's own state.

// Script code names its handful of entities by letter: `m` the main view, `h` the histogram
// table, `t` a table, `p` a probe or the panel.
#![allow(clippy::many_single_char_names)]

use gpui_kit::{
    App, Bounds, Context, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, PlatformInput, Point, Window, point, px,
};
use serde_json::json;
use verne_index::verne_graph::{NONE, VIRTUAL_ROOT};

use crate::inspector::{Fields, RowKind};

use super::{Phase, SelfCheck, key, round3};
use super::{TAB_DOMINATORS, TAB_HISTOGRAM, TAB_INSTANCES, TAB_THREADS};
use crate::adapter::Heap;
use crate::objects::{dominators_of, object_key};
use crate::platform::Scripted;
use crate::ui::main_view::MainView;
use crate::ui::paged::RowSource as _;
use crate::ui::shell::{Screen, Shell};
use crate::ui::style;
use crate::ui::views::{histogram::HistTable, instances::InstTable};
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
    menu_downs: usize,
    expect_copy: Option<String>,
    /// Column and direction of the sort being checked.
    sort: (usize, bool),
    class: Option<u32>,
    object: Option<u32>,
    dark_before: Option<bool>,
    button_seen: Option<Bounds<Pixels>>,
    /// The fixture's instance and its expected `declared_in|name|type` fields.
    leaf: Option<u32>,
    expected: Vec<String>,
    /// Objects of the shortest path without weak references.
    path_len: usize,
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

pub(super) fn click(window: &mut Window, cx: &mut App, b: Bounds<Pixels>) {
    let at = b.center();
    mouse_down(window, cx, at, MouseButton::Left);
    mouse_up(window, cx, at, MouseButton::Left);
}

/// Whether `a`'s outbound references include `b`.
fn refers_to(heap: &Heap, a: u32, b: u32) -> bool {
    heap.session
        .index()
        .is_ok_and(|v| v.outbound_of(a).contains(&b))
}

/// References of `id` (outbound), or its distinct referrers (inbound).
fn degree(heap: &Heap, id: u32, inbound: bool) -> u64 {
    heap.session.index().map_or(0, |v| {
        if inbound {
            let mut r: Vec<u32> = v
                .full
                .as_ref()
                .map_or_else(Vec::new, |f| f.inbound_of(id).to_vec());
            r.sort_unstable();
            r.dedup();
            r.len() as u64
        } else {
            v.outbound_of(id).len() as u64
        }
    })
}

/// The immediate dominator of `id` (`NONE` when unreachable or without the full stage).
fn idom(heap: &Heap, id: u32) -> u32 {
    heap.session
        .index()
        .ok()
        .and_then(|v| {
            v.full
                .as_ref()
                .and_then(|f| f.idom.get(id as usize).copied())
        })
        .unwrap_or(NONE)
}

fn is_root(heap: &Heap, id: u32) -> bool {
    heap.session
        .index()
        .is_ok_and(|v| v.roots.entries.iter().any(|x| x.object == id))
}

/// Sorts the histogram by object count, largest first (the class the views run lists).
fn by_count(m: &Entity<MainView>, cx: &mut Context<Shell>) {
    let Some(h) = m.read(cx).histogram() else {
        return;
    };
    h.update(cx, |v, cx| {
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
                (Some(x), Some(y)) => ordered(x.cmp(&y)),
                _ => false,
            },
            1 => ordered(a.0.cmp(&b.0)),
            3 => ordered(a.2.cmp(&b.2)),
            _ => ordered(a.1.cmp(&b.1)),
        }
    });
    (ok, n)
}

fn inst_sorted(heap: &Heap, ids: &[u32], col: usize, desc: bool) -> bool {
    let key = |id: u32| object_key(heap, id, col);
    ids.windows(2).all(|w| {
        let (a, b) = (key(w[0]), key(w[1]));
        if desc { a >= b } else { a <= b }
    })
}

/// The keys that open the sidebar's views, in order.
const VIEW_KEYS: [&str; 9] = [
    "ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8", "ctrl-9",
];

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
        let Some(h) = self.hist_or_fail(m, cx) else {
            return;
        };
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
            // Context menu: right-click a row, pick "Copy cell" with the keys.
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
                // Down once per item up to "Copy cell" (separators are skipped).
                self.vs.menu_downs = h
                    .read(cx)
                    .menu_items(row, 0)
                    .iter()
                    .flatten()
                    .position(|(l, _)| l.as_ref() == "Copy cell")
                    .map_or(1, |i| i + 1);
                mouse_down(window, cx, at, MouseButton::Right);
                mouse_up(window, cx, at, MouseButton::Right);
                self.step_to(8);
            }
            8 => {
                for _ in 0..self.vs.menu_downs {
                    key(window, cx, "down");
                }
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
        let Some(h) = self.hist_or_fail(m, cx) else {
            return;
        };
        let cols = h.read(cx).columns.len();
        let pending = m.read(cx).queries_pending(cx);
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
                let Some((c, d)) = t.sort() else { return };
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

    /// Picks a theme in the theme button's menu (typing its name, as from the keyboard): the
    /// palette in force must change, the choice reach the platform seam (never the config
    /// file) and the histogram still lay out. Then opens the menu from the keyboard and goes
    /// back to following the system.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn theme(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        const PICK: &str = "gruvbox-dark";
        let open = m.read(cx).theme_menu_open();
        let saved = || scripted(cx).and_then(|s| s.themes_saved.borrow().last().cloned());
        match self.vs.step {
            0 => {
                if m.read(cx).queries_pending(cx) > 0 {
                    return;
                }
                let Some(b) = m.read(cx).theme_button.get() else {
                    let _ = self.timed_out("theme_menu_opens");
                    return;
                };
                click(window, cx, b);
                self.step_to(1);
            }
            1 | 3 if self.in_step() < 3 => {}
            1 => {
                self.check("theme_menu_opens", open, String::new());
                // "Gruvbox" alone would match the family's heading first.
                let keys = [
                    "g->g", "r->r", "u->u", "v->v", "b->b", "o->o", "x->x", "space-> ", "d->d",
                    "enter",
                ];
                for k in keys {
                    key(window, cx, k);
                }
                self.step_to(2);
            }
            2 | 4 if self.in_step() < 4 => {}
            2 => {
                let now = style::current_theme(cx);
                let want = style::THEMES
                    .iter()
                    .find(|t| t.id == PICK)
                    .map(|t| t.spec.canvas);
                let changed = want.is_some_and(|c| style::pal(cx).canvas == style::hsla(c));
                self.check(
                    "theme_menu_picks_a_theme",
                    now.id == PICK && changed && !open,
                    format!("{} in force, menu open {open}", now.id),
                );
                let saved = saved();
                self.check(
                    "theme_picked_is_remembered_through_the_seam",
                    saved.as_deref() == Some(PICK),
                    format!("{saved:?}"),
                );
                let laid = super::verify(&self.probe_hist.borrow());
                self.check(
                    "tables_lay_out_in_the_picked_theme",
                    laid.is_ok(),
                    laid.err().unwrap_or_default(),
                );
                key(window, cx, "ctrl-shift-t");
                self.step_to(3);
            }
            3 => {
                self.check("theme_menu_opens_from_the_keyboard", open, String::new());
                for k in ["f->f", "o->o", "l->l", "enter"] {
                    key(window, cx, k);
                }
                self.step_to(4);
            }
            _ => {
                let saved = saved();
                let system = style::Choice::System.resolve(window.appearance());
                let back = style::theme_choice(cx) == style::Choice::System
                    && style::current_theme(cx).id == style::THEMES[system].id
                    && saved.as_deref() == Some(style::SYSTEM_ID);
                self.check(
                    "theme_menu_follows_the_system_again",
                    back,
                    format!("{} in force, saved {saved:?}", style::current_theme(cx).id),
                );
                let laid = super::verify(&self.probe_hist.borrow());
                self.check(
                    "tables_lay_out_after_switching_back",
                    laid.is_ok(),
                    laid.err().unwrap_or_default(),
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
        let Some(h) = self.hist_or_fail(m, cx) else {
            return;
        };
        let heap = m.read(cx).heap(cx);
        match self.vs.step {
            0 => {
                m.update(cx, |v, cx| v.set_tab(TAB_HISTOGRAM, window, cx));
                if h.read(cx).sort() != Some((1, true)) {
                    by_count(m, cx);
                }
                self.step_to(1);
            }
            1 => {
                let t = h.read(cx);
                if m.read(cx).queries_pending(cx) > 0
                    || t.sort() != Some((1, true))
                    || t.model.target(0).is_none()
                {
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
                let list = mv.inst_table(cx).map(|t| t.read(cx).model.source().clone());
                let Some(list) = list.filter(|l| Some(l.class) == self.vs.class) else {
                    if self.timed_out("list_instances") {
                        self.next(Phase::Done);
                    }
                    return;
                };
                let class = list.class;
                let want = heap.instances(class);
                let all_of_class = heap
                    .session
                    .index()
                    .is_ok_and(|v| list.ids.iter().all(|&id| v.class_of(id) == Some(class)));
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
                    inst_sorted(&heap, &list.ids, 2, true),
                    String::new(),
                );
                self.check(
                    "instances_tab_shown",
                    mv.active_kind() == Some(TAB_INSTANCES),
                    format!("tab {:?}", mv.active_kind()),
                );
                self.vs.sort = (0, false);
                self.step_to(3);
            }
            // Sort by each column once (the header click picks the direction).
            3 => {
                let Some(t) = m.read(cx).inst_table(cx) else {
                    return;
                };
                let (col, _) = self.vs.sort;
                t.update(cx, |t, cx| t.header_click(col, cx));
                self.step_to(4);
            }
            4 => {
                let Some(t) = m.read(cx).inst_table(cx) else {
                    return;
                };
                let (col, _) = self.vs.sort;
                let want = t.read(cx).sort();
                let list = t.read(cx).model.source().clone();
                let applied = want.is_some_and(|(c, d)| list.sort == (c, d) && c == col);
                if m.read(cx).instances_pending(cx) || !applied {
                    let _ = self.timed_out("instances_sort");
                    return;
                }
                let d = list.sort.1;
                self.check(
                    &format!(
                        "instances_sort_col{col}_{}",
                        if d { "descending" } else { "ascending" }
                    ),
                    inst_sorted(&heap, &list.ids, col, d)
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
        let heap = m.read(cx).heap(cx);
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
                        t.model.loaded()
                            && t.model.pending == 0
                            && (t.count() == 0 || t.cell_text(0, 1).is_some())
                    })
                    && p.incoming.as_ref().is_some_and(|t| {
                        let t = t.read(cx);
                        t.model.loaded() && t.model.pending == 0
                    });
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
                        && heap.session.index().is_ok_and(|v| {
                            v.outbound_of(obj)
                                .get(usize::try_from(r).unwrap_or(usize::MAX))
                                == Some(&row.node.id)
                        });
                }
                let class = heap.class_of(obj);
                let first = o.model.row(0).map(|r| r.node.id);
                let label = o.cell_text(0, 1).map(|s| s.to_string());
                // Every row on screen says how the reference is held (field, index, ...).
                let shown = o.visible_rows();
                let labelled = shown
                    .clone()
                    .filter(|&r| r < n)
                    .all(|r| o.cell_text(r, 1).is_some_and(|c| !c.is_empty()));
                let labels: Vec<String> = shown
                    .clone()
                    .take(3)
                    .filter_map(|r| o.cell_text(r, 1).map(|c| c.to_string()))
                    .collect();
                self.check(
                    "outgoing_rows_name_the_field_or_index",
                    labelled,
                    format!("{} rows on screen", shown.end - shown.start),
                );
                let _ = labels;
                self.check(
                    "outgoing_references_match_the_index",
                    ok,
                    format!("{n} references"),
                );
                self.check(
                    "outgoing_first_reference_is_the_class",
                    first.is_some() && first == class && label.as_deref() == Some("<class>"),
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
                // Incoming rows: each says through which of the referrer's fields.
                // (Formatted here from the source: the tab is not on screen.)
                let src = i.model.source().clone();
                let root = crate::ui::tree_table::TreeSource::root(&*src);
                let rows: Vec<_> = (0..n.min(50))
                    .filter_map(|r| i.model.row(r).map(|row| (row.node, root)))
                    .collect();
                let inc_labelled = crate::ui::tree_table::TreeSource::cells_batch(&*src, &rows)
                    .iter()
                    .all(|c| c.get(1).is_some_and(|x| !x.is_empty()));
                self.check(
                    "incoming_rows_name_the_field_or_index",
                    inc_labelled,
                    String::new(),
                );
                let stored = o.model.stored().1 + i.model.stored().1;
                let bound = 2 * crate::sources::WINDOW;
                self.check(
                    "reference_lists_hold_a_window_not_the_list",
                    stored <= bound,
                    format!("{stored} entries stored (at most {bound})"),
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
                // A remote tree answers the toggle later.
                if o.model.pending != 0 {
                    let _ = self.timed_out("outgoing_expand_follows_the_reference");
                    return;
                }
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
            2 | 4 => {
                let want_weak = self.vs.step == 4;
                let p = panel.read(cx);
                let Some(t) = p.path.clone().filter(|t| {
                    t.read(cx).model.source().include_weak == want_weak
                        && !t.read(cx).model.revealing()
                }) else {
                    let state = format!(
                        "tab {:?}, pending {:?}, table {}, revealing {:?}, weak {}",
                        p.tab,
                        p.path_pending,
                        p.path.is_some(),
                        p.path.as_ref().map(|t| t.read(cx).model.revealing()),
                        p.include_weak
                    );
                    if self.timed_out("path_to_gc_root_found") {
                        self.check("path_state_at_timeout", false, state);
                        self.vs.step = 0;
                        self.next(Phase::Fields);
                    }
                    return;
                };
                let path = t.read(cx).model.source().clone();
                let ids = &path.shortest;
                let reachable = idom(&heap, obj) != NONE;
                let first = path.first_path_objects();
                let ok = match path.status {
                    verne_engine::PathStatus::Found => {
                        ids.first().is_some_and(|&r| is_root(&heap, r))
                            && ids.last() == Some(&obj)
                            && ids.windows(2).all(|w| refers_to(&heap, w[0], w[1]))
                            && first.first() == Some(&obj)
                            && first.last().is_some_and(|&r| is_root(&heap, r))
                            && first.windows(2).all(|w| refers_to(&heap, w[1], w[0]))
                    }
                    verne_engine::PathStatus::NotFound => !reachable || !want_weak,
                    verne_engine::PathStatus::SearchLimit => true,
                };
                // The first path is expanded and its root row selected.
                let sel = t.read(cx).selected;
                let levels = first.len().min(crate::objects::REVEAL_LEVELS) as u64;
                let shown = sel.is_some_and(|r| r + 1 == levels);
                let suffix = if want_weak {
                    "with_weak"
                } else {
                    "without_weak"
                };
                self.field(&format!("path_length_{suffix}"), json!(ids.len()));
                self.field(&format!("paths_found_{suffix}"), json!(path.paths));
                self.check(
                    &format!("path_{suffix}_starts_at_a_root_and_each_step_is_a_reference"),
                    ok,
                    format!(
                        "{:?}, {} objects, {} paths",
                        path.status,
                        ids.len(),
                        path.paths
                    ),
                );
                self.check(
                    &format!("path_{suffix}_first_path_expanded"),
                    shown || path.status != verne_engine::PathStatus::Found,
                    format!("selected row {sel:?}, path of {}", first.len()),
                );
                if want_weak {
                    let without = self.vs.path_len;
                    self.check(
                        "path_with_weak_is_no_longer",
                        path.status != verne_engine::PathStatus::Found
                            || ids.len() <= without
                            || without == 0,
                        format!("{} vs {without} objects", ids.len()),
                    );
                    self.vs.step = 0;
                    self.next(Phase::Fields);
                } else {
                    self.vs.path_len = ids.len();
                    // The toggle, clicked.
                    let Some(b) = p.weak_toggle.get() else {
                        self.check("path_weak_toggle_shown", false, String::new());
                        self.vs.step = 0;
                        self.next(Phase::Fields);
                        return;
                    };
                    click(window, cx, b);
                    self.step_to(3);
                }
            }
            3 => {
                let on = panel.read(cx).include_weak;
                self.check("path_weak_toggle_switches", on, String::new());
                self.step_to(4);
            }
            _ => {}
        }
    }

    /// "Show in dominator tree" (Ctrl+D) from the instance list: the tree expands down to the
    /// object and selects it; then Back and Forward walk the history across tabs.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn reveal(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap(cx);
        let Some(obj) = self.vs.object else {
            self.next(Phase::Threads);
            return;
        };
        match self.vs.step {
            0 => {
                let Some(t) = m.read(cx).inst_table(cx) else {
                    return;
                };
                m.update(cx, |v, cx| v.set_tab(TAB_INSTANCES, window, cx));
                t.read(cx).focus.clone().focus(window, cx);
                key(window, cx, "ctrl-d");
                self.step_to(1);
            }
            1 => {
                let Some(d) = Self::dom(m, cx) else {
                    let _ = self.timed_out("show_in_dominator_tree");
                    return;
                };
                let t = d.read(cx);
                let reachable = idom(&heap, obj) != NONE;
                if !reachable {
                    self.check(
                        "show_in_dominator_tree",
                        m.read(cx).active_kind() == Some(TAB_INSTANCES),
                        "unreachable object: stays put".into(),
                    );
                    self.step_to(2);
                    return;
                }
                let settled = !t.model.revealing() && t.model.pending == 0;
                let Some(done) = t.model.revealed.clone().filter(|_| settled) else {
                    let _ = self.timed_out("show_in_dominator_tree");
                    return;
                };
                let chain = dominators_of(&heap, obj).unwrap_or_default();
                let chain_ok = chain.last() == Some(&obj)
                    && chain
                        .first()
                        .is_some_and(|&f| idom(&heap, f) == VIRTUAL_ROOT)
                    && chain.windows(2).all(|w| idom(&heap, w[1]) == w[0]);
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
                        && m.read(cx).active_kind() == Some(TAB_DOMINATORS),
                    format!("row {row:?}, visible {visible}"),
                );
                self.step_to(2);
            }
            // History across tabs: Back shows the instance list with the object, Back again
            // the histogram with the class row selected before; Forward twice the dominator
            // tree with the object again.
            2 => {
                let n = m.read(cx).history.len();
                self.field("history_entries", json!(n));
                key(window, cx, "alt-left");
                self.step_to(3);
            }
            3 => {
                let mv = m.read(cx);
                let shown = mv.panel.read(cx).subject;
                self.check(
                    "back_shows_the_previous_tab_and_object",
                    mv.active_kind() == Some(TAB_INSTANCES)
                        && mv.current() == Some(obj)
                        && shown == Some(obj),
                    format!(
                        "history position {}, tab {:?}, current {:?}, shown {shown:?}, class {:?}",
                        mv.history_pos,
                        mv.active_kind(),
                        mv.current(),
                        self.vs.class
                    ),
                );
                key(window, cx, "alt-left");
                self.step_to(4);
            }
            4 => {
                let mv = m.read(cx);
                let want = self.vs.class;
                let shown = mv.panel.read(cx).subject;
                self.check(
                    "back_shows_the_previous_object",
                    mv.active_kind() == Some(TAB_HISTOGRAM)
                        && mv.current() == want
                        && shown == want,
                    format!(
                        "history position {}, tab {:?}, current {:?}, shown {shown:?}, class {:?}",
                        mv.history_pos,
                        mv.active_kind(),
                        mv.current(),
                        self.vs.class
                    ),
                );
                key(window, cx, "alt-right");
                self.step_to(5);
            }
            5 => {
                key(window, cx, "alt-right");
                self.step_to(6);
            }
            _ => {
                let mv = m.read(cx);
                let shown = mv.panel.read(cx).subject;
                let ok = mv.active_kind() == Some(TAB_DOMINATORS)
                    && mv.current() == Some(obj)
                    && shown == Some(obj);
                // A remote tree selects the object when its answer arrives.
                if !ok {
                    if self.timed_out("forward_shows_the_next_object") {
                        self.vs.step = 0;
                        self.next(Phase::Threads);
                    }
                    return;
                }
                self.check(
                    "forward_shows_the_next_object",
                    ok,
                    format!("tab {:?}", mv.active_kind()),
                );
                self.vs.step = 0;
                self.next(Phase::Threads);
            }
        }
    }

    /// The threads tab (by its Ctrl+<n> key): largest retained first, one row per thread of the report, and
    /// what each frame holds is a real object, retained by the thread when it says so.
    pub(super) fn threads(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap(cx);
        match self.vs.step {
            0 => {
                // From the tab on screen (the dominator tree), by key: the threads are read
                // when their view opens.
                if let Some(d) = Self::dom(m, cx) {
                    d.read(cx).focus.clone().focus(window, cx);
                }
                // Ctrl+<n> opens the sidebar's n-th view.
                let n = crate::ui::registry::sidebar(false).position(|s| s.kind == TAB_THREADS);
                if let Some(k) = n.and_then(|n| VIEW_KEYS.get(n)) {
                    key(window, cx, k);
                }
                self.step_to(1);
            }
            1 => {
                let Some(t) = m.read(cx).threads_table(cx) else {
                    if self.timed_out("threads_tab") {
                        self.next(Phase::Leaks);
                    }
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
                let (mut held, mut ok) = (0u64, true);
                for r in rows {
                    for f in &r.frames {
                        for o in &f.held {
                            held += 1;
                            ok &= u64::from(o.id) < objects;
                            if o.retained_by_thread {
                                ok &= idom(&heap, o.id) == r.id;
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
                    m.read(cx).active_kind() == Some(TAB_THREADS),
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
                let Some(t) = m.read(cx).threads_table(cx) else {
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

    /// The Fields tab (Alt+F) for the selected instance; then, on a fixture with its
    /// `.expected.json`, the instance the fixture names, whose fields are compared (declared
    /// class, name, type; never values) with what the fixture says.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn fields_tab(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let heap = m.read(cx).heap(cx);
        let panel = m.read(cx).panel.clone();
        let shown = |want: u32, cx: &App| {
            panel.read(cx).fields.as_ref().and_then(|t| {
                let src = t.read(cx).model.source().clone();
                (src.object == want).then_some(src)
            })
        };
        match self.vs.step {
            0 => {
                if self.vs.object.is_none() {
                    self.next(Phase::Reveal);
                    return;
                }
                key(window, cx, "alt-f");
                self.step_to(1);
            }
            1 => {
                let obj = self.vs.object.unwrap_or(NONE);
                let Some(f) = shown(obj, cx) else {
                    if self.timed_out("fields_tab_shows_the_object") {
                        self.vs.step = 0;
                        self.next(Phase::Reveal);
                    }
                    return;
                };
                let facts = f.count(RowKind::Fact);
                self.check(
                    "fields_tab_shows_the_object",
                    f.error.is_none()
                        && facts > 0
                        && panel.read(cx).tab == crate::ui::object_panel::PanelTab::Fields,
                    format!(
                        "{facts} facts, {} fields, {} elements",
                        f.count(RowKind::Field),
                        f.length
                    ),
                );
                // The fixture's instance, if this dump is a fixture.
                let Some((leaf, expected)) = fixture_instance(&heap, cx) else {
                    self.field("fields_compared_with_fixture", json!(false));
                    self.vs.step = 0;
                    self.next(Phase::Reveal);
                    return;
                };
                self.vs.expected = expected;
                self.vs.leaf = Some(leaf);
                // Straight into the panel: the history stays as the navigation left it.
                panel.update(cx, |p, cx| p.show(leaf, cx));
                self.step_to(2);
            }
            2 => {
                let leaf = self.vs.leaf.unwrap_or(NONE);
                let Some(f) = shown(leaf, cx) else {
                    if self.timed_out("fields_match_the_fixture") {
                        self.vs.step = 0;
                        self.next(Phase::Reveal);
                    }
                    return;
                };
                let got: Vec<String> = f
                    .head
                    .iter()
                    .filter(|r| r.kind == RowKind::Field)
                    .map(|r| {
                        let c =
                            |i: usize| r.cells.get(i).map_or_else(String::new, ToString::to_string);
                        format!("{}|{}|{}", c(3), c(0), c(1))
                    })
                    .collect();
                let want = self.vs.expected.clone();
                let (mut g, mut w) = (got.clone(), want.clone());
                g.sort();
                w.sort();
                let matched = g.iter().zip(&w).filter(|(g, w)| g == w).count();
                let first_diff = g
                    .iter()
                    .zip(&w)
                    .find(|(g, w)| g != w)
                    .map_or_else(String::new, |(g, w)| format!("; shown {g}, expected {w}"));
                self.field("fields_compared_with_fixture", json!(true));
                self.check(
                    "fields_match_the_fixture",
                    got.len() == want.len() && matched == want.len(),
                    format!(
                        "{} fields shown, {} expected, {matched} match{first_diff}",
                        got.len(),
                        want.len()
                    ),
                );
                // A reference-valued row navigates: its target is an object of the dump.
                let refs = f.head.iter().filter(|r| r.target.is_some()).count();
                self.check(
                    "fields_references_navigate",
                    refs > 0,
                    format!("{refs} rows"),
                );
                self.vs.step = 0;
                if let Some(o) = self.vs.object {
                    panel.update(cx, |p, cx| p.show(o, cx));
                }
                self.next(Phase::Reveal);
            }
            _ => {}
        }
    }

    /// Gives tables created after the start their probes.
    pub(super) fn attach_probes(&mut self, m: &Entity<MainView>, cx: &mut Context<Shell>) {
        let (inst, leak) = {
            let mv = m.read(cx);
            (
                mv.inst_table(cx),
                mv.leak_view()
                    .and_then(|l| l.read(cx).table.done().cloned()),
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

/// The instance a fixture's `.expected.json` describes field by field (selected by a static
/// of a class), with the expected `declared_in|name|type` of each field. `None` for a dump
/// with no such file next to it.
fn fixture_instance(heap: &std::sync::Arc<Heap>, cx: &App) -> Option<(u32, Vec<String>)> {
    let dump = cx.try_global::<Scripted>()?.dialog_answer.clone()?;
    let name = dump
        .file_name()?
        .to_str()?
        .strip_suffix(".hprof")?
        .to_owned();
    let text =
        std::fs::read_to_string(dump.with_file_name(format!("{name}.expected.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let inst = v.get("instances")?.as_array()?.first()?;
    let sel = inst.get("select")?.get("static")?.as_str()?;
    let (class, field) = sel.rsplit_once('.')?;
    let want: Vec<String> = inst
        .get("fields")?
        .as_array()?
        .iter()
        .filter_map(|f| {
            Some(format!(
                "{}|{}|{}",
                f.get("declared_in")?.as_str()?,
                f.get("name")?.as_str()?,
                f.get("type")?.as_str()?
            ))
        })
        .collect();
    let class_id = heap.session.index().ok()?.classes.by_name(class).next()?;
    let statics = Fields::build(heap.clone(), class_id);
    let row = statics
        .head
        .iter()
        .find(|r| r.kind == RowKind::Static && r.cells.first().is_some_and(|c| c == field))?;
    Some((row.target?, want))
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

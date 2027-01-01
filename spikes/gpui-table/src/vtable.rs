//! Row-index scrolling table ("VTable").
//!
//! Scroll state is `first_row: u64` plus a sub-row pixel `offset`; no pixel
//! value ever exceeds the viewport height, so f32 `Pixels` precision does not
//! matter at any row count. Wheel, trackpad, keys and the scrollbar all map to
//! row deltas or a fraction of the row range. Only visible rows are built.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, h_flex,
    menu::{ContextMenuExt as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

actions!(vtable, [Up, Down, PageUp, PageDown, Home, End, Left, Right, Copy, Toggle]);

pub fn bind_keys(cx: &mut App) {
    let ctx = Some("VTable");
    cx.bind_keys([
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("pageup", PageUp, ctx),
        KeyBinding::new("pagedown", PageDown, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("ctrl-home", Home, ctx),
        KeyBinding::new("ctrl-end", End, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("enter", Toggle, ctx),
        KeyBinding::new("space", Toggle, ctx),
    ]);
}

#[derive(Clone)]
pub struct ColumnSpec {
    pub name: SharedString,
    pub width: Pixels,
    pub numeric: bool,
}

impl ColumnSpec {
    pub fn new(name: &'static str, width: f32, numeric: bool) -> Self {
        Self { name: name.into(), width: px(width), numeric }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TreeInfo {
    pub depth: u32,
    pub expandable: bool,
    pub expanded: bool,
}

/// What the widget needs from its data. The widget never owns rows.
pub trait TableModel: Sized + 'static {
    fn columns(&self) -> Vec<ColumnSpec>;
    fn row_count(&self) -> u64;
    /// `None` = not loaded yet; the widget draws a placeholder.
    fn cell(&self, row: u64, col: usize) -> Option<SharedString>;
    fn tree_info(&self, _row: u64) -> Option<TreeInfo> {
        None
    }
    /// Expand/collapse; returns the change in row count.
    fn toggle(&mut self, _row: u64) -> Option<i64> {
        None
    }
    /// Called every render with the rows about to be drawn.
    fn rows_needed(&mut self, _rows: Range<u64>, _cx: &mut Context<VTable<Self>>) {}
    /// Header click. The engine sorts; the table only reports it.
    fn sort_requested(&mut self, _col: usize, _descending: bool) {}
}

/// Per-frame layout record used by `--bench` to check correctness without
/// looking at the screen: every row actually laid out, with its bounds.
#[derive(Default)]
pub struct LayoutProbe {
    pub body: Option<Bounds<Pixels>>,
    pub rows: Vec<(u64, Bounds<Pixels>)>,
    pub placeholders: u64,
}

#[derive(Clone)]
struct ThumbDrag;
#[derive(Clone)]
struct ColResize(usize);

pub struct VTable<M: TableModel> {
    pub model: M,
    pub focus: FocusHandle,
    pub first_row: u64,
    pub offset: Pixels,
    pub row_h: Pixels,
    pub viewport_h: Pixels,
    pub widths: Vec<Pixels>,
    pub columns: Vec<ColumnSpec>,
    pub selected: Option<u64>,
    pub sel_col: usize,
    pub sort: Option<(usize, bool)>,
    pub status: SharedString,
    ctx_row: Rc<Cell<Option<(u64, usize)>>>,
    body_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub header_bounds: Rc<Cell<Bounds<Pixels>>>,
    thumb_grab: Pixels,
    resize_start: (Pixels, Pixels), // cursor x and column width when a resize drag starts
    pub probe: Option<Rc<RefCell<LayoutProbe>>>,
}

impl<M: TableModel> VTable<M> {
    pub fn new(model: M, cx: &mut Context<Self>) -> Self {
        let columns = model.columns();
        Self {
            widths: columns.iter().map(|c| c.width).collect(),
            columns,
            model,
            focus: cx.focus_handle(),
            first_row: 0,
            offset: px(0.),
            row_h: px(28.),
            viewport_h: px(600.),
            selected: None,
            sel_col: 0,
            sort: None,
            status: "".into(),
            ctx_row: Rc::default(),
            body_bounds: Rc::default(),
            track_bounds: Rc::default(),
            header_bounds: Rc::default(),
            thumb_grab: px(0.),
            resize_start: (px(0.), px(0.)),
            probe: None,
        }
    }

    // ---- scroll math (all pixel values stay below the viewport height) ----

    fn rh(&self) -> f64 {
        f64::from(self.row_h)
    }

    /// Largest scroll position, as (first_row, offset): the last row's bottom
    /// sits exactly on the viewport's bottom edge.
    pub fn max_pos(&self) -> (u64, f64) {
        let count = self.model.row_count();
        let rows_in_view = f64::from(self.viewport_h) / self.rh();
        let whole = rows_in_view.floor() as u64;
        if count <= whole {
            return (0, 0.0);
        }
        // first = count - rows_in_view, split into integer rows and a fraction
        // of a row without forming count * row_h.
        let frac = rows_in_view - whole as f64;
        if frac == 0.0 {
            (count - whole, 0.0)
        } else {
            (count - whole - 1, (1.0 - frac) * self.rh())
        }
    }

    fn clamp(&mut self) {
        let (max_first, max_off) = self.max_pos();
        if self.first_row > max_first || (self.first_row == max_first && f64::from(self.offset) > max_off) {
            self.first_row = max_first;
            self.offset = px(max_off as f32);
        }
    }

    pub fn scroll_by_px(&mut self, dy: f64) {
        let total = f64::from(self.offset) + dy;
        let rows = (total / self.rh()).floor();
        let rest = total - rows * self.rh();
        let first = self.first_row as i128 + rows as i128;
        if first < 0 {
            self.first_row = 0;
            self.offset = px(0.);
        } else {
            self.first_row = first.min(u64::MAX as i128) as u64;
            self.offset = px(rest as f32);
        }
        self.clamp();
    }

    pub fn scroll_to_row(&mut self, row: u64) {
        self.first_row = row;
        self.offset = px(0.);
        self.clamp();
    }

    pub fn scroll_to_end(&mut self) {
        let (f, o) = self.max_pos();
        self.first_row = f;
        self.offset = px(o as f32);
    }

    /// Position as a fraction of the scroll range, for the scrollbar.
    pub fn fraction(&self) -> f64 {
        let (mf, mo) = self.max_pos();
        let max = mf as f64 + mo / self.rh();
        if max <= 0.0 { 0.0 } else { (self.first_row as f64 + f64::from(self.offset) / self.rh()) / max }
    }

    pub fn set_fraction(&mut self, f: f64) {
        let (mf, mo) = self.max_pos();
        let pos = f.clamp(0.0, 1.0) * (mf as f64 + mo / self.rh());
        self.first_row = pos.floor() as u64;
        self.offset = px(((pos - pos.floor()) * self.rh()) as f32);
        self.clamp();
    }

    pub fn full_rows_in_view(&self) -> u64 {
        (f64::from(self.viewport_h) / self.rh()).floor().max(1.0) as u64
    }

    /// Rows intersecting the viewport.
    pub fn visible_rows(&self) -> Range<u64> {
        let n = ((f64::from(self.offset) + f64::from(self.viewport_h)) / self.rh()).ceil() as u64;
        let end = (self.first_row + n).min(self.model.row_count());
        self.first_row.min(end)..end
    }

    pub fn ensure_visible(&mut self, row: u64) {
        let off_rows = f64::from(self.offset) / self.rh();
        if row < self.first_row || (row == self.first_row && off_rows > 0.0) {
            self.scroll_to_row(row);
            return;
        }
        let bottom = (row - self.first_row + 1) as f64 - off_rows; // in rows
        let view = f64::from(self.viewport_h) / self.rh();
        if bottom > view {
            let pos_from_row = row + 1; // row whose top = desired bottom edge
            let back = view; // rows
            let whole = back.floor() as u64;
            let frac = back - whole as f64;
            if frac == 0.0 {
                self.first_row = pos_from_row - whole;
                self.offset = px(0.);
            } else {
                self.first_row = pos_from_row - whole - 1;
                self.offset = px(((1.0 - frac) * self.rh()) as f32);
            }
            self.clamp();
        }
    }

    pub fn select(&mut self, row: u64, cx: &mut Context<Self>) {
        let count = self.model.row_count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
        self.selected = Some(row);
        self.ensure_visible(row);
        cx.notify();
    }

    fn move_sel(&mut self, delta: i64, cx: &mut Context<Self>) {
        let cur = self.selected.unwrap_or(self.first_row) as i128;
        let count = self.model.row_count() as i128;
        self.select((cur + delta as i128).clamp(0, (count - 1).max(0)) as u64, cx);
    }

    pub fn toggle(&mut self, row: u64, cx: &mut Context<Self>) -> Option<i64> {
        let d = self.model.toggle(row);
        if d.is_some() {
            self.clamp();
            cx.notify();
        }
        d
    }

    pub fn cell_text(&self, row: u64, col: usize) -> Option<String> {
        self.model.cell(row, col).map(|s| s.to_string())
    }

    fn copy_cell(&mut self, row: u64, col: usize, cx: &mut Context<Self>) {
        match self.cell_text(row, col) {
            Some(text) => {
                self.status = format!("copied row {row} col {col}: {text}").into();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            None => self.status = "cell not loaded yet".into(),
        }
        cx.notify();
    }

    fn header_click(&mut self, col: usize, cx: &mut Context<Self>) {
        let desc = match self.sort {
            Some((c, d)) if c == col => !d,
            _ => true,
        };
        self.sort = Some((col, desc));
        self.model.sort_requested(col, desc);
        self.status = format!("sort request: column {col} ({}) {}", self.columns[col].name,
            if desc { "descending" } else { "ascending" }).into();
        println!("{}", self.status);
        cx.notify();
    }

    // ---- rendering ----

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let theme = cx.theme();
        let header_bounds = self.header_bounds.clone();
        h_flex()
            .id("vtable-header")
            .h(self.row_h)
            .flex_shrink_0()
            .bg(theme.table_head)
            .text_color(theme.table_head_foreground)
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .on_prepaint(move |b, _, _| header_bounds.set(b))
            .children(self.columns.iter().enumerate().map(|(ix, col)| {
                let arrow = match self.sort {
                    Some((c, true)) if c == ix => " ▼",
                    Some((c, false)) if c == ix => " ▲",
                    _ => "",
                };
                h_flex()
                    .id(("th", ix))
                    .w(self.widths[ix])
                    .flex_shrink_0()
                    .h_full()
                    .relative()
                    .px_2()
                    .when(col.numeric, |d| d.justify_end())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.table_hover))
                    .child(format!("{}{arrow}", col.name))
                    .on_click(cx.listener(move |this, _, _, cx| this.header_click(ix, cx)))
                    .child(
                        div()
                            .id(("resize", ix))
                            .absolute()
                            .top_0()
                            .right_0()
                            .w(px(5.))
                            .h_full()
                            .cursor_col_resize()
                            .border_r_1()
                            .border_color(theme.border)
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                this.resize_start = (e.position.x, this.widths[ix]);
                                cx.stop_propagation();
                            }))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .on_drag(ColResize(ix), |_, _, _, cx| cx.new(|_| EmptyView)),
                    )
            }))
    }

    fn render_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows = self.visible_rows();
        self.model.rows_needed(rows.clone(), cx);
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let probe = self.probe.clone();
        if let Some(p) = &probe {
            let mut p = p.borrow_mut();
            p.rows.clear();
            p.placeholders = 0;
        }
        let _ = window;
        rows.map(|r| {
            let tree = self.model.tree_info(r);
            let selected = self.selected == Some(r);
            let mut row = h_flex()
                .id(("row", r as usize))
                .h(self.row_h)
                .flex_shrink_0()
                .w_full()
                .border_b_1()
                .border_color(theme.table_row_border)
                .when(r % 2 == 1, |d| d.bg(theme.tokens.table_even))
                .when(selected, |d| d.bg(theme.table_active))
                .on_mouse_down(MouseButton::Right, {
                    let ctx_row = self.ctx_row.clone();
                    let sel_col = self.sel_col;
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        ctx_row.set(Some((r, this.sel_col.max(sel_col).min(this.columns.len() - 1))));
                        this.selected = Some(r);
                        cx.notify();
                    })
                });
            for (c, col) in self.columns.iter().enumerate() {
                let text = self.model.cell(r, c);
                if text.is_none() {
                    if let Some(p) = &probe {
                        p.borrow_mut().placeholders += 1;
                    }
                }
                let cell_sel = selected && self.sel_col == c;
                let mut cell = h_flex()
                    .id(("td", c))
                    .w(self.widths[c])
                    .flex_shrink_0()
                    .h_full()
                    .px_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_sm()
                    .when(cell_sel, |d| d.border_1().border_color(theme.table_active_border))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.selected = Some(r);
                        this.sel_col = c;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |this, _: &MouseDownEvent, _, _| {
                        this.sel_col = c;
                    }));
                if col.numeric {
                    cell = cell.justify_end().font_family(mono.clone());
                }
                if c == 0 {
                    if let Some(t) = tree {
                        let arrow = if !t.expandable { " " } else if t.expanded { "▾" } else { "▸" };
                        cell = cell.child(div().w(px(14. * t.depth as f32)).flex_shrink_0()).child(
                            div()
                                .id("disclosure")
                                .w(px(16.))
                                .flex_shrink_0()
                                .cursor_pointer()
                                .child(arrow)
                                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.selected = Some(r);
                                    this.toggle(r, cx);
                                })),
                        );
                    }
                }
                cell = match text {
                    Some(t) => cell.child(div().overflow_hidden().text_ellipsis().child(t)),
                    None => cell.child(div().w(px(60.)).h(px(8.)).rounded_sm().bg(theme.muted)),
                };
                row = row.child(cell);
            }
            if let Some(p) = &probe {
                let p = p.clone();
                row = row.on_prepaint(move |b, _, _| p.borrow_mut().rows.push((r, b)));
            }
            row.into_any_element()
        })
        .collect()
    }

    /// Thumb (top, height) within a track of `track_h` px. The size is
    /// proportional but never below 24 px; the position maps linearly to the
    /// row fraction, so it works for any row count.
    pub fn thumb(&self, track_h: f64) -> (f64, f64) {
        let count = self.model.row_count() as f64;
        let thumb_h = (track_h * (track_h / self.rh() / count.max(1.0))).clamp(24.0_f64.min(track_h), track_h);
        ((track_h - thumb_h) * self.fraction(), thumb_h)
    }

    fn render_scrollbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let theme = cx.theme();
        let (top, thumb_h) = self.thumb(f64::from(self.viewport_h));
        let track_bounds = self.track_bounds.clone();
        div()
            .id("vtable-track")
            .w(px(12.))
            .h_full()
            .flex_shrink_0()
            .relative()
            .bg(theme.table_head)
            .on_prepaint(move |b, _, _| track_bounds.set(b))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                let t = this.track_bounds.get();
                let f = (f64::from(e.position.y - t.origin.y) - thumb_h / 2.0)
                    / (f64::from(t.size.height) - thumb_h).max(1.0);
                this.set_fraction(f);
                this.thumb_grab = px(thumb_h as f32 / 2.);
                cx.notify();
            }))
            .child(
                div()
                    .id("vtable-thumb")
                    .absolute()
                    .left(px(2.))
                    .w(px(8.))
                    .top(px(top as f32))
                    .h(px(thumb_h as f32))
                    .rounded_md()
                    .bg(theme.muted_foreground.opacity(0.5))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        let t = this.track_bounds.get();
                        this.thumb_grab = e.position.y - t.origin.y - px(top as f32);
                        cx.stop_propagation(); // not a track click
                    }))
                    .on_drag(ThumbDrag, |_, _, _, cx| cx.new(|_| EmptyView)),
            )
    }
}

impl<M: TableModel> Render for VTable<M> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clamp();
        let theme = cx.theme().clone();
        let header = self.render_header(cx);
        let rows = self.render_rows(window, cx);
        let scrollbar = self.render_scrollbar(cx);
        let body_bounds = self.body_bounds.clone();
        let probe = self.probe.clone();
        let entity = cx.entity();
        let ctx_row = self.ctx_row.clone();
        let total_w: Pixels = self.widths.iter().copied().fold(px(0.), |a, b| a + b);
        let status = format!(
            "rows {}  first {}  offset {:.1}px  selected {}  {}",
            crate::data::group_digits(self.model.row_count()),
            crate::data::group_digits(self.first_row),
            f64::from(self.offset),
            self.selected.map(crate::data::group_digits).unwrap_or("-".into()),
            self.status
        );

        let body = div()
            .id("vtable-body")
            .flex_1()
            .h_full()
            .relative()
            .overflow_hidden()
            .on_scroll(cx.listener(|this, e: &ScrollEvent, window, cx| {
                let d = e.delta.pixel_delta(window.line_height());
                this.scroll_by_px(-f64::from(d.y));
                cx.stop_propagation();
                cx.notify();
            }))
            .on_prepaint(move |b, window, cx| {
                body_bounds.set(b);
                if let Some(p) = &probe {
                    p.borrow_mut().body = Some(b);
                }
                // Viewport height is only known after layout; re-render once if it changed.
                let entity = entity.clone();
                if entity.read(cx).viewport_h != b.size.height {
                    window.on_next_frame(move |_, cx| {
                        entity.update(cx, |this, cx| {
                            this.viewport_h = b.size.height;
                            this.clamp();
                            cx.notify();
                        })
                    });
                }
            })
            .child(
                v_flex()
                    .absolute()
                    .left_0()
                    .top(-self.offset)
                    .min_w(total_w)
                    .w_full()
                    .children(rows),
            )
            .context_menu({
                let entity = cx.entity();
                move |menu, _, _| {
                    let Some((row, col)) = ctx_row.get() else { return menu };
                    let (e1, e2, e3) = (entity.clone(), entity.clone(), entity.clone());
                    menu.item(PopupMenuItem::label(format!("Row {row}")))
                        .item(PopupMenuItem::new("Copy cell").on_click(move |_, _, cx| {
                            e1.update(cx, |t, cx| t.copy_cell(row, col, cx))
                        }))
                        .item(PopupMenuItem::new("Copy row (tab separated)").on_click(move |_, _, cx| {
                            e2.update(cx, |t, cx| {
                                let text: Vec<String> = (0..t.columns.len())
                                    .map(|c| t.cell_text(row, c).unwrap_or_default())
                                    .collect();
                                cx.write_to_clipboard(ClipboardItem::new_string(text.join("\t")));
                                t.status = format!("copied row {row}").into();
                                cx.notify();
                            })
                        }))
                        .item(PopupMenuItem::new("Expand / collapse").on_click(move |_, _, cx| {
                            e3.update(cx, |t, cx| {
                                t.toggle(row, cx);
                            })
                        }))
                }
            });

        v_flex()
            .id("vtable")
            .size_full()
            .track_focus(&self.focus)
            .key_context("VTable")
            .bg(theme.table)
            .on_action(cx.listener(|this, _: &Up, _, cx| this.move_sel(-1, cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.move_sel(1, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| {
                let n = this.full_rows_in_view() as i64;
                this.scroll_by_px(-(n as f64) * this.rh());
                this.move_sel(-n, cx)
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| {
                let n = this.full_rows_in_view() as i64;
                this.scroll_by_px(n as f64 * this.rh());
                this.move_sel(n, cx)
            }))
            .on_action(cx.listener(|this, _: &Home, _, cx| this.select(0, cx)))
            .on_action(cx.listener(|this, _: &End, _, cx| this.select(u64::MAX, cx)))
            .on_action(cx.listener(|this, _: &Left, _, cx| {
                match this.selected.and_then(|r| this.model.tree_info(r).map(|t| (r, t))) {
                    Some((r, t)) if t.expanded => { this.toggle(r, cx); }
                    Some(_) => {}
                    None => { this.sel_col = this.sel_col.saturating_sub(1); cx.notify(); }
                }
            }))
            .on_action(cx.listener(|this, _: &Right, _, cx| {
                match this.selected.and_then(|r| this.model.tree_info(r).map(|t| (r, t))) {
                    Some((r, t)) if t.expandable && !t.expanded => { this.toggle(r, cx); }
                    Some(_) => {}
                    None => { this.sel_col = (this.sel_col + 1).min(this.columns.len() - 1); cx.notify(); }
                }
            }))
            .on_action(cx.listener(|this, _: &Toggle, _, cx| {
                if let Some(r) = this.selected { this.toggle(r, cx); }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                if let Some(r) = this.selected { let c = this.sel_col; this.copy_cell(r, c, cx); }
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ThumbDrag>, _, cx| {
                let t = this.track_bounds.get();
                let track_h = f64::from(t.size.height);
                let thumb_h = this.thumb(track_h).1;
                let top = f64::from(e.event.position.y - t.origin.y - this.thumb_grab);
                this.set_fraction(top / (track_h - thumb_h).max(1.0));
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ColResize>, _, cx| {
                let col = e.drag(cx).0;
                let (x0, w0) = this.resize_start;
                this.widths[col] = (w0 + e.event.position.x - x0).max(px(40.));
                cx.notify();
            }))
            .child(h_flex().w_full().flex_shrink_0().child(header).child(div().flex_1().h(self.row_h).bg(theme.table_head)))
            .child(h_flex().flex_1().min_h_0().w_full().child(body).child(scrollbar))
            .child(
                div()
                    .h(px(24.))
                    .flex_shrink_0()
                    .px_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(status),
            )
    }
}

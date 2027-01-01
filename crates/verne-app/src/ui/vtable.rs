//! `VTable`: a row-index scrolling table (from the GPUI spike, `spikes/gpui-table`).
//!
//! The scroll state is [`Scroll`] (`first: u64` plus a sub-row pixel offset), so it addresses
//! every row of a 46-million-row table exactly. Wheel, trackpad, keys and the scrollbar map to
//! row deltas or a fraction of the row range, and only the visible rows are built.
//!
//! The table never owns rows: a [`TableModel`] answers for the rows about to be drawn (`None`
//! draws a placeholder) and may fetch them in the background ([`crate::ui::paged`]) or derive
//! them from a lazy tree ([`crate::ui::tree_table`]). Selection and the scroll anchor are kept as
//! model keys across structural changes ([`VTable::mutate`]), so expanding a tree node above the
//! viewport does not move what is on screen.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, h_flex,
    menu::{ContextMenuExt as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, DragMoveEvent, Empty, EventEmitter,
    FocusHandle, InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Render, ScrollEvent, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, actions, div, px,
};

use crate::format::group_digits;
use crate::platform;
use crate::scroll::Scroll;
pub(crate) use crate::ui::style::ROW_H;
use crate::ui::style::{DISCLOSURE_W, INDENT, MIN_COL_W, SCROLLBAR_W, STATUS_H};

actions!(
    vtable,
    [
        Up,
        Down,
        PageUp,
        PageDown,
        Home,
        End,
        Left,
        Right,
        Copy,
        CopyRow,
        Toggle,
        Inspect,
        ShowInDominatorTree,
        ListInstances
    ]
);

/// Key bindings of every `VTable` (context `VTable`).
pub(crate) fn bind_keys(cx: &mut App) {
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
        KeyBinding::new("cmd-c", Copy, ctx),
        KeyBinding::new("ctrl-shift-c", CopyRow, ctx),
        KeyBinding::new("enter", Toggle, ctx),
        KeyBinding::new("space", Toggle, ctx),
        KeyBinding::new("ctrl-enter", Inspect, ctx),
        KeyBinding::new("ctrl-d", ShowInDominatorTree, ctx),
        KeyBinding::new("ctrl-i", ListInstances, ctx),
    ]);
}

/// `x` pixels as GPUI's `f32` pixels. Every value passed is below the viewport size.
#[allow(clippy::cast_possible_truncation)] // viewport-sized values; f32 is GPUI's unit
pub(crate) fn px64(x: f64) -> Pixels {
    px(x as f32)
}

#[derive(Debug, Clone)]
pub(crate) struct ColumnSpec {
    pub name: SharedString,
    pub width: f32,
    /// Right-aligned, in the monospace font, and sorted largest first on the first click.
    pub numeric: bool,
    /// Text in the monospace font (report lines).
    pub mono: bool,
}

impl ColumnSpec {
    pub(crate) fn text(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            numeric: false,
            mono: false,
        }
    }

    pub(crate) fn number(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            numeric: true,
            mono: true,
        }
    }

    pub(crate) fn mono(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            numeric: false,
            mono: true,
        }
    }
}

/// The object a row stands for, which every view can select, inspect and navigate from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    /// Object id (for a class, the id of its class object).
    pub object: u32,
    /// The class whose instances "list instances" shows: the class itself for a histogram row,
    /// the object's class otherwise.
    pub class: Option<u32>,
}

/// What to do with a row's object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectAction {
    /// The row became the selected one.
    Select,
    /// Open it in the object panel (double click, Ctrl+Enter).
    Inspect,
    ShowInDominatorTree,
    ListInstances,
}

/// The formatted cells of one row.
pub(crate) type Row = Box<[SharedString]>;

/// A row's identity that survives sorting, filtering and tree expansion (a class index, a tree
/// path).
pub(crate) type RowKey = Vec<u32>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TreeInfo {
    pub depth: u32,
    pub expandable: bool,
    pub expanded: bool,
    /// Expanded, children still being computed.
    pub loading: bool,
}

/// What the table needs from its data.
pub(crate) trait TableModel: Sized + 'static {
    fn columns(&self) -> Vec<ColumnSpec>;
    fn row_count(&self) -> u64;
    /// The row's cells, or `None` while it loads (a placeholder is drawn).
    fn cells(&self, row: u64) -> Option<&[SharedString]>;
    fn tree_info(&self, _row: u64) -> Option<TreeInfo> {
        None
    }
    /// Called once when the table is created (start background work here).
    fn start(&mut self, _cx: &mut Context<VTable<Self>>) {}
    /// Called every render with the rows about to be drawn.
    fn rows_needed(&mut self, _rows: Range<u64>, _cx: &mut Context<VTable<Self>>) {}
    /// Expand or collapse a tree row.
    fn toggle(&mut self, _row: u64, _cx: &mut Context<VTable<Self>>) {}
    fn row_key(&self, _row: u64) -> Option<RowKey> {
        None
    }
    fn row_of_key(&self, _key: &[u32]) -> Option<u64> {
        None
    }
    /// The object row `row` stands for, if any.
    fn target(&self, _row: u64) -> Option<Target> {
        None
    }
    /// Whether the rows are a tree (the context menu offers expand and collapse).
    fn is_tree(&self) -> bool {
        false
    }
}

/// What the table reports to its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableEvent {
    /// A header was clicked. The owner sorts; the table only shows the arrow.
    Sort { col: usize, descending: bool },
    /// An action on a row's object (selection included).
    Object {
        action: ObjectAction,
        target: Target,
    },
}

/// Per-frame record of the rows laid out, for the self-check (no screenshots needed).
#[derive(Debug, Default)]
pub(crate) struct LayoutProbe {
    /// The scroll position the rows were built for.
    pub first: u64,
    pub offset: f64,
    pub row_count: u64,
    pub body: Option<Bounds<Pixels>>,
    pub rows: Vec<(u64, Bounds<Pixels>)>,
    /// Cells of the first row laid out, in column order.
    pub first_row_cells: Vec<Bounds<Pixels>>,
    /// Header cells, in column order.
    pub header_cells: Vec<Bounds<Pixels>>,
    pub thumb: Option<Bounds<Pixels>>,
    pub placeholders: u64,
}

#[derive(Clone)]
struct ThumbDrag;
#[derive(Clone)]
struct ColResize(usize);

/// Where the view should go after a structural change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Anchor {
    /// Keep the first visible row's node at the top (tree expansion, data arrival).
    Keep,
    /// Go to the top, then show the selection if it is still there (sort, filter).
    Top,
}

pub(crate) struct VTable<M: TableModel> {
    pub model: M,
    pub focus: FocusHandle,
    pub scroll: Scroll,
    pub widths: Vec<f32>,
    pub columns: Vec<ColumnSpec>,
    pub selected: Option<u64>,
    pub sel_col: usize,
    pub sort: Option<(usize, bool)>,
    pub status: SharedString,
    ctx_cell: Rc<Cell<Option<(u64, usize)>>>,
    pub track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub header_bounds: Rc<Cell<Bounds<Pixels>>>,
    thumb_grab: f64,
    resize_start: (Pixels, f32),
    pub probe: Option<Rc<RefCell<LayoutProbe>>>,
    /// The target last reported as selected (so a re-selection is not reported again).
    reported: Option<Target>,
}

impl<M: TableModel> EventEmitter<TableEvent> for VTable<M> {}

impl<M: TableModel> VTable<M> {
    pub(crate) fn new(mut model: M, cx: &mut Context<Self>) -> Self {
        model.start(cx);
        let columns = model.columns();
        Self {
            widths: columns.iter().map(|c| c.width).collect(),
            columns,
            model,
            focus: cx.focus_handle(),
            scroll: Scroll::new(ROW_H, 600.0),
            selected: None,
            sel_col: 0,
            sort: None,
            status: SharedString::default(),
            ctx_cell: Rc::default(),
            track_bounds: Rc::default(),
            header_bounds: Rc::default(),
            thumb_grab: 0.0,
            resize_start: (px(0.), 0.0),
            probe: None,
            reported: None,
        }
    }

    pub(crate) fn count(&self) -> u64 {
        self.model.row_count()
    }

    pub(crate) fn visible_rows(&self) -> Range<u64> {
        self.scroll.visible(self.count())
    }

    pub(crate) fn scroll_by_px(&mut self, dy: f64) {
        let n = self.count();
        self.scroll.by_px(dy, n);
    }

    pub(crate) fn scroll_to_row(&mut self, row: u64) {
        let n = self.count();
        self.scroll.jump_to(row, n);
    }

    pub(crate) fn scroll_to_end(&mut self) {
        let n = self.count();
        self.scroll.jump_end(n);
    }

    pub(crate) fn set_fraction(&mut self, f: f64) {
        let n = self.count();
        self.scroll.set_fraction(f, n);
    }

    /// Changes the model's rows and keeps the selection and the view on the same rows (by key).
    pub(crate) fn mutate<R>(
        &mut self,
        anchor: Anchor,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut M, &mut Context<Self>) -> R,
    ) -> R {
        let top = self.model.row_key(self.scroll.first);
        let sel = self.selected.and_then(|r| self.model.row_key(r));
        let out = f(&mut self.model, cx);
        let count = self.count();
        self.selected = sel.and_then(|k| self.model.row_of_key(&k));
        match anchor {
            Anchor::Keep => {
                if let Some(row) = top.and_then(|k| self.model.row_of_key(&k)) {
                    self.scroll.first = row;
                }
                self.scroll.clamp(count);
            }
            Anchor::Top => {
                self.scroll.jump_to(0, count);
                if let Some(s) = self.selected {
                    self.scroll.ensure_visible(s, count);
                }
            }
        }
        cx.notify();
        out
    }

    pub(crate) fn toggle(&mut self, row: u64, cx: &mut Context<Self>) {
        self.mutate(Anchor::Keep, cx, |m, cx| m.toggle(row, cx));
    }

    pub(crate) fn select(&mut self, row: u64, cx: &mut Context<Self>) {
        let count = self.count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
        self.set_selected(row, cx);
        self.scroll.ensure_visible(row, count);
        cx.notify();
    }

    /// Marks `row` selected and reports its object if it changed.
    fn set_selected(&mut self, row: u64, cx: &mut Context<Self>) {
        self.selected = Some(row);
        let target = self.model.target(row);
        if let Some(t) = target
            && self.reported != Some(t)
        {
            cx.emit(TableEvent::Object {
                action: ObjectAction::Select,
                target: t,
            });
        }
        self.reported = target;
    }

    /// Runs `action` on the selected row's object.
    pub(crate) fn act(&mut self, action: ObjectAction, row: Option<u64>, cx: &mut Context<Self>) {
        let Some(row) = row.or(self.selected) else {
            return;
        };
        if let Some(target) = self.model.target(row) {
            cx.emit(TableEvent::Object { action, target });
        } else {
            self.status = "No object on this row".into();
            cx.notify();
        }
    }

    fn move_sel(&mut self, delta: i64, cx: &mut Context<Self>) {
        let cur = self.selected.unwrap_or(self.scroll.first);
        let next = cur.saturating_add_signed(delta);
        self.select(next, cx);
    }

    pub(crate) fn cell_text(&self, row: u64, col: usize) -> Option<SharedString> {
        self.model.cells(row)?.get(col).cloned()
    }

    pub(crate) fn copy_cell(&mut self, row: u64, col: usize, cx: &mut Context<Self>) {
        match self.cell_text(row, col) {
            Some(text) => {
                platform::copy_text(cx, text.to_string());
                self.status =
                    format!("Copied row {} column {}", group_digits(row + 1), col + 1).into();
            }
            None => self.status = "Row not loaded yet".into(),
        }
        cx.notify();
    }

    pub(crate) fn copy_row(&mut self, row: u64, cx: &mut Context<Self>) {
        if let Some(cells) = self.model.cells(row) {
            let text = cells
                .iter()
                .map(SharedString::as_ref)
                .collect::<Vec<&str>>()
                .join("\t");
            platform::copy_text(cx, text);
            self.status = format!("Copied row {}", group_digits(row + 1)).into();
            cx.notify();
        }
    }

    pub(crate) fn header_click(&mut self, col: usize, cx: &mut Context<Self>) {
        let descending = match self.sort {
            Some((c, d)) if c == col => !d,
            // Numbers start with the largest; text starts at A.
            _ => self.columns.get(col).is_some_and(|c| c.numeric),
        };
        self.sort = Some((col, descending));
        cx.emit(TableEvent::Sort { col, descending });
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let theme = cx.theme();
        let header_bounds = self.header_bounds.clone();
        let probe = self.probe.clone();
        if let Some(p) = &probe {
            p.borrow_mut().header_cells.clear();
        }
        h_flex()
            .id("vtable-header")
            .h(px64(ROW_H))
            .flex_shrink_0()
            .bg(theme.table_head)
            .text_color(theme.table_head_foreground)
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .on_prepaint(move |b, _, _| header_bounds.set(b))
            .children(self.columns.iter().enumerate().map(|(ix, col)| {
                let arrow = match self.sort {
                    Some((c, true)) if c == ix => " \u{25BC}",
                    Some((c, false)) if c == ix => " \u{25B2}",
                    _ => "",
                };
                h_flex()
                    .id(("th", ix))
                    .w(px(self.widths[ix]))
                    .flex_shrink_0()
                    .h_full()
                    .relative()
                    .px_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(col.numeric, gpui_kit::Styled::justify_end)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.table_hover))
                    .child(format!("{}{arrow}", col.name))
                    .when_some(probe.clone(), |d, p| {
                        d.on_prepaint(move |b, _, _| p.borrow_mut().header_cells.push(b))
                    })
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
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                    this.resize_start = (e.position.x, this.widths[ix]);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .on_drag(ColResize(ix), |_, _, _, cx| cx.new(|_| Empty)),
                    )
            }))
    }

    #[allow(clippy::too_many_lines)] // one row builder: cells, disclosure, placeholders, probe
    fn render_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows = self.visible_rows();
        self.model.rows_needed(rows.clone(), cx);
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let probe = self.probe.clone();
        if let Some(p) = &probe {
            let mut p = p.borrow_mut();
            p.rows.clear();
            p.first_row_cells.clear();
            p.placeholders = 0;
            p.first = self.scroll.first;
            p.offset = self.scroll.offset;
            p.row_count = self.count();
        }
        let row_h = px64(ROW_H);
        let mut out = Vec::with_capacity(usize::try_from(rows.end - rows.start).unwrap_or(0));
        for (i, r) in rows.enumerate() {
            let tree = self.model.tree_info(r);
            let cells = self.model.cells(r);
            let selected = self.selected == Some(r);
            let mut row = h_flex()
                .id(("row", i))
                .h(row_h)
                .flex_shrink_0()
                .w_full()
                .border_b_1()
                .border_color(theme.table_row_border)
                .when(r % 2 == 1, |d| d.bg(theme.tokens.table_even))
                .when(!selected, |d| d.hover(|s| s.bg(theme.table_hover)))
                .when(selected, |d| d.bg(theme.table_active))
                .on_mouse_down(MouseButton::Right, {
                    let ctx_cell = self.ctx_cell.clone();
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        ctx_cell.set(Some((r, this.sel_col)));
                        this.set_selected(r, cx);
                        this.focus.focus(window, cx);
                        cx.notify();
                    })
                });
            if cells.is_none()
                && let Some(p) = &probe
            {
                p.borrow_mut().placeholders += 1;
            }
            for (c, col) in self.columns.iter().enumerate() {
                let text = cells.and_then(|cs| cs.get(c)).cloned();
                let cell_sel = selected && self.sel_col == c;
                let mut cell = h_flex()
                    .id(("td", c))
                    .w(px(self.widths[c]))
                    .flex_shrink_0()
                    .h_full()
                    .px_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_sm()
                    .when(cell_sel, |d| {
                        d.border_1().border_color(theme.table_active_border)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.sel_col = c;
                            this.set_selected(r, cx);
                            this.focus.focus(window, cx);
                            if e.click_count == 2 {
                                this.act(ObjectAction::Inspect, Some(r), cx);
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _: &MouseDownEvent, _, _| {
                            this.sel_col = c;
                        }),
                    );
                if col.numeric {
                    cell = cell.justify_end();
                }
                if col.mono {
                    cell = cell.font_family(mono.clone());
                }
                if i == 0
                    && let Some(p) = &probe
                {
                    let p = p.clone();
                    cell = cell.on_prepaint(move |b, _, _| p.borrow_mut().first_row_cells.push(b));
                }
                if c == 0
                    && let Some(t) = tree
                {
                    let arrow = match (t.expandable, t.expanded, t.loading) {
                        (_, _, true) => "\u{2026}",
                        (true, true, _) => "\u{25BE}",
                        (true, false, _) => "\u{25B8}",
                        (false, _, _) => " ",
                    };
                    #[allow(clippy::cast_precision_loss)] // tree depth, far below 2^24
                    let indent = INDENT * t.depth as f32;
                    cell = cell.child(div().w(px(indent)).flex_shrink_0()).child(
                        div()
                            .id("disclosure")
                            .w(px(DISCLOSURE_W))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .child(arrow)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.set_selected(r, cx);
                                    this.toggle(r, cx);
                                }),
                            ),
                    );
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
            out.push(row.into_any_element());
        }
        out
    }

    fn render_scrollbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let theme = cx.theme();
        let count = self.count();
        let (top, thumb_h) = self.scroll.thumb(self.scroll.viewport_h, count);
        let track_bounds = self.track_bounds.clone();
        let probe = self.probe.clone();
        div()
            .id("vtable-track")
            .w(px(SCROLLBAR_W))
            .h_full()
            .flex_shrink_0()
            .relative()
            .bg(theme.table_head)
            .on_prepaint(move |b, _, _| track_bounds.set(b))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    let t = this.track_bounds.get();
                    let y = f64::from(e.position.y - t.origin.y) - thumb_h / 2.0;
                    let track = f64::from(t.size.height);
                    let count = this.count();
                    let f = this.scroll.fraction_at(y, track, count);
                    this.scroll.set_fraction(f, count);
                    this.thumb_grab = thumb_h / 2.0;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("vtable-thumb")
                    .absolute()
                    .left(px(2.))
                    .w(px(SCROLLBAR_W - 4.))
                    .top(px64(top))
                    .h(px64(thumb_h))
                    .rounded_md()
                    .bg(theme.muted_foreground.opacity(0.5))
                    .hover(|s| s.bg(theme.muted_foreground.opacity(0.8)))
                    .when_some(probe, |d, p| {
                        d.on_prepaint(move |b, _, _| p.borrow_mut().thumb = Some(b))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            let t = this.track_bounds.get();
                            this.thumb_grab = f64::from(e.position.y - t.origin.y) - top;
                            cx.stop_propagation();
                        }),
                    )
                    .on_drag(ThumbDrag, |_, _, _, cx| cx.new(|_| Empty)),
            )
    }

    fn context_menu_target(&self) -> Rc<Cell<Option<(u64, usize)>>> {
        self.ctx_cell.clone()
    }
}

impl<M: TableModel> Render for VTable<M> {
    #[allow(clippy::too_many_lines)] // the table's event wiring, kept together
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.count();
        self.scroll.clamp(count);
        let theme = cx.theme().clone();
        let header = self.render_header(cx);
        let rows = self.render_rows(cx);
        let scrollbar = self.render_scrollbar(cx);
        let probe = self.probe.clone();
        let entity = cx.entity();
        let ctx_cell = self.context_menu_target();
        let total_w: f32 = self.widths.iter().sum();
        let status = format!(
            "{} rows{}{}",
            group_digits(count),
            self.selected.map_or_else(String::new, |s| format!(
                "   row {} selected",
                group_digits(s + 1)
            )),
            if self.status.is_empty() {
                String::new()
            } else {
                format!("   {}", self.status)
            }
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
                if let Some(p) = &probe {
                    p.borrow_mut().body = Some(b);
                }
                // The viewport height is known only after layout; render again if it changed.
                let h = f64::from(b.size.height);
                if (entity.read(cx).scroll.viewport_h - h).abs() > f64::EPSILON {
                    let entity = entity.clone();
                    window.on_next_frame(move |_, cx| {
                        entity.update(cx, |this, cx| {
                            this.scroll.viewport_h = h;
                            let n = this.count();
                            this.scroll.clamp(n);
                            cx.notify();
                        });
                    });
                }
            })
            .child(
                v_flex()
                    .absolute()
                    .left_0()
                    .top(-px64(self.scroll.offset))
                    .min_w(px(total_w))
                    .w_full()
                    .children(rows),
            )
            .context_menu({
                let entity = cx.entity();
                move |menu, _, cx| {
                    let Some((row, col)) = ctx_cell.get() else {
                        return menu;
                    };
                    let (has_object, tree) = {
                        let t = entity.read(cx);
                        (t.model.target(row).is_some(), t.model.is_tree())
                    };
                    let e = entity.clone();
                    let on = move |f: fn(&mut Self, u64, usize, &mut Context<Self>)| {
                        let e = e.clone();
                        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                            e.update(cx, |t, cx| f(t, row, col, cx));
                        }
                    };
                    let mut menu = menu
                        .item(PopupMenuItem::label(format!(
                            "Row {}",
                            group_digits(row + 1)
                        )))
                        .item(PopupMenuItem::new("Copy cell").on_click(on(Self::copy_cell)))
                        .item(
                            PopupMenuItem::new("Copy row (tab separated)")
                                .on_click(on(|t, r, _, cx| t.copy_row(r, cx))),
                        );
                    if has_object {
                        menu = menu
                            .item(PopupMenuItem::separator())
                            .item(PopupMenuItem::new("Inspect object").on_click(on(
                                |t, r, _, cx| t.act(ObjectAction::Inspect, Some(r), cx),
                            )))
                            .item(PopupMenuItem::new("Show in dominator tree").on_click(on(
                                |t, r, _, cx| t.act(ObjectAction::ShowInDominatorTree, Some(r), cx),
                            )))
                            .item(
                                PopupMenuItem::new("List instances of the class").on_click(on(
                                    |t, r, _, cx| t.act(ObjectAction::ListInstances, Some(r), cx),
                                )),
                            );
                    }
                    if tree {
                        menu = menu.item(PopupMenuItem::separator()).item(
                            PopupMenuItem::new("Expand / collapse")
                                .on_click(on(|t, r, _, cx| t.toggle(r, cx))),
                        );
                    }
                    menu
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
                let n = this.scroll.full_rows();
                this.scroll_by_px(-crate::scroll::f64_of(n) * ROW_H);
                this.move_sel(-i64::try_from(n).unwrap_or(i64::MAX), cx);
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| {
                let n = this.scroll.full_rows();
                this.scroll_by_px(crate::scroll::f64_of(n) * ROW_H);
                this.move_sel(i64::try_from(n).unwrap_or(i64::MAX), cx);
            }))
            .on_action(cx.listener(|this, _: &Home, _, cx| this.select(0, cx)))
            .on_action(cx.listener(|this, _: &End, _, cx| this.select(u64::MAX, cx)))
            .on_action(cx.listener(|this, _: &Left, _, cx| {
                match this
                    .selected
                    .and_then(|r| this.model.tree_info(r).map(|t| (r, t)))
                {
                    Some((r, t)) if t.expanded => this.toggle(r, cx),
                    Some(_) => {}
                    None => {
                        this.sel_col = this.sel_col.saturating_sub(1);
                        cx.notify();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &Right, _, cx| {
                match this
                    .selected
                    .and_then(|r| this.model.tree_info(r).map(|t| (r, t)))
                {
                    Some((r, t)) if t.expandable && !t.expanded => this.toggle(r, cx),
                    Some(_) => {}
                    None => {
                        this.sel_col = (this.sel_col + 1).min(this.columns.len().saturating_sub(1));
                        cx.notify();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &Toggle, _, cx| {
                if let Some(r) = this.selected {
                    this.toggle(r, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                if let Some(r) = this.selected {
                    let c = this.sel_col;
                    this.copy_cell(r, c, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyRow, _, cx| {
                if let Some(r) = this.selected {
                    this.copy_row(r, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Inspect, _, cx| {
                this.act(ObjectAction::Inspect, None, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowInDominatorTree, _, cx| {
                this.act(ObjectAction::ShowInDominatorTree, None, cx);
            }))
            .on_action(cx.listener(|this, _: &ListInstances, _, cx| {
                this.act(ObjectAction::ListInstances, None, cx);
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ThumbDrag>, _, cx| {
                let t = this.track_bounds.get();
                let track = f64::from(t.size.height);
                let top = f64::from(e.event.position.y - t.origin.y) - this.thumb_grab;
                let count = this.count();
                let f = this.scroll.fraction_at(top, track, count);
                this.scroll.set_fraction(f, count);
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ColResize>, _, cx| {
                let col = e.drag(cx).0;
                let (x0, w0) = this.resize_start;
                this.widths[col] = (w0 + f32::from(e.event.position.x - x0)).max(MIN_COL_W);
                cx.notify();
            }))
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(header)
                    .child(div().flex_1().h(px64(ROW_H)).bg(theme.table_head)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(body)
                    .child(scrollbar),
            )
            .child(
                div()
                    .h(px(STATUS_H))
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

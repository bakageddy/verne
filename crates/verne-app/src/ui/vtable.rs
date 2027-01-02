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
//!
//! How a cell is drawn comes from its column ([`ColKind`]): names with their kind marker and
//! their package dimmed, numbers right-aligned in the monospace font, shares with a bar. The
//! name column ([`ColumnSpec::flex`]) takes the width the others leave. A row that stands for
//! an object or a class has a menu of actions (right click, the Menu key or Shift+F10), which
//! the table reports to its owner ([`TableEvent::Object`]).

use std::cell::{Cell, RefCell};
use std::ops::{Deref, Range};
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, Icon, IconName, h_flex,
    menu::{PopupMenu, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, DismissEvent, DragMoveEvent, Empty, Entity,
    EventEmitter, FocusHandle, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    KeyBinding, MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Render,
    ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    actions, anchored, deferred, div, point, px,
};
use serde::{Deserialize, Serialize};

use crate::format::group_digits;
use crate::platform;
use crate::scroll::Scroll;
pub(crate) use crate::ui::style::ROW_H;
use crate::ui::style::{
    DISCLOSURE_W, INDENT, Kind, MARKER, MIN_COL_W, RADIUS, SCROLLBAR_W, SHARE_TEXT_W, STATUS_H,
    TEXT_MD, TEXT_SM, marker, name_runs, pal, share_bar, share_of, sp,
};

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
        Open,
        Inspect,
        ShowInDominatorTree,
        ListInstances,
        RowMenu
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
        KeyBinding::new("enter", Open, ctx),
        KeyBinding::new("space", Toggle, ctx),
        KeyBinding::new("ctrl-enter", Inspect, ctx),
        KeyBinding::new("ctrl-d", ShowInDominatorTree, ctx),
        KeyBinding::new("ctrl-i", ListInstances, ctx),
        KeyBinding::new("menu", RowMenu, ctx),
        KeyBinding::new("shift-f10", RowMenu, ctx),
    ]);
}

/// `x` pixels as GPUI's `f32` pixels. Every value passed is below the viewport size.
#[allow(clippy::cast_possible_truncation)] // viewport-sized values; f32 is GPUI's unit
pub(crate) fn px64(x: f64) -> Pixels {
    px(x as f32)
}

/// How a column's cells are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ColKind {
    /// Plain text.
    Text,
    /// A class name or an object's label: the row's kind marker, the package dimmed.
    Name,
    /// A count or a size: right-aligned, monospace.
    Number,
    /// A share of the heap (`"39.36%"`): a bar, then the figure.
    Share,
    /// Monospace text (field names, report lines).
    Mono,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ColumnSpec {
    pub name: SharedString,
    /// The width; for the flex column, the least it takes.
    pub width: f32,
    pub kind: ColKind,
    /// Takes the width the other columns leave.
    pub flex: bool,
}

impl ColumnSpec {
    pub(crate) fn text(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            kind: ColKind::Text,
            flex: false,
        }
    }

    /// The name column: marker, package dimmed, takes the slack.
    pub(crate) fn name(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            kind: ColKind::Name,
            flex: true,
        }
    }

    pub(crate) fn number(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            kind: ColKind::Number,
            flex: false,
        }
    }

    pub(crate) fn share(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            kind: ColKind::Share,
            flex: false,
        }
    }

    pub(crate) fn mono(name: &'static str, width: f32) -> Self {
        Self {
            name: name.into(),
            width,
            kind: ColKind::Mono,
            flex: false,
        }
    }

    /// A text column that takes the slack (no marker).
    pub(crate) fn flexible(mut self) -> Self {
        self.flex = true;
        self
    }

    /// Right-aligned, and sorted largest first on the first click.
    pub(crate) fn numeric(&self) -> bool {
        matches!(self.kind, ColKind::Number | ColKind::Share)
    }

    fn mono_font(&self) -> bool {
        matches!(self.kind, ColKind::Number | ColKind::Share | ColKind::Mono)
    }
}

/// The object a row stands for, which every view can select, inspect and navigate from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    /// Object id (for a class, the id of its class object).
    pub object: u32,
    /// The class whose instances "list instances" shows: the class itself for a histogram row,
    /// the object's class otherwise.
    pub class: Option<u32>,
}

/// What to do with a row's object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ObjectAction {
    /// The row became the selected one.
    Select,
    /// Open it in the object panel (double click, Enter, Ctrl+Enter).
    Inspect,
    ShowInDominatorTree,
    ListInstances,
    RetainedSet,
    ImmediateDominators,
    PathsFromRoots,
    /// The collection (or array) statistics of the class's instances.
    Collections,
    /// The strings with the same text as this one.
    StringsWithText,
    CopyAddress,
    CopyClassName,
}

impl ObjectAction {
    /// The actions a row's menu offers, in order, with their labels and keys.
    pub(crate) const MENU: [(Self, &'static str, Option<&'static str>); 10] = [
        (Self::Inspect, "Open in the object panel", Some("Enter")),
        (
            Self::ListInstances,
            "List instances of the class",
            Some("Ctrl+I"),
        ),
        (Self::RetainedSet, "Retained set", None),
        (Self::ImmediateDominators, "Immediate dominators", None),
        (
            Self::ShowInDominatorTree,
            "Show in dominator tree",
            Some("Ctrl+D"),
        ),
        (Self::PathsFromRoots, "Paths from GC roots", None),
        (
            Self::Collections,
            "Collections or arrays of the class",
            None,
        ),
        (Self::StringsWithText, "Strings with the same text", None),
        (Self::CopyAddress, "Copy address", None),
        (Self::CopyClassName, "Copy class name", None),
    ];
}

/// The formatted cells of one row, with what the row stands for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Row {
    pub cells: Box<[SharedString]>,
    pub kind: Option<Kind>,
}

impl Row {
    pub(crate) fn with_kind(mut self, kind: Option<Kind>) -> Self {
        self.kind = kind;
        self
    }
}

impl<const N: usize> From<[SharedString; N]> for Row {
    fn from(cells: [SharedString; N]) -> Self {
        Self {
            cells: Box::new(cells),
            kind: None,
        }
    }
}

impl From<Vec<SharedString>> for Row {
    fn from(cells: Vec<SharedString>) -> Self {
        Self {
            cells: cells.into_boxed_slice(),
            kind: None,
        }
    }
}

impl Deref for Row {
    type Target = [SharedString];

    fn deref(&self) -> &[SharedString] {
        &self.cells
    }
}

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

/// What a row is ordered by in one column: the raw figure or name the sort compares, never the
/// formatted text. Variants order as listed: a row without a value comes first (ascending).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SortKey {
    Missing,
    Num(i128),
    /// An object by its class's rank by name ([`crate::adapter::Heap::class_ranks`]), then its
    /// address.
    Name(u32, u64),
    Text(String),
}

impl SortKey {
    /// A float as an integer that orders as the float does (`total_cmp`).
    pub(crate) fn float(f: f64) -> Self {
        let b = f.to_bits().cast_signed();
        Self::Num(i128::from(
            b ^ (((b >> 63).cast_unsigned() >> 1).cast_signed()),
        ))
    }
}

/// What the table needs from its data.
pub(crate) trait TableModel: Sized + 'static {
    fn columns(&self) -> Vec<ColumnSpec>;
    fn row_count(&self) -> u64;
    /// The row's cells, or `None` while it loads (a placeholder is drawn).
    fn cells(&self, row: u64) -> Option<&[SharedString]>;
    /// What the row stands for (its marker), once its cells are there.
    fn kind(&self, _row: u64) -> Option<Kind> {
        None
    }
    fn tree_info(&self, _row: u64) -> Option<TreeInfo> {
        None
    }
    /// Whether the cell is drawn dimmed (a SQL result's `NULL`).
    fn faint(&self, _row: u64, _col: usize) -> bool {
        false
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
    /// Whether a click on column `col`'s header sorts by it (else the header is inert).
    fn sortable(&self, _col: usize) -> bool {
        false
    }
    /// The column the rows are ordered by, and whether largest (or Z) first; `None` when no
    /// column's. The header's arrow shows this, so it is the model's own order, never a wish.
    fn sort_order(&self) -> Option<(usize, bool)> {
        None
    }
    /// Row `row`'s key in column `col`, for the self-check; `None` when the row's level keeps
    /// its own order (stack frames, a summary's groups).
    fn sort_key(&self, _row: u64, _col: usize) -> Option<SortKey> {
        None
    }
    /// Sorts by column `col` itself (in the background when long); `false` leaves the sort to
    /// the table's owner ([`TableEvent::Sort`]), which replaces the rows.
    fn sort_by(&mut self, _col: usize, _descending: bool, _cx: &mut Context<VTable<Self>>) -> bool {
        false
    }
    /// What the model computes in the background now (a sort, a child list).
    fn busy(&self) -> Option<SharedString> {
        None
    }
    /// Drops the formatted rows so they are formatted again (the size switch changed).
    fn reformat(&mut self) {}
}

/// What the table reports to its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableEvent {
    /// A header was clicked and the model does not sort itself. The owner sorts; the table
    /// only shows the indicator.
    Sort { col: usize, descending: bool },
    /// The model's busy state changed ([`TableModel::busy`]).
    Busy,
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
struct HThumbDrag;
#[derive(Clone)]
struct ColResize(usize);

/// The horizontal offset `x` kept where the columns can go: from 0 to the width of the columns
/// that does not fit in the view (0 when they all fit). A NaN becomes 0.
pub(crate) fn clamp_h_offset(x: f32, content_w: f32, view_w: f32) -> f32 {
    x.max(0.0).min((content_w - view_w).max(0.0))
}

/// The horizontal scrollbar's thumb `(left, width)` in a track of `track_w` pixels, as the
/// vertical one: proportional size with a 24 px minimum, position linear in the offset.
fn h_thumb(offset: f32, content_w: f32, view_w: f32, track_w: f32) -> (f32, f32) {
    let w = (track_w * view_w / content_w.max(1.0)).clamp(24.0_f32.min(track_w), track_w);
    let max = (content_w - view_w).max(0.0);
    let f = if max > 0.0 { offset / max } else { 0.0 };
    ((track_w - w) * f, w)
}

/// The offset a horizontal thumb whose left edge is at `left` stands for.
fn h_offset_at(left: f32, content_w: f32, view_w: f32, track_w: f32) -> f32 {
    let w = h_thumb(0.0, content_w, view_w, track_w).1;
    let max = (content_w - view_w).max(0.0);
    clamp_h_offset(left / (track_w - w).max(1.0) * max, content_w, view_w)
}

/// The offset that shows the column spanning `left..right` (content x), moving as little as
/// possible from `offset`; a column wider than the view shows its left edge.
fn offset_showing(offset: f32, left: f32, right: f32, view_w: f32) -> f32 {
    if left < offset || right - left >= view_w {
        left
    } else if right > offset + view_w {
        right - view_w
    } else {
        offset
    }
}

/// Where the view should go after a structural change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Anchor {
    /// Keep the first visible row's node at the top (tree expansion, data arrival).
    Keep,
    /// Go to the top, then show the selection if it is still there (sort, filter).
    Top,
}

/// What a row menu item does to its table.
pub(crate) type RowFn<T> = Rc<dyn Fn(&mut T, &mut Context<T>)>;

/// An open row menu.
struct OpenMenu {
    view: Entity<PopupMenu>,
    at: Point<Pixels>,
    _dismiss: Subscription,
}

pub(crate) struct VTable<M: TableModel> {
    pub model: M,
    pub focus: FocusHandle,
    pub scroll: Scroll,
    /// Column widths as the user left them (the flex column's is its least width).
    pub widths: Vec<f32>,
    pub columns: Vec<ColumnSpec>,
    pub selected: Option<u64>,
    pub sel_col: usize,
    /// The footer's note (what the rows are, why an action did nothing).
    pub status: SharedString,
    /// What Enter does on a row with an object.
    pub default_action: ObjectAction,
    /// The width the columns have to fill (the body's, less the scrollbar), known after layout.
    pub avail_w: f32,
    pub track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub header_bounds: Rc<Cell<Bounds<Pixels>>>,
    body_bounds: Rc<Cell<Bounds<Pixels>>>,
    thumb_grab: f64,
    /// How far the columns are scrolled left, in pixels ([`clamp_h_offset`] keeps it in range).
    h_offset: f32,
    h_track_bounds: Rc<Cell<Bounds<Pixels>>>,
    h_thumb_grab: f32,
    /// The column titles last drawn: a different set starts again at the left edge.
    drawn_cols: Vec<SharedString>,
    resize_start: (Pixels, f32),
    pub probe: Option<Rc<RefCell<LayoutProbe>>>,
    /// The target last reported as selected (so a re-selection is not reported again).
    reported: Option<Target>,
    menu: Option<OpenMenu>,
    /// The row and column the open menu is for.
    pub menu_row: Option<(u64, usize)>,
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
            status: SharedString::default(),
            default_action: ObjectAction::Inspect,
            avail_w: 0.0,
            track_bounds: Rc::default(),
            header_bounds: Rc::default(),
            body_bounds: Rc::default(),
            thumb_grab: 0.0,
            h_offset: 0.0,
            h_track_bounds: Rc::default(),
            h_thumb_grab: 0.0,
            drawn_cols: Vec::new(),
            resize_start: (px(0.), 0.0),
            probe: None,
            reported: None,
            menu: None,
            menu_row: None,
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

    /// The widths the columns are drawn at: the flex column takes what the others leave.
    pub(crate) fn drawn_widths(&self) -> Vec<f32> {
        let mut w = self.widths.clone();
        if let Some(i) = self.columns.iter().position(|c| c.flex) {
            let others: f32 = w
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, x)| x)
                .sum();
            if let Some(x) = w.get_mut(i) {
                *x = x.max(self.avail_w - others);
            }
        }
        w
    }

    /// The largest horizontal offset: how much of the drawn columns does not fit in the view.
    pub(crate) fn max_h_offset(&self) -> f32 {
        let content: f32 = self.drawn_widths().iter().sum();
        clamp_h_offset(f32::MAX, content, self.avail_w)
    }

    /// How far the columns are scrolled left.
    pub(crate) fn h_offset(&self) -> f32 {
        self.h_offset
    }

    /// Scrolls the columns to `x`, kept between 0 and [`Self::max_h_offset`].
    pub(crate) fn set_h_offset(&mut self, x: f32) {
        let content: f32 = self.drawn_widths().iter().sum();
        self.h_offset = clamp_h_offset(x, content, self.avail_w);
    }

    /// Scrolls sideways so that column `col` is in view (the keys moved the selected cell).
    fn show_col(&mut self, col: usize) {
        let widths = self.drawn_widths();
        let left: f32 = widths.iter().take(col).sum();
        let right = left + widths.get(col).copied().unwrap_or(0.0);
        self.set_h_offset(offset_showing(self.h_offset, left, right, self.avail_w));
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

    /// Reports the selected row's object when it was not known at selection (its remote
    /// page arrived since).
    pub(crate) fn report_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected
            && self.reported.is_none()
        {
            self.set_selected(row, cx);
        }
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

    /// Enter: the row's default action, or opening and closing a tree row without an object.
    fn open_row(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.selected else { return };
        if self.model.target(r).is_some() {
            self.act(self.default_action, Some(r), cx);
        } else if self.model.tree_info(r).is_some_and(|t| t.expandable) {
            self.toggle(r, cx);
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

    /// The row as text: its cells, tab separated.
    pub(crate) fn row_text(&self, row: u64) -> Option<String> {
        let cells = self.model.cells(row)?;
        Some(
            cells
                .iter()
                .map(SharedString::as_ref)
                .collect::<Vec<&str>>()
                .join("\t"),
        )
    }

    pub(crate) fn copy_row(&mut self, row: u64, cx: &mut Context<Self>) {
        if let Some(text) = self.row_text(row) {
            platform::copy_text(cx, text);
            self.status = format!("Copied row {}", group_digits(row + 1)).into();
            cx.notify();
        }
    }

    /// The order the rows are in, as the model reports it (what the header's arrow shows).
    pub(crate) fn sort(&self) -> Option<(usize, bool)> {
        self.model.sort_order()
    }

    /// A click on column `col`'s header: sorts by it (the other way when it is the order
    /// already), from the top; nothing when the column does not sort.
    pub(crate) fn header_click(&mut self, col: usize, cx: &mut Context<Self>) {
        if !self.model.sortable(col) {
            return;
        }
        let descending = match self.sort() {
            Some((c, d)) if c == col => !d,
            // Numbers start with the largest; text starts at A.
            _ => self.columns.get(col).is_some_and(ColumnSpec::numeric),
        };
        let handled = self.mutate(Anchor::Top, cx, |m, cx| m.sort_by(col, descending, cx));
        if !handled {
            cx.emit(TableEvent::Sort { col, descending });
        }
    }

    /// The items of `row`'s menu (`None` is a separator): the object actions when the row has
    /// an object, the copies, and expanding or collapsing a tree row.
    pub(crate) fn menu_items(
        &self,
        row: u64,
        col: usize,
    ) -> Vec<Option<(SharedString, RowFn<Self>)>> {
        let mut items: Vec<Option<(SharedString, RowFn<Self>)>> = Vec::new();
        if self.model.target(row).is_some() {
            for (action, label, _) in ObjectAction::MENU {
                if action == ObjectAction::CopyAddress {
                    items.push(None);
                }
                items.push(Some((
                    label.into(),
                    Rc::new(move |t, cx| t.act(action, Some(row), cx)),
                )));
            }
        }
        items.push(Some((
            "Copy row as text".into(),
            Rc::new(move |t, cx| t.copy_row(row, cx)),
        )));
        items.push(Some((
            "Copy cell".into(),
            Rc::new(move |t, cx| t.copy_cell(row, col, cx)),
        )));
        if let Some(t) = self.model.tree_info(row).filter(|t| t.expandable) {
            items.push(None);
            let label = if t.expanded { "Collapse" } else { "Expand" };
            items.push(Some((
                label.into(),
                Rc::new(move |t, cx| t.toggle(row, cx)),
            )));
        }
        items
    }

    /// Opens the row menu of `row` at `at` (a window position).
    pub(crate) fn open_menu(
        &mut self,
        row: u64,
        col: usize,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = self.menu_items(row, col);
        let this = cx.entity().downgrade();
        let menu = PopupMenu::build(window, cx, move |mut menu, _, _| {
            for item in items {
                menu = menu.item(match item {
                    None => PopupMenuItem::separator(),
                    Some((label, f)) => {
                        let this = this.clone();
                        PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let f = f.clone();
                            let _ = this.update(cx, |t, cx| f(t, cx));
                        })
                    }
                });
            }
            menu
        });
        let dismiss = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
            this.menu = None;
            this.menu_row = None;
            this.focus.focus(window, cx);
            cx.notify();
        });
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.menu = Some(OpenMenu {
            view: menu,
            at,
            _dismiss: dismiss,
        });
        self.menu_row = Some((row, col));
        cx.notify();
    }

    /// The Menu key: the selected row's menu, under the row.
    fn menu_from_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected else { return };
        let b = self.body_bounds.get();
        let first = self.scroll.first;
        #[allow(clippy::cast_precision_loss)] // rows on screen
        let y = (row.saturating_sub(first) + 1) as f64 * ROW_H - self.scroll.offset;
        let at = point(b.origin.x + px(sp::XXXL), b.origin.y + px64(y));
        let col = self.sel_col;
        self.open_menu(row, col, at, window, cx);
    }

    /// The header row, moved left by the horizontal offset as the rows are, so a click lands on
    /// the column drawn under the pointer.
    fn render_header(&self, widths: &[f32], cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let p = pal(cx);
        let header_bounds = self.header_bounds.clone();
        let probe = self.probe.clone();
        if let Some(pr) = &probe {
            pr.borrow_mut().header_cells.clear();
        }
        h_flex()
            .id("vtable-header")
            .h(px64(ROW_H))
            .flex_shrink_0()
            .relative()
            .left(px(-self.h_offset))
            .bg(p.raised)
            .text_color(p.text_muted)
            .border_b_1()
            .border_color(p.border)
            .text_size(px(TEXT_SM))
            .font_weight(FontWeight::MEDIUM)
            .on_prepaint(move |b, _, _| header_bounds.set(b))
            .children(self.columns.iter().enumerate().map(|(ix, col)| {
                let sorted = match self.sort() {
                    Some((c, d)) if c == ix => Some(d),
                    _ => None,
                };
                let sortable = self.model.sortable(ix);
                let numeric = col.numeric();
                let indicator = sorted.map(|d| {
                    Icon::new(if d {
                        IconName::ArrowDown
                    } else {
                        IconName::ArrowUp
                    })
                    .size(px(12.))
                    .text_color(p.accent)
                });
                h_flex()
                    .id(("th", ix))
                    .w(px(widths.get(ix).copied().unwrap_or(col.width)))
                    .flex_shrink_0()
                    .h_full()
                    .relative()
                    .px(px(sp::M))
                    .gap(px(sp::S))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(numeric, gpui_kit::Styled::justify_end)
                    .when(sorted.is_some(), |d| d.text_color(p.text))
                    .when(sortable, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(p.hover).text_color(p.text))
                    })
                    .when(numeric, |d| d.children(indicator.clone()))
                    .child(col.name.clone())
                    .when(!numeric, |d| d.children(indicator))
                    .when_some(probe.clone(), |d, pr| {
                        d.on_prepaint(move |b, _, _| pr.borrow_mut().header_cells.push(b))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.header_click(ix, cx)))
                    .child(
                        div()
                            .id(("resize", ix))
                            .absolute()
                            .top(px(sp::S))
                            .bottom(px(sp::S))
                            .right_0()
                            .w(px(5.))
                            .cursor_col_resize()
                            .border_r_1()
                            .border_color(p.border)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                    let w = this.drawn_widths().get(ix).copied().unwrap_or(0.0);
                                    this.resize_start = (e.position.x, w);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .on_drag(ColResize(ix), |_, _, _, cx| cx.new(|_| Empty)),
                    )
            }))
    }

    /// One cell's content.
    fn cell_content(
        col: &ColumnSpec,
        text: SharedString,
        kind: Option<Kind>,
        p: &crate::ui::style::Palette,
        mono: &SharedString,
    ) -> AnyElement {
        match col.kind {
            ColKind::Name => h_flex()
                .gap(px(sp::M))
                .min_w_0()
                .overflow_hidden()
                // Groups (sections, frames) have no marker: their names stand alone.
                .when_some(kind.filter(|k| *k != Kind::Group), |d, k| {
                    d.child(marker(k, p, mono))
                })
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(name_runs(text, p)),
                )
                .into_any_element(),
            ColKind::Share => {
                let f = share_of(&text);
                h_flex()
                    .w_full()
                    .gap(px(sp::M))
                    .when_some(f, |d, f| d.child(share_bar(f, p)))
                    .child(
                        div()
                            .w(px(SHARE_TEXT_W))
                            .flex_shrink_0()
                            .flex()
                            .justify_end()
                            .child(text),
                    )
                    .into_any_element()
            }
            _ => div()
                .overflow_hidden()
                .text_ellipsis()
                .child(text)
                .into_any_element(),
        }
    }

    #[allow(clippy::too_many_lines)] // one row builder: cells, disclosure, placeholders, probe
    fn render_rows(
        &mut self,
        widths: &[f32],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let rows = self.visible_rows();
        self.model.rows_needed(rows.clone(), cx);
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let focused = self.focus.contains_focused(window, cx);
        let probe = self.probe.clone();
        if let Some(pr) = &probe {
            let mut pr = pr.borrow_mut();
            pr.rows.clear();
            pr.first_row_cells.clear();
            pr.placeholders = 0;
            pr.first = self.scroll.first;
            pr.offset = self.scroll.offset;
            pr.row_count = self.count();
        }
        let row_h = px64(ROW_H);
        let menu_row = self.menu_row.map(|m| m.0);
        let mut out = Vec::with_capacity(usize::try_from(rows.end - rows.start).unwrap_or(0));
        for (i, r) in rows.enumerate() {
            let tree = self.model.tree_info(r);
            let cells = self.model.cells(r);
            let kind = self.model.kind(r);
            let selected = self.selected == Some(r);
            let mut row = h_flex()
                .id(("row", i))
                .h(row_h)
                .flex_shrink_0()
                .w_full()
                .relative()
                .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                .when(menu_row == Some(r) && !selected, |d| d.bg(p.hover))
                .when(selected, |d| {
                    d.bg(if focused { p.selected } else { p.hover })
                })
                .when(selected && focused, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(p.accent),
                    )
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                        this.set_selected(r, cx);
                        this.focus.focus(window, cx);
                        let col = this.sel_col;
                        this.open_menu(r, col, e.position, window, cx);
                        cx.stop_propagation();
                    }),
                );
            if cells.is_none()
                && let Some(pr) = &probe
            {
                pr.borrow_mut().placeholders += 1;
            }
            for (c, col) in self.columns.iter().enumerate() {
                let text = cells.and_then(|cs| cs.get(c)).cloned();
                let cell_sel = selected && focused && self.sel_col == c;
                let faint = self.model.faint(r, c);
                let mut cell = h_flex()
                    .id(("td", c))
                    .w(px(widths.get(c).copied().unwrap_or(col.width)))
                    .flex_shrink_0()
                    .h_full()
                    .px(px(sp::M))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(TEXT_MD))
                    .when(faint, |d| d.text_color(p.text_faint))
                    .when(cell_sel, |d| {
                        d.border_1().border_color(p.accent_soft).rounded(px(RADIUS))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.sel_col = c;
                            this.set_selected(r, cx);
                            this.focus.focus(window, cx);
                            if e.click_count == 2 {
                                this.open_row(cx);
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
                if col.numeric() {
                    cell = cell.justify_end();
                }
                if col.mono_font() {
                    cell = cell.font_family(mono.clone());
                }
                if i == 0
                    && let Some(pr) = &probe
                {
                    let pr = pr.clone();
                    cell = cell.on_prepaint(move |b, _, _| pr.borrow_mut().first_row_cells.push(b));
                }
                if c == 0
                    && let Some(t) = tree
                {
                    #[allow(clippy::cast_precision_loss)] // tree depth, far below 2^24
                    let indent = INDENT * t.depth as f32;
                    let icon = match (t.expandable, t.expanded, t.loading) {
                        (_, _, true) => Some(IconName::Loader),
                        (true, true, _) => Some(IconName::ChevronDown),
                        (true, false, _) => Some(IconName::ChevronRight),
                        (false, _, _) => None,
                    };
                    cell = cell
                        .pl(px(sp::S))
                        .child(div().w(px(indent)).flex_shrink_0())
                        .child(
                            div()
                                .id("disclosure")
                                .w(px(DISCLOSURE_W))
                                .h_full()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .text_color(p.text_faint)
                                .when_some(icon, |d, i| d.child(Icon::new(i).size(px(14.))))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.set_selected(r, cx);
                                        this.toggle(r, cx);
                                    }),
                                ),
                        )
                        .child(div().w(px(sp::XS)).flex_shrink_0());
                }
                cell = match text {
                    Some(t) => cell.child(Self::cell_content(col, t, kind, p, &mono)),
                    None => cell.child(
                        div()
                            .w(px(MARKER * 4.))
                            .h(px(6.))
                            .rounded(px(3.))
                            .bg(p.track),
                    ),
                };
                row = row.child(cell);
            }
            if let Some(pr) = &probe {
                let pr = pr.clone();
                row = row.on_prepaint(move |b, _, _| pr.borrow_mut().rows.push((r, b)));
            }
            out.push(row.into_any_element());
        }
        out
    }

    fn render_scrollbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<M> {
        let p = pal(cx);
        let count = self.count();
        let (top, thumb_h) = self.scroll.thumb(self.scroll.viewport_h, count);
        let track_bounds = self.track_bounds.clone();
        let probe = self.probe.clone();
        let scrolls = count > self.scroll.full_rows();
        div()
            .id("vtable-track")
            .w(px(SCROLLBAR_W))
            .h_full()
            .flex_shrink_0()
            .relative()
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
                    .rounded(px(3.))
                    .when(scrolls, |d| {
                        d.bg(p.border_strong).hover(|s| s.bg(p.text_faint))
                    })
                    .when_some(probe, |d, pr| {
                        d.on_prepaint(move |b, _, _| pr.borrow_mut().thumb = Some(b))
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

    /// The horizontal scrollbar under the rows, built as the vertical one; `None` when the
    /// columns fit (half a pixel of rounding in the flex column's width does not count).
    fn render_hscrollbar(&self, content_w: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view_w = self.avail_w;
        if self.max_h_offset() <= 0.5 {
            return None;
        }
        let p = pal(cx);
        let track_w = f32::from(self.h_track_bounds.get().size.width).max(view_w);
        let (left, thumb_w) = h_thumb(self.h_offset, content_w, view_w, track_w);
        let h_track_bounds = self.h_track_bounds.clone();
        let bar = div()
            .id("vtable-htrack")
            .h(px(SCROLLBAR_W))
            .w_full()
            .flex_shrink_0()
            .relative()
            .on_prepaint(move |b, _, _| h_track_bounds.set(b))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    let t = this.h_track_bounds.get();
                    let x = f32::from(e.position.x - t.origin.x) - thumb_w / 2.0;
                    let content: f32 = this.drawn_widths().iter().sum();
                    let track = f32::from(t.size.width);
                    this.set_h_offset(h_offset_at(x, content, this.avail_w, track));
                    this.h_thumb_grab = thumb_w / 2.0;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("vtable-hthumb")
                    .absolute()
                    .top(px(2.))
                    .h(px(SCROLLBAR_W - 4.))
                    .left(px(left))
                    .w(px(thumb_w))
                    .rounded(px(3.))
                    .bg(p.border_strong)
                    .hover(|s| s.bg(p.text_faint))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            let t = this.h_track_bounds.get();
                            this.h_thumb_grab = f32::from(e.position.x - t.origin.x) - left;
                            cx.stop_propagation();
                        }),
                    )
                    .on_drag(HThumbDrag, |_, _, _, cx| cx.new(|_| Empty)),
            );
        Some(bar.into_any_element())
    }
}

impl<M: TableModel> Render for VTable<M> {
    #[allow(clippy::too_many_lines)] // the table's event wiring, kept together
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.count();
        self.scroll.clamp(count);
        let p = pal(cx);
        // Another set of columns (a new result, a regrouping) starts at the left edge.
        if self.drawn_cols.len() != self.columns.len()
            || self
                .drawn_cols
                .iter()
                .zip(&self.columns)
                .any(|(a, c)| *a != c.name)
        {
            self.drawn_cols = self.columns.iter().map(|c| c.name.clone()).collect();
            self.h_offset = 0.0;
        }
        let widths = self.drawn_widths();
        let total_w: f32 = widths.iter().sum();
        // A resized column or view can leave the offset past the end.
        self.h_offset = clamp_h_offset(self.h_offset, total_w, self.avail_w);
        let header = self.render_header(&widths, cx);
        let rows = self.render_rows(&widths, window, cx);
        let scrollbar = self.render_scrollbar(cx);
        let hscrollbar = self.render_hscrollbar(total_w, cx);
        let probe = self.probe.clone();
        let entity = cx.entity();
        let body_bounds = self.body_bounds.clone();
        let left = if self.status.is_empty() {
            SharedString::default()
        } else {
            self.status.clone()
        };
        let right = format!(
            "{}{} rows",
            self.selected
                .map_or_else(String::new, |s| format!("row {} of ", group_digits(s + 1))),
            group_digits(count),
        );

        let body = div()
            .id("vtable-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .overflow_hidden()
            .on_scroll(cx.listener(|this, e: &ScrollEvent, window, cx| {
                let d = e.delta.pixel_delta(window.line_height());
                let (mut dx, mut dy) = (f32::from(d.x), f32::from(d.y));
                // Shift turns a plain wheel sideways (some platforms do that themselves and
                // send an x delta already).
                if e.modifiers.shift && dx.abs() < f32::EPSILON {
                    (dx, dy) = (dy, 0.0);
                }
                this.scroll_by_px(-f64::from(dy));
                if dx.abs() >= f32::EPSILON {
                    this.set_h_offset(this.h_offset() - dx);
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .on_prepaint(move |bounds, window, cx| {
                if let Some(pr) = &probe {
                    pr.borrow_mut().body = Some(bounds);
                }
                body_bounds.set(bounds);
                // The viewport is known only after layout; render again if it changed.
                let h = f64::from(bounds.size.height);
                let w = f32::from(bounds.size.width);
                let table = entity.read(cx);
                if (table.scroll.viewport_h - h).abs() > f64::EPSILON
                    || (table.avail_w - w).abs() > 0.5
                {
                    let entity = entity.clone();
                    window.on_next_frame(move |_, cx| {
                        entity.update(cx, |this, cx| {
                            this.scroll.viewport_h = h;
                            this.avail_w = w;
                            let n = this.count();
                            this.scroll.clamp(n);
                            cx.notify();
                        });
                    });
                }
            })
            .child(
                // As wide as the columns, so row backgrounds also cover what is scrolled in.
                v_flex()
                    .absolute()
                    .left(px(-self.h_offset))
                    .top(-px64(self.scroll.offset))
                    .min_w(px(total_w))
                    .w_full()
                    .children(rows),
            );

        let menu = self.menu.as_ref().map(|m| {
            deferred(
                anchored()
                    .position(m.at)
                    .snap_to_window_with_margin(px(sp::M))
                    .child(m.view.clone()),
            )
            .with_priority(2)
        });

        v_flex()
            .id("vtable")
            .size_full()
            .track_focus(&self.focus)
            .key_context("VTable")
            .bg(p.canvas)
            .text_color(p.text)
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
                    Some((r, t)) if t.depth > 0 => {
                        // To the parent row.
                        let parent = (0..r)
                            .rev()
                            .find(|&k| this.model.tree_info(k).is_some_and(|i| i.depth < t.depth));
                        if let Some(k) = parent {
                            this.select(k, cx);
                        }
                    }
                    Some(_) => {}
                    None => {
                        this.sel_col = this.sel_col.saturating_sub(1);
                        this.show_col(this.sel_col);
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
                        this.show_col(this.sel_col);
                        cx.notify();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &Toggle, _, cx| {
                if let Some(r) = this.selected {
                    this.toggle(r, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Open, _, cx| this.open_row(cx)))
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
            .on_action(cx.listener(|this, _: &RowMenu, window, cx| {
                this.menu_from_keyboard(window, cx);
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
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<HThumbDrag>, _, cx| {
                let t = this.h_track_bounds.get();
                let left = f32::from(e.event.position.x - t.origin.x) - this.h_thumb_grab;
                let content: f32 = this.drawn_widths().iter().sum();
                let track = f32::from(t.size.width);
                this.set_h_offset(h_offset_at(left, content, this.avail_w, track));
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ColResize>, _, cx| {
                let col = e.drag(cx).0;
                let (x0, w0) = this.resize_start;
                if let Some(w) = this.widths.get_mut(col) {
                    *w = (w0 + f32::from(e.event.position.x - x0)).max(MIN_COL_W);
                }
                cx.notify();
            }))
            .child(
                // The header is clipped to the body's width, so the scrolled columns never
                // pass over the vertical scrollbar's corner.
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(header)
                            .child(
                                div()
                                    .flex_1()
                                    .h(px64(ROW_H))
                                    .bg(p.raised)
                                    .border_b_1()
                                    .border_color(p.border),
                            ),
                    )
                    .child(
                        div()
                            .w(px(SCROLLBAR_W))
                            .flex_shrink_0()
                            .h(px64(ROW_H))
                            .bg(p.raised)
                            .border_b_1()
                            .border_color(p.border),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        // The horizontal bar sits under the rows, so the rows' viewport (the
                        // body) ends above it and the last row is never under it.
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(body)
                            .children(hscrollbar),
                    )
                    .child(scrollbar),
            )
            .child(
                h_flex()
                    .h(px(STATUS_H))
                    .flex_shrink_0()
                    .px(px(sp::M))
                    .gap(px(sp::L))
                    .justify_between()
                    .text_size(px(TEXT_SM))
                    .text_color(p.text_muted)
                    .bg(p.surface)
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(left),
                    )
                    .child(div().flex_shrink_0().whitespace_nowrap().child(right)),
            )
            .children(menu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h_offset_stays_between_zero_and_what_does_not_fit() {
        // 1000 px of columns in a 400 px view: 600 px can be scrolled.
        assert!(clamp_h_offset(-5.0, 1000.0, 400.0).abs() < f32::EPSILON);
        assert!((clamp_h_offset(250.0, 1000.0, 400.0) - 250.0).abs() < f32::EPSILON);
        assert!((clamp_h_offset(900.0, 1000.0, 400.0) - 600.0).abs() < f32::EPSILON);
        assert!((clamp_h_offset(f32::MAX, 1000.0, 400.0) - 600.0).abs() < f32::EPSILON);
        // Columns that fit never scroll.
        assert!(clamp_h_offset(50.0, 300.0, 400.0).abs() < f32::EPSILON);
        assert!(clamp_h_offset(f32::NAN, 1000.0, 400.0).abs() < f32::EPSILON);
    }

    #[test]
    fn h_thumb_round_trips_and_spans_the_track() {
        let (content, view, track) = (1000.0, 400.0, 400.0);
        let (left0, w) = h_thumb(0.0, content, view, track);
        assert!(left0.abs() < f32::EPSILON);
        assert!((w - 160.0).abs() < 1e-3);
        let (left_end, _) = h_thumb(600.0, content, view, track);
        assert!((left_end + w - track).abs() < 1e-3);
        let (left, _) = h_thumb(300.0, content, view, track);
        assert!((h_offset_at(left, content, view, track) - 300.0).abs() < 1e-3);
        // A thumb dragged past either end stops there.
        assert!(h_offset_at(-50.0, content, view, track).abs() < f32::EPSILON);
        assert!((h_offset_at(999.0, content, view, track) - 600.0).abs() < 1e-3);
    }

    #[test]
    fn showing_a_column_moves_as_little_as_needed() {
        // In view already: no move.
        assert!((offset_showing(100.0, 150.0, 250.0, 400.0) - 100.0).abs() < f32::EPSILON);
        // Left of the view: its left edge at the view's.
        assert!((offset_showing(100.0, 50.0, 150.0, 400.0) - 50.0).abs() < f32::EPSILON);
        // Right of the view: its right edge at the view's.
        assert!((offset_showing(100.0, 450.0, 600.0, 400.0) - 200.0).abs() < f32::EPSILON);
        // Wider than the view: its left edge.
        assert!((offset_showing(0.0, 300.0, 900.0, 400.0) - 300.0).abs() < f32::EPSILON);
    }
}

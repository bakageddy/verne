//! Every view of the registry, through the interfaces the workspace uses for all of them: each
//! is opened (the sidebar's views without an argument, the others for the histogram's largest
//! class), waited for, laid out, scrolled to its middle and its end, sorted by a header, and its
//! row menu read; then the row actions and the go-to box are driven. Nothing here knows a view's
//! row type: adding a view to the registry adds it to this run.

use std::cell::RefCell;
use std::rc::Rc;
use web_time::Instant;

use gpui_kit::{App, Context, Entity, Window};
use serde_json::json;

use super::{Phase, SelfCheck, round3, verify};
use crate::remote::asks::GoItem;
use crate::ui::body::AnyTable;
use crate::ui::main_view::MainView;
use crate::ui::registry::{Arg, Takes, VIEWS, ViewKind};
use crate::ui::shell::Shell;
use crate::ui::vtable::{LayoutProbe, ObjectAction, SortKey};

/// What the registry run remembers between frames.
#[derive(Default)]
pub(super) struct State {
    /// The view being checked (an index into [`VIEWS`]).
    view: usize,
    step: u32,
    since: u64,
    opened: Option<Instant>,
    /// When the view's rows were first seen drawn.
    filled_at: Option<Instant>,
    /// The frame it was first seen drawn: the layout is checked two frames later (the window
    /// lays the view out again once the object panel shows or goes).
    filled_frame: u64,
    probe: Rc<RefCell<LayoutProbe>>,
    /// The probe the table had before (the other phases' checks), put back after.
    prev_probe: Option<Rc<RefCell<LayoutProbe>>>,
    table: Option<Rc<dyn AnyTable>>,
    /// Milliseconds from opening each view to its first rows drawn.
    first_rows_ms: Vec<(String, f64)>,
    /// The class the argument views are opened for.
    class: Option<u32>,
    /// The object the go-to box is asked for by address.
    object: Option<u32>,
    goto_text: String,
    copied_before: usize,
    tour: Tour,
    /// Milliseconds each table's sort tour took.
    sort_ms: Vec<(String, f64)>,
    /// The object panel's tables toured after the views: an index into [`PANEL_TABS`].
    panel: usize,
}

/// Rows whose keys a sort check compares (from the top).
const SORT_ROWS: u64 = 400;

/// A click on every header of one table, twice for the columns that sort.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // the steps of one script
struct Tour {
    col: usize,
    /// The second click on the column.
    second: bool,
    waiting: bool,
    since: u64,
    before_sort: Option<(usize, bool)>,
    before_rows: Vec<Option<crate::ui::vtable::RowKey>>,
    /// The first row's key after the first click on the column.
    first_key: Option<SortKey>,
    distinct: bool,
    /// Frames spent expanding the first row before the clicks.
    expanded: bool,
    started: Option<Instant>,
}

/// Whether rows `0..n` are in the order `(col, desc)` says, siblings compared at each depth
/// (rows without a key keep their own order); and whether the first level shows two keys or
/// more.
fn check_order(t: &dyn AnyTable, col: usize, desc: bool, cx: &App) -> (bool, bool, String) {
    let n = t.count(cx).min(SORT_ROWS);
    let mut last: Vec<Option<SortKey>> = Vec::new();
    let mut first: Option<SortKey> = None;
    let mut distinct = false;
    for r in 0..n {
        let (depth, key, _) = t.sort_probe(r, col, cx);
        let d = depth as usize;
        last.resize(d + 1, None);
        if let (Some(k), Some(Some(p))) = (&key, last.get(d)) {
            let ok = if desc { p >= k } else { p <= k };
            if !ok {
                return (false, distinct, format!("row {r}: {p:?} then {k:?}"));
            }
        }
        if d == 0 && key.is_some() {
            match &first {
                None => first.clone_from(&key),
                Some(f) => distinct |= Some(f) != key.as_ref(),
            }
        }
        if let Some(x) = last.get_mut(d) {
            *x = key;
        }
    }
    (true, distinct, format!("{n} rows"))
}

/// The panel's tabs toured, in order.
const PANEL_TABS: [crate::ui::object_panel::PanelTab; 4] = [
    crate::ui::object_panel::PanelTab::Outgoing,
    crate::ui::object_panel::PanelTab::Incoming,
    crate::ui::object_panel::PanelTab::Fields,
    crate::ui::object_panel::PanelTab::Contents,
];

fn name(kind: ViewKind) -> String {
    format!("{kind:?}").to_lowercase()
}

impl SelfCheck {
    fn rs_step(&mut self, step: u32) {
        self.rs.step = step;
        self.rs.since = self.n;
    }

    fn rs_frames(&self) -> u64 {
        self.n.saturating_sub(self.rs.since)
    }

    /// The argument a view is opened for here.
    fn arg_for(&mut self, takes: Takes, m: &Entity<MainView>, cx: &App) -> Arg {
        if matches!(
            takes,
            Takes::Nothing | Takes::OptionalClass | Takes::OptionalObject
        ) {
            return Arg::None;
        }
        if self.rs.class.is_none() {
            self.rs.class = m
                .read(cx)
                .hist_table(cx)
                .and_then(|h| h.read(cx).model.source().class_at(0));
        }
        self.rs.class.map_or(Arg::None, Arg::Class)
    }

    /// Opens every view of the registry in turn and checks its table.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn registry(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(spec) = VIEWS.get(self.rs.view) else {
            let ms = json!(
                self.rs
                    .first_rows_ms
                    .iter()
                    .map(|(k, v)| json!([k, v]))
                    .collect::<Vec<_>>()
            );
            self.field("registry_first_rows_ms", ms);
            let ms = json!(
                self.rs
                    .sort_ms
                    .iter()
                    .map(|(k, v)| json!([k, v]))
                    .collect::<Vec<_>>()
            );
            self.field("registry_sort_tour_ms", ms);
            // The last view's table would keep its dump's session alive past the reopen.
            self.rs.table = None;
            if !self.panel_tour(m, window, cx) {
                return;
            }
            self.rs_step(0);
            self.next(Phase::Sql);
            return;
        };
        let kind = spec.kind;
        let label = name(kind);
        let table = m.read(cx).active_table(cx);
        match self.rs.step {
            0 => {
                let arg = self.arg_for(spec.takes, m, cx);
                self.rs.opened = Some(Instant::now());
                self.rs.probe.borrow_mut().rows.clear();
                m.update(cx, |v, cx| {
                    v.open_view(kind, arg, window, cx);
                });
                self.rs_step(1);
            }
            // Waits for the view and its table.
            1 => {
                let busy = {
                    let mv = m.read(cx);
                    mv.active_kind() != Some(kind) || mv.active_waiting(cx)
                };
                let Some(t) = table.filter(|_| !busy) else {
                    // A view without a table (the overview) is checked by being drawn.
                    if !busy && self.rs_frames() > 3 && m.read(cx).active_table(cx).is_none() {
                        self.check(&format!("view_{label}_opens"), true, "no table".into());
                        self.rs_next_view(cx);
                    } else if self.timed_out(&format!("view_{label}_opens")) {
                        self.rs_next_view(cx);
                    }
                    return;
                };
                if t.probe(cx).is_none_or(|p| !Rc::ptr_eq(&p, &self.rs.probe)) {
                    self.rs.prev_probe = t.probe(cx);
                    t.set_probe(Some(self.rs.probe.clone()), cx);
                    self.rs.table = Some(t);
                    return;
                }
                let filled = {
                    let p = self.rs.probe.borrow();
                    p.body.is_some()
                        && (p.row_count == 0 || (!p.rows.is_empty() && p.placeholders == 0))
                };
                if filled && self.rs.filled_at.is_none() {
                    self.rs.filled_at = Some(Instant::now());
                    self.rs.filled_frame = self.n;
                }
                if !filled || self.rs_frames() < 3 || self.n < self.rs.filled_frame + 2 {
                    if self.timed_out(&format!("view_{label}_draws_its_rows")) {
                        self.rs_next_view(cx);
                    }
                    return;
                }
                let ms = match (self.rs.opened, self.rs.filled_at) {
                    (Some(o), Some(f)) => round3((f - o).as_secs_f64() * 1e3),
                    _ => 0.0,
                };
                self.rs.first_rows_ms.push((label.clone(), ms));
                let res = verify(&self.rs.probe.borrow());
                let count = t.count(cx);
                self.check(
                    &format!("view_{label}_lays_out_its_rows"),
                    res.is_ok() || count == 0,
                    format!(
                        "{count} rows, first drawn {ms} ms after opening: {:?}",
                        res.err()
                    ),
                );
                t.set_fraction(0.5, cx);
                self.rs_step(2);
            }
            // The middle, then the end.
            2 | 3 if self.rs_frames() < 2 => {}
            2 => {
                let res = verify(&self.rs.probe.borrow());
                if let (Err(e), Some(t)) = (&res, &table)
                    && t.count(cx) > 0
                {
                    self.errors.push(format!("{label} at its middle: {e}"));
                }
                if let Some(t) = &table {
                    t.set_fraction(1.0, cx);
                }
                self.rs_step(3);
            }
            3 => {
                let count = table.as_ref().map_or(0, |t| t.count(cx));
                let res = verify(&self.rs.probe.borrow());
                let ok = count == 0 || res.as_ref().is_ok_and(|v| v.last + 1 == count);
                self.check(
                    &format!("view_{label}_scrolls_to_its_last_row"),
                    ok,
                    format!("{count} rows: {:?}", res.map(|v| v.last)),
                );
                // Every header, both ways for the columns that sort.
                self.rs.tour = Tour::default();
                self.rs_step(4);
            }
            4 => {
                let Some(t) = table else {
                    self.rs_next_view(cx);
                    return;
                };
                let busy = m.read(cx).active_waiting(cx);
                if !self.sort_tour(&label, &*t, busy, cx) {
                    return;
                }
                let res = verify(&self.rs.probe.borrow());
                self.check(
                    &format!("view_{label}_lays_out_after_sorting"),
                    res.is_ok() || t.count(cx) == 0,
                    format!("{:?}", res.err()),
                );
                // The row menu of the first row with an object.
                let row = (0..t.count(cx).min(64)).find(|&r| t.target(r, cx).is_some());
                if let Some(r) = row {
                    let labels = t.menu_labels(r, cx);
                    let want = ["Open in the object panel", "Retained set", "Copy address"];
                    let all = want.iter().all(|w| labels.iter().any(|l| l.as_ref() == *w));
                    self.check(
                        &format!("view_{label}_row_menu_has_the_object_actions"),
                        all,
                        format!("{} items", labels.len()),
                    );
                }
                self.rs_next_view(cx);
            }
            _ => {}
        }
    }

    /// Clicks every header of `t` (twice for those that sort) and checks, from the model's
    /// keys, that the rows are in the order the header shows, that the order changed, and
    /// that an inert header leaves the order and the arrow. A tree's first row is expanded
    /// first, so a second level is checked too. `true` once done.
    fn sort_tour(&mut self, label: &str, t: &dyn AnyTable, busy: bool, cx: &mut App) -> bool {
        if self.rs.tour.started.is_none() {
            self.rs.tour.started = Some(Instant::now());
        }
        if !self.rs.tour.expanded {
            let n = self.n;
            if self.rs.tour.since == 0 {
                self.rs.tour.since = n;
                // From the top: the first rows are formatted there.
                t.set_fraction(0.0, cx);
            }
            // Trees: wait for the first expandable row to open (at most a few seconds).
            if !t.expand_first(cx) && n < self.rs.tour.since + 300 {
                return false;
            }
            self.rs.tour.expanded = true;
        }
        let cols = t.columns(cx);
        let tour = &mut self.rs.tour;
        if tour.col >= cols {
            let ms = tour
                .started
                .map_or(0.0, |s| round3(s.elapsed().as_secs_f64() * 1e3));
            self.rs.sort_ms.push((label.to_owned(), ms));
            return true;
        }
        let col = tour.col;
        if !tour.waiting {
            tour.before_sort = t.sort(cx);
            let n = t.count(cx).min(SORT_ROWS);
            tour.before_rows = (0..n).map(|r| t.sort_probe(r, col, cx).2).collect();
            tour.waiting = true;
            tour.since = self.n;
            self.phase_start = Instant::now();
            t.header_click(col, cx);
            return false;
        }
        if self.n < tour.since + 1 || busy || t.busy(cx).is_some() {
            if self.timed_out(&format!("sort_{label}_col{col}")) {
                self.rs.tour.col += 1;
                self.rs.tour.waiting = false;
            }
            return false;
        }
        let sortable = t.sortable(col, cx);
        let sort = t.sort(cx);
        let before = tour.before_sort;
        if sortable {
            let Some((c, desc)) = sort.filter(|s| s.0 == col) else {
                // The owner's query may still be on its way.
                if self.timed_out(&format!("sort_{label}_col{col}_shows_its_arrow")) {
                    self.rs.tour.col += 1;
                    self.rs.tour.waiting = false;
                }
                return false;
            };
            // The second click turns the order around.
            let turned = !tour.second || before == Some((c, !desc));
            let (ordered, distinct, detail) = check_order(t, col, desc, cx);
            let first = t.sort_probe(0, col, cx).1;
            let changed = if tour.second {
                !tour.distinct || first.is_none() || first != tour.first_key
            } else {
                true
            };
            let dir = if desc { "descending" } else { "ascending" };
            // From the top, or where the selection is (it stays in view).
            let top = t.first_visible(cx) == 0 || t.selected(cx).is_some();
            self.check(
                &format!("sort_{label}_col{col}_{dir}"),
                ordered && turned && changed && top,
                format!(
                    "{detail}; turned {turned}, changed {changed}, at the top {top}, sort {sort:?}"
                ),
            );
            let tour = &mut self.rs.tour;
            if tour.second {
                tour.second = false;
                tour.col += 1;
            } else {
                tour.second = true;
                tour.first_key = first;
                tour.distinct = distinct;
            }
        } else {
            let n = t.count(cx).min(SORT_ROWS);
            let rows: Vec<_> = (0..n).map(|r| t.sort_probe(r, col, cx).2).collect();
            let same = rows == self.rs.tour.before_rows;
            self.check(
                &format!("sort_{label}_col{col}_inert"),
                sort == before && same,
                format!("sort {before:?} -> {sort:?}, rows unchanged {same}"),
            );
            self.rs.tour.col += 1;
        }
        self.rs.tour.waiting = false;
        false
    }

    /// The object panel's tables for the histogram's largest class object (its references
    /// both ways, its fields), then a collection's contents when the dump has one the panel
    /// reads: each toured as a view's table is. `true` once done.
    fn panel_tour(&mut self, m: &Entity<MainView>, window: &mut Window, cx: &mut App) -> bool {
        use crate::ui::object_panel::PanelTab;
        let Some(&tab) = PANEL_TABS.get(self.rs.panel) else {
            return true;
        };
        let panel = m.read(cx).panel.clone();
        if self.rs.step == 0 {
            let object = match tab {
                // A collection: the first instance listed of a class the panel reads.
                PanelTab::Contents => Self::collection(m, cx),
                _ => self.rs.class,
            };
            let Some(id) = object else {
                self.rs.panel += 1;
                return false;
            };
            m.update(cx, |v, cx| v.inspect(id, cx));
            panel.update(cx, |p, cx| p.set_tab(tab, cx));
            self.rs.tour = Tour::default();
            self.phase_start = Instant::now();
            self.rs_step(1);
            let _ = window;
            return false;
        }
        let p = panel.read(cx);
        let t: Option<Rc<dyn AnyTable>> = match tab {
            PanelTab::Outgoing => p.outgoing.clone().map(|t| Rc::new(t) as Rc<dyn AnyTable>),
            PanelTab::Incoming => p.incoming.clone().map(|t| Rc::new(t) as Rc<dyn AnyTable>),
            PanelTab::Fields => p.fields.clone().map(|t| Rc::new(t) as Rc<dyn AnyTable>),
            _ => p.contents.clone().map(|t| Rc::new(t) as Rc<dyn AnyTable>),
        };
        let label = format!("panel_{tab:?}").to_lowercase();
        let Some(t) = t else {
            if self.timed_out(&format!("{label}_opens")) {
                self.rs.panel += 1;
                self.rs_step(0);
            }
            return false;
        };
        if self.sort_tour(&label, &*t, false, cx) {
            self.rs.panel += 1;
            self.rs_step(0);
        }
        false
    }

    /// An object the Contents tab reads: the first collection the engine finds among the
    /// instances of the histogram's first classes (the fixture's maps and lists).
    fn collection(m: &Entity<MainView>, cx: &App) -> Option<u32> {
        let heap = m.read(cx).heap(cx);
        let v = heap.session.index().ok()?;
        let h = m.read(cx).hist_table(cx)?;
        let src = h.read(cx).model.source().clone();
        for row in 0..32 {
            let class = src.class_at(row)?;
            let ids = verne_engine::instances_of(&v, class, heap.has_full());
            if let Some(&id) = ids.first()
                && crate::contents::Contents::open(heap.clone(), id).is_some()
            {
                return Some(id);
            }
        }
        None
    }

    fn rs_next_view(&mut self, cx: &mut App) {
        if let Some(t) = self.rs.table.take() {
            t.set_probe(self.rs.prev_probe.take(), cx);
        }
        self.rs.filled_at = None;
        self.rs.view += 1;
        self.rs_step(0);
        self.phase_start = Instant::now();
    }

    /// The row actions from the histogram's first row: list instances, show in the dominator
    /// tree, the copies; then the go-to box.
    #[allow(clippy::too_many_lines)] // one scripted step per arm
    pub(super) fn row_actions(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let hist: Option<Rc<dyn AnyTable>> = m.read(cx).table_of(ViewKind::Histogram, cx);
        let Some(h) = hist else {
            self.check("row_actions", false, "no histogram".into());
            self.next(Phase::Leaks);
            return;
        };
        match self.rs.step {
            0 => {
                m.update(cx, |v, cx| v.set_tab(ViewKind::Histogram, window, cx));
                // Remote rows know the row's object once its page arrived.
                if h.target(0, cx).is_none() {
                    if self.timed_out("row_actions_first_row_loads") {
                        self.next(Phase::Leaks);
                    }
                    return;
                }
                h.act(ObjectAction::ListInstances, 0, cx);
                self.rs_step(1);
            }
            1..=3 | 5 if self.rs_frames() < 2 => {}
            1 => {
                let class = h.target(0, cx).and_then(|t| t.class);
                let mv = m.read(cx);
                let tab = mv
                    .active
                    .and_then(|i| mv.tabs.get(i))
                    .map(|t| (t.kind, t.arg));
                self.check(
                    "row_action_list_instances_opens_a_tab_for_the_class",
                    class.is_some() && tab == class.map(|c| (ViewKind::Instances, Arg::Class(c))),
                    format!("{tab:?}"),
                );
                self.rs.copied_before = Self::copied_len(cx);
                h.act(ObjectAction::CopyClassName, 0, cx);
                h.act(ObjectAction::CopyAddress, 0, cx);
                // Back returns to the histogram.
                m.update(cx, |v, cx| v.back(window, cx));
                self.rs_step(2);
            }
            2 => {
                let copied = Self::copied_len(cx) - self.rs.copied_before;
                self.check("row_action_copies", copied == 2, format!("{copied} copies"));
                let kind = m.read(cx).active_kind();
                self.check(
                    "back_returns_to_the_previous_tab",
                    kind == Some(ViewKind::Histogram),
                    format!("{kind:?}"),
                );
                m.update(cx, |v, cx| v.forward(window, cx));
                self.rs_step(3);
            }
            3 => {
                let kind = m.read(cx).active_kind();
                self.check(
                    "forward_goes_to_the_next_tab",
                    kind == Some(ViewKind::Instances),
                    format!("{kind:?}"),
                );
                // Closing it: the tab goes, another is active.
                let before = m.read(cx).tabs.len();
                m.update(cx, |v, cx| {
                    if let Some(a) = v.active {
                        v.close_tab(a, window, cx);
                    }
                });
                let after = m.read(cx).tabs.len();
                self.check(
                    "closing_a_tab",
                    after + 1 == before,
                    format!("{before} then {after}"),
                );
                // The go-to box: a part of the first class's name.
                let heap = m.read(cx).heap(cx);
                let name = h
                    .target(0, cx)
                    .and_then(|t| t.class)
                    .map_or_else(String::new, |c| heap.class_name(c));
                let simple = &name[crate::ui::style::package_len(&name)..];
                let part: String = simple.chars().take(6).collect();
                self.rs.goto_text.clone_from(&part);
                m.update(cx, |v, cx| v.search(part, cx));
                self.rs_step(4);
            }
            4 => {
                if m.read(cx).goto_pending > 0 {
                    let _ = self.timed_out("go_to_finds_classes");
                    return;
                }
                let mv = m.read(cx);
                let part = self.rs.goto_text.to_ascii_lowercase();
                let classes: Vec<&GoItem> = mv
                    .goto_results
                    .iter()
                    .filter(|g| matches!(g, GoItem::Class { .. }))
                    .collect();
                let all_match = classes.iter().all(|g| match g {
                    GoItem::Class { name, .. } => name.to_ascii_lowercase().contains(&part),
                    GoItem::Object { .. } => true,
                });
                self.check(
                    "go_to_finds_classes_by_a_part_of_the_name",
                    !classes.is_empty() && all_match,
                    format!(
                        "{} matches for a {}-character part",
                        classes.len(),
                        part.len()
                    ),
                );
                let first = mv.goto_results.first().cloned();
                if let Some(g) = first {
                    m.update(cx, |v, cx| v.go(&g, window, cx));
                }
                self.rs_step(5);
            }
            5 => {
                let kind = m.read(cx).active_kind();
                self.check(
                    "go_to_a_class_lists_its_instances",
                    kind == Some(ViewKind::Instances),
                    format!("{kind:?}"),
                );
                // An address: the object of the histogram's first class's first instance.
                let heap = m.read(cx).heap(cx);
                let id = h.target(0, cx).map(|t| t.object);
                let address =
                    id.and_then(|id| heap.with(|q| q.index.address_of(id)).ok().flatten());
                let text = address.map_or_else(String::new, |a| format!("{a:#x}"));
                m.update(cx, |v, cx| v.search(text, cx));
                self.rs.object = id;
                self.rs_step(6);
            }
            _ => {
                if m.read(cx).goto_pending > 0 {
                    let _ = self.timed_out("go_to_an_address");
                    return;
                }
                let found = m.read(cx).goto_results.first().cloned();
                let got = match found {
                    Some(GoItem::Object { id, .. }) => Some(id),
                    _ => None,
                };
                let ok = got.is_some() && got == self.rs.object;
                self.check(
                    "go_to_an_address_finds_the_object",
                    ok,
                    format!("object {got:?}, want {:?}", self.rs.object),
                );
                m.update(cx, |v, cx| v.search(String::new(), cx));
                self.rs = State::default();
                self.next(Phase::Leaks);
            }
        }
    }

    /// The histogram grouped each way (sorted by shallow bytes, largest first, laid out), then
    /// filtered by a regular expression (every row matches it) and by a bad one (no rows, the
    /// footer says why).
    pub(super) fn hist_groups(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        use crate::ui::vtable::Anchor;
        use verne_engine::HistogramGrouping as G;
        const GROUPS: [G; 4] = [G::Superclass, G::ClassLoader, G::Package, G::Class];
        const REGEX: &str = r"^java\.util\..*Map";
        let Some(hv) = m.read(cx).histogram() else {
            self.check("histogram_groupings", false, "no histogram".into());
            self.next(Phase::RowActions);
            return;
        };
        let pending = m.read(cx).queries_pending(cx) > 0;
        let step = self.rs.step as usize;
        if step == 0 {
            m.update(cx, |v, cx| v.set_tab(ViewKind::Histogram, window, cx));
            // Largest shallow size first (the registry run sorted it by another column).
            hv.update(cx, |v, _| {
                v.query.sort = crate::sources::HistCol::Shallow;
                v.query.descending = true;
            });
        }
        if step > 0 && (pending || self.rs_frames() < 3) {
            let _ = self.timed_out("histogram_groupings");
            return;
        }
        let t = hv.read(cx).table.clone();
        if step > 0 && step <= GROUPS.len() {
            let g = GROUPS[step - 1];
            let src = t.read(cx).model.source().clone();
            let n = t.read(cx).count();
            let sorted = (1..n.min(500))
                .all(|r| src.values(r - 1).map(|v| v.1) >= src.values(r).map(|v| v.1));
            let res = verify(&self.probe_hist.borrow());
            self.check(
                &format!("histogram_grouped_by_{g:?}").to_lowercase(),
                n > 0 && sorted && (res.is_ok() || n == 0),
                format!("{n} rows, {:?}", res.err()),
            );
        }
        match step {
            s if s < GROUPS.len() => {
                let g = GROUPS[s];
                hv.update(cx, |v, cx| v.set_grouping(g, cx));
                self.rs_step(self.rs.step + 1);
            }
            s if s == GROUPS.len() => {
                hv.update(cx, |v, cx| {
                    REGEX.clone_into(&mut v.query.filter);
                    v.query.regex = true;
                    v.requery(Anchor::Top, cx);
                });
                self.rs_step(self.rs.step + 1);
            }
            s if s == GROUPS.len() + 1 => {
                let src = t.read(cx).model.source().clone();
                let n = t.read(cx).count();
                let re = verne_engine::Pattern::find(REGEX).ok();
                let all = (0..n).all(|r| {
                    src.name(r)
                        .is_some_and(|s| re.as_ref().is_some_and(|p| p.is_match(&s)))
                });
                self.check(
                    "histogram_regex_filter_keeps_matching_rows",
                    n > 0 && all,
                    format!("{n} rows"),
                );
                hv.update(cx, |v, cx| {
                    "([".clone_into(&mut v.query.filter);
                    v.requery(Anchor::Top, cx);
                });
                self.rs_step(self.rs.step + 1);
            }
            _ => {
                let n = t.read(cx).count();
                let note = t.read(cx).status.clone();
                self.check(
                    "histogram_bad_regex_says_why",
                    n == 0 && note.starts_with("No rows"),
                    format!("{n} rows"),
                );
                hv.update(cx, |v, cx| {
                    v.query.filter.clear();
                    v.query.regex = false;
                    v.requery(Anchor::Top, cx);
                });
                self.rs = State::default();
                self.next(Phase::RowActions);
            }
        }
    }

    fn copied_len(cx: &App) -> usize {
        cx.try_global::<crate::platform::Scripted>()
            .map_or(0, |s| s.copied.borrow().len())
    }
}

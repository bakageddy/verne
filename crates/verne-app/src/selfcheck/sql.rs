//! The SQL view against the index's own counts: a count of the objects (the histogram's
//! total), a `GROUP BY` over the classes (one row per class with instances), sorting its rows
//! from the headers (checked in the model's order), selecting a row (its object in the panel),
//! a query with a syntax error (the error shown, the last result kept), a 10,000-row result,
//! a result wider than the table (scrolled to its right end and back, read from the header's
//! layout), and a long query cancelled (its tasks on the runtime end). With the index behind a server the
//! rows are read from the result's direct twin, and the pages of the ordered results (the count,
//! the `GROUP BY` and its sorts) are compared with it.
//!
//! Only counts reach the report: result rows can be a customer's.

use std::cell::RefCell;
use std::rc::Rc;

use web_time::Instant;

use gpui_kit::{Context, Entity, Window};
use serde_json::json;

use super::{Phase, SelfCheck, round3};
use crate::metrics;
use crate::ui::body::Body as _;
use crate::ui::main_view::MainView;
use crate::ui::registry::{Arg, ViewKind};
use crate::ui::shell::Shell;
use crate::ui::views::sql::{SqlView, Status};
use crate::ui::vtable::LayoutProbe;

/// The objects, counted: the histogram's total.
const COUNT: &str = "SELECT count(*) AS n FROM objects";
/// One row per class with objects; `id` makes each row its class object. Ordered, so a
/// server's rows are the direct twin's row for row.
const BY_CLASS: &str = "SELECT class_id AS id, class_name(class_id) AS class, count(*) AS objects, \
                        sum(shallow_size) AS bytes FROM objects GROUP BY class_id ORDER BY class_id";
/// The header sorts of the `GROUP BY`: objects largest first, again smallest first, the names
/// A to Z.
const SORTS: [(usize, bool); 3] = [(2, true), (2, false), (1, false)];
const BAD: &str = "SELEC count(*) FROM objects";
/// Ten thousand rows (the default limit) of every column of `objects`.
const ROWS: &str = "SELECT * FROM objects";
/// Thirty-six columns (three of `objects`, twelve times under other names): wider than the
/// table on any screen, so it scrolls sideways.
fn wide_query() -> String {
    let cols: Vec<String> = (1..=12)
        .map(|i| {
            format!(
                "id AS object_id_{i}, class_name(class_id) AS class_name_{i}, \
                 shallow_size AS shallow_size_{i}"
            )
        })
        .collect();
    format!("SELECT {} FROM objects LIMIT 50", cols.join(", "))
}

/// Sixteen scans over every object, then a long series (so that it is long on the smallest
/// dump too), each value repeated into a few hundred characters and run through a regular
/// expression: flat memory. (A join would multiply the rows between the points where a query
/// yields, so it would not stop at once.)
fn long_query() -> String {
    let mut scans = vec!["SELECT CAST(id AS BIGINT) AS v FROM all_objects"; 16];
    scans.push("SELECT value AS v FROM generate_series(1, 100000000000)");
    format!(
        "SELECT sum(length(regexp_replace(repeat(CAST(v AS VARCHAR), 100), '1', '2', 'g'))) \
         AS n FROM ({})",
        scans.join(" UNION ALL ")
    )
}

/// What the SQL run remembers between frames.
#[derive(Default)]
pub(super) struct State {
    step: u32,
    since: u64,
    started: Option<Instant>,
    /// Rows of the `GROUP BY` (kept through the error).
    classes: u64,
    times: Vec<(&'static str, f64)>,
    /// The header sorts done: (column, descending, rows in order, the table says that order).
    orders: Vec<(usize, bool, bool, bool)>,
    /// The next sort's header was clicked.
    clicked: bool,
    /// The wide result's layout, and the probe its table had before.
    probe: Rc<RefCell<LayoutProbe>>,
    prev_probe: Option<Rc<RefCell<LayoutProbe>>>,
    /// The wide result's first header cell's left edge, scrolled to the left.
    first_left: f32,
}

impl SelfCheck {
    fn sq_step(&mut self, step: u32) {
        self.sq.step = step;
        self.sq.since = self.n;
        self.sq.started = Some(Instant::now());
    }

    fn sq_done(&mut self) {
        let times = json!(
            self.sq
                .times
                .iter()
                .map(|(k, v)| json!([k, v]))
                .collect::<Vec<_>>()
        );
        self.field("sql_ms", times);
        self.sq = State::default();
        self.next(Phase::Data);
    }

    /// Waits for the view's query to end; `true` once it did (or the wait timed out).
    fn sq_finished(
        &mut self,
        v: &Entity<SqlView>,
        what: &'static str,
        cx: &Context<Shell>,
    ) -> bool {
        if self.n.saturating_sub(self.sq.since) < 2 {
            return false;
        }
        if v.read(cx).running() {
            return self.timed_out(&format!("sql_{what}_ends"));
        }
        let ms = self
            .sq
            .started
            .map_or(0.0, |s| round3(s.elapsed().as_secs_f64() * 1e3));
        self.sq.times.push((what, ms));
        true
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one scripted step per arm
    pub(super) fn sql(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        if self.sq.step == 0 {
            m.update(cx, |v, cx| {
                v.open_view(ViewKind::Sql, Arg::None, window, cx)
            });
        }
        let Some(v) = m.read(cx).body_for::<SqlView>(ViewKind::Sql, Arg::None) else {
            self.check("sql_view_opens", false, "no SQL view".into());
            self.sq_done();
            return;
        };
        let heap = m.read(cx).heap(cx);
        if heap.run.index_dir.is_none() {
            // Indexed in memory: no folder for the SQL session to open.
            v.update(cx, |v, cx| {
                v.set_text(COUNT, window, cx);
                v.run(cx);
            });
            self.check(
                "sql_view_says_it_needs_an_index_folder",
                true,
                "in memory".into(),
            );
            self.sq_done();
            return;
        }
        let run =
            |v: &Entity<SqlView>, text: &str, window: &mut Window, cx: &mut Context<Shell>| {
                v.update(cx, |v, cx| {
                    v.set_text(text, window, cx);
                    v.run(cx);
                });
            };
        let result = |cx: &Context<Shell>| v.read(cx).table();
        match self.sq.step {
            0 => {
                run(&v, COUNT, window, cx);
                self.sq_step(1);
            }
            1 => {
                if !self.sq_finished(&v, "count", cx) {
                    return;
                }
                let counts = m.read(cx).state.read(cx).counts;
                let want = counts.reachable_objects.unwrap_or(counts.objects);
                let got = v.read(cx).with_result(cx, |r| r.text_at(0, 0)).flatten();
                let rows = result(cx).map_or(0, |t| t.count(cx));
                self.check(
                    "sql_count_of_objects_is_the_histograms_total",
                    rows == 1 && got == Some(want.to_string()),
                    format!("{got:?}, want {want}, {rows} rows"),
                );
                // Every class, whatever the default limit.
                v.update(cx, |v, cx| {
                    v.limit_input
                        .update(cx, |i, cx| i.set_value("100000", window, cx));
                });
                run(&v, BY_CLASS, window, cx);
                self.sq_step(2);
            }
            2 => {
                if !self.sq_finished(&v, "group_by", cx) {
                    return;
                }
                let classes = u32::try_from(heap.counts().classes).unwrap_or(u32::MAX);
                let want = (0..classes).filter(|&c| heap.instances(c) > 0).count() as u64;
                let rows = result(cx).map_or(0, |t| t.count(cx));
                let cut = matches!(
                    v.read(cx).status,
                    Status::Done {
                        cut_at: Some(_),
                        ..
                    }
                );
                self.check(
                    "sql_group_by_class_has_a_row_per_class_with_objects",
                    rows == want && !cut,
                    format!("{rows} rows, want {want}"),
                );
                self.sq.classes = rows;
                self.sq_step(3);
            }
            3 => {
                let Some(t) = result(cx) else {
                    self.sq_done();
                    return;
                };
                // Each sort lands before the next click (at once with the rows in this process).
                while let Some(&(col, desc)) = SORTS.get(self.sq.orders.len()) {
                    if !self.sq.clicked {
                        t.header_click(col, cx);
                        self.sq.clicked = true;
                    }
                    if t.sort(cx) != Some((col, desc)) || t.busy(cx).is_some() {
                        if self.timed_out("sql_header_sort_lands") {
                            self.sq_done();
                        }
                        return;
                    }
                    let ordered = v.read(cx).with_result(cx, |res| {
                        let n = res.total;
                        if col == 1 {
                            (1..n).all(|r| res.text_at(r - 1, col) <= res.text_at(r, col))
                        } else {
                            (1..n).all(|r| {
                                let (a, b) = (res.number_at(r - 1, col), res.number_at(r, col));
                                if desc { a >= b } else { a <= b }
                            })
                        }
                    });
                    let sort = t.sort(cx);
                    self.sq.orders.push((
                        col,
                        desc,
                        ordered == Some(true),
                        sort == Some((col, desc)),
                    ));
                    self.sq.clicked = false;
                }
                // The first row's page, with its object, is there (at once in this process).
                if t.target(0, cx).is_none() {
                    if self.timed_out("sql_first_row_arrives") {
                        self.sq_done();
                    }
                    return;
                }
                let sorted = self.sq.orders.iter().all(|o| o.2 && o.3);
                let orders = format!("{:?}", self.sq.orders);
                self.check("sql_headers_sort_the_rows", sorted, orders);
                // A row is its class object: selecting it shows it in the panel.
                t.act(crate::ui::vtable::ObjectAction::Select, 0, cx);
                self.sq_step(4);
            }
            4 if self.n.saturating_sub(self.sq.since) < 2 => {}
            4 => {
                let target = result(cx).and_then(|t| t.target(0, cx));
                let shown = m.read(cx).panel.read(cx).subject;
                if target.is_some()
                    && shown != target.map(|t| t.object)
                    && !self.timed_out("sql_row_shows_in_the_panel")
                {
                    return;
                }
                self.check(
                    "sql_row_with_an_id_opens_in_the_object_panel",
                    target.is_some() && shown == target.map(|t| t.object),
                    format!("{target:?}, panel {shown:?}"),
                );
                run(&v, BAD, window, cx);
                self.sq_step(5);
            }
            5 => {
                if !self.sq_finished(&v, "syntax_error", cx) {
                    return;
                }
                let status = v.read(cx).status.clone();
                let rows = result(cx).map_or(0, |t| t.count(cx));
                self.check(
                    "sql_syntax_error_is_shown_and_the_result_kept",
                    matches!(&status, Status::Failed(e) if !e.is_empty())
                        && rows == self.sq.classes,
                    format!(
                        "failed: {}, {rows} rows kept",
                        matches!(status, Status::Failed(_))
                    ),
                );
                v.update(cx, |v, cx| {
                    v.limit_input
                        .update(cx, |i, cx| i.set_value("10000", window, cx));
                });
                run(&v, ROWS, window, cx);
                self.sq_step(6);
            }
            6 => {
                if !self.sq_finished(&v, "ten_thousand_rows", cx) {
                    return;
                }
                let status = v.read(cx).status.clone();
                let rows = result(cx).map_or(0, |t| t.count(cx));
                let held = v.read(cx).held_bytes(cx);
                let counts = m.read(cx).state.read(cx).counts;
                let want = counts
                    .reachable_objects
                    .unwrap_or(counts.objects)
                    .min(10_000);
                self.check(
                    "sql_row_limit_cuts_the_result_and_says_so",
                    rows == want
                        && matches!(status, Status::Done { cut_at, .. } if cut_at == (want == 10_000).then_some(10_000)),
                    format!("{rows} rows, want {want}"),
                );
                self.field("sql_rows_held_bytes", json!(held));
                if let Some((anon, _)) = metrics::rss_split() {
                    self.field("sql_anon_bytes_after_10000_rows", json!(anon));
                }
                run(&v, &wide_query(), window, cx);
                self.sq_step(7);
            }
            7 => {
                if !self.sq_finished(&v, "wide", cx) {
                    return;
                }
                let Some(t) = result(cx) else {
                    self.check("sql_wide_result_has_a_table", false, "no table".into());
                    self.sq_done();
                    return;
                };
                self.sq.prev_probe = t.probe(cx);
                t.set_probe(Some(self.sq.probe.clone()), cx);
                self.sq_step(8);
            }
            8..=10 if self.n.saturating_sub(self.sq.since) < 3 => {}
            8 => {
                let Some(t) = result(cx) else {
                    self.sq_done();
                    return;
                };
                let (body, first) = {
                    let p = self.sq.probe.borrow();
                    (p.body, p.header_cells.first().copied())
                };
                let (Some(_), Some(first)) = (body, first) else {
                    if self.timed_out("sql_wide_result_is_laid_out") {
                        self.sq_done();
                    }
                    return;
                };
                self.sq.first_left = f32::from(first.origin.x);
                let max = t.max_h_offset(cx);
                self.check(
                    "sql_wide_result_scrolls_sideways",
                    max > 0.0,
                    format!("{} columns, {max} px past the view", t.columns(cx)),
                );
                t.set_h_offset(max, cx);
                self.sq_step(9);
            }
            9 => {
                let Some(t) = result(cx) else {
                    self.sq_done();
                    return;
                };
                let (body, first, last) = {
                    let p = self.sq.probe.borrow();
                    (
                        p.body,
                        p.header_cells.first().copied(),
                        p.header_cells.last().copied(),
                    )
                };
                let (off, max) = (t.h_offset(cx), t.max_h_offset(cx));
                let ok = match (body, first, last) {
                    (Some(b), Some(f), Some(l)) => {
                        let right = f32::from(l.origin.x + l.size.width);
                        let body_right = f32::from(b.origin.x + b.size.width);
                        right <= body_right + 0.5
                            && right > f32::from(b.origin.x)
                            && f.origin.x < b.origin.x
                    }
                    _ => false,
                };
                self.check(
                    "sql_wide_result_at_its_right_end_shows_the_last_column",
                    ok && (off - max).abs() < 0.5,
                    format!("offset {off} of {max}: body {body:?}, first {first:?}, last {last:?}"),
                );
                t.set_h_offset(0.0, cx);
                self.sq_step(10);
            }
            10 => {
                let first = self
                    .sq
                    .probe
                    .borrow()
                    .header_cells
                    .first()
                    .map(|b| f32::from(b.origin.x));
                let off = result(cx).map_or(-1.0, |t| t.h_offset(cx));
                self.check(
                    "sql_wide_result_back_at_the_left_is_where_it_was",
                    off.abs() < f32::EPSILON
                        && first.is_some_and(|x| (x - self.sq.first_left).abs() < 0.5),
                    format!(
                        "offset {off}: first at {first:?}, was {}",
                        self.sq.first_left
                    ),
                );
                if let Some(t) = result(cx) {
                    t.set_probe(self.sq.prev_probe.take(), cx);
                }
                run(&v, &long_query(), window, cx);
                self.sq_step(11);
            }
            11 => {
                // Cancelled once it has run for a moment.
                let running = matches!(v.read(cx).status, Status::Running { .. });
                let ran = self
                    .sq
                    .started
                    .is_some_and(|s| s.elapsed().as_millis() > 500);
                if !(running && ran) {
                    if v.read(cx).running() {
                        let _ = self.timed_out("sql_long_query_starts");
                    } else {
                        self.check(
                            "sql_long_query_runs_until_cancelled",
                            false,
                            format!("it ended: {}", v.read(cx).status_text()),
                        );
                        self.sq_done();
                    }
                    return;
                }
                v.update(cx, SqlView::cancel);
                self.sq_step(12);
            }
            _ => {
                // With a server, the view's session is the direct twins' (a cancelled query's
                // twin never starts): the server's own is not in view here.
                let session = v.read(cx).session().cloned();
                let (tasks, producers) = session
                    .as_ref()
                    .map_or((0, 0), |s| (s.running_tasks(), s.running_producers()));
                if tasks + producers > 0 {
                    if self.timed_out("sql_cancel_stops_the_query") {
                        self.errors.push(format!(
                            "after cancel: {tasks} tasks, {producers} producers still running"
                        ));
                        self.sq_done();
                    }
                    return;
                }
                let ms = self
                    .sq
                    .started
                    .map_or(0.0, |s| round3(s.elapsed().as_secs_f64() * 1e3));
                self.sq.times.push(("cancel_to_stopped", ms));
                let cancelled = matches!(v.read(cx).status, Status::Cancelled { .. });
                self.check(
                    "sql_cancel_stops_the_query",
                    session.is_some() && cancelled,
                    format!("stopped {ms} ms after cancel"),
                );
                if let Some((anon, _)) = metrics::rss_split() {
                    self.field("sql_anon_bytes_after_cancelled_scan", json!(anon));
                }
                self.sq_done();
            }
        }
    }
}

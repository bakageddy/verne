//! `verne-app --selfcheck <dump>`: drives the real app for a few seconds without anyone
//! watching. It opens the dump from the start screen, waits for the index, scrolls, sorts,
//! filters, resizes and copies from the histogram, switches the theme, expands the largest
//! dominator a few levels, and checks every frame that the rows laid out are the right ones at
//! the right pixels (from the rows' own layout bounds, as the spike's bench did).
//! `--selfcheck-views` drives the object views instead ([`views`]). Either prints one JSON
//! object and exits 0 when every check passed, 1 when one failed.

mod views;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::{
    App, Context, Entity, Keystroke, MouseMoveEvent, PlatformInput, Point, ScrollDelta,
    ScrollEvent, TouchPhase, Window, point, px,
};
use serde_json::{Map, Value, json};

use crate::adapter::{DOM_ROOT, DomNode};
use crate::metrics::{self, quantile};
use crate::out;
use crate::scroll::{Scroll, f64_of};
use crate::ui::main_view::{
    DomTable, HistTable, MainView, TAB_DOMINATORS, TAB_HISTOGRAM, TAB_INSTANCES, TAB_LEAKS,
};
use crate::ui::paged::RowSource as _;
use crate::ui::shell::{Screen, Shell};
use crate::ui::vtable::{Anchor, LayoutProbe, ROW_H, TableModel as _};

/// What a self-check run drives (each stays under the time limit on a large dump).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The start screen, the histogram and the dominator tree (scrolling, input, sorting,
    /// filtering, the theme), and the leak report.
    Tables,
    /// The object views: instances, the object panel, the path to GC roots, dominator tree
    /// navigation, the history and the threads.
    Views,
}

/// Exit status of the process, set by [`SelfCheck::finish`].
pub(crate) static EXIT_CODE: AtomicI32 = AtomicI32::new(0);
/// The whole run stops here, finished or not.
pub(crate) const HARD_LIMIT: Duration = Duration::from_secs(19);
/// Levels of the largest dominator expanded.
const EXPAND_LEVELS: usize = 4;
/// Longest a phase may wait for data before it fails.
const PHASE_TIMEOUT: Duration = Duration::from_secs(6);
/// A class-name part every JVM heap has.
const FILTER: &str = "java.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Indexing,
    Settle,
    HistSweep,
    HistPaging,
    HistInput,
    HistSort,
    HistFilter,
    HistUi,
    HistSortAll,
    Theme,
    DomLoad,
    DomExpand,
    DomSweep,
    DomAnchor,
    Instances,
    Panel,
    Reveal,
    Threads,
    Leaks,
    Done,
}

impl Phase {
    fn group(self) -> &'static str {
        match self {
            Self::Open | Self::Indexing => "indexing",
            Self::Settle => "idle",
            Self::HistSweep | Self::HistPaging | Self::HistInput | Self::DomSweep => "scrolling",
            _ => "other",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    phase: Phase,
    group: &'static str,
    interval: f64,
    /// The frame's CPU time less the self-check's own script and checks (which run inside
    /// the frame: some walk millions of objects).
    cpu: f64,
    /// Time the self-check's script took inside the frame.
    script: f64,
    timing: crate::metrics::FrameTiming,
    /// Whether the window had focus when the frame was drawn (GPUI limits unfocused windows).
    active: bool,
}

/// What a checked frame showed.
#[derive(Debug, Clone, Copy)]
struct Vis {
    first: u64,
    last: u64,
    last_full: u64,
    bottom_gap: f64,
}

/// Checks the rows laid out last frame against the scroll position they were built for and the
/// body's laid-out height: the rows must be contiguous, one row height apart, at the right
/// sub-row offset, and exactly fill the body.
fn verify(p: &LayoutProbe) -> Result<Vis, String> {
    let body = p.body.ok_or("no body bounds")?;
    let mut s = Scroll::new(ROW_H, f64::from(body.size.height));
    s.first = p.first;
    s.offset = p.offset;
    let want = s.visible(p.row_count);
    if p.rows.len() as u64 != want.end - want.start {
        return Err(format!("laid out {} rows, expected {want:?}", p.rows.len()));
    }
    let h = f64::from(body.size.height);
    let mut last_full = None;
    let mut prev_y: Option<f64> = None;
    for (i, (r, b)) in p.rows.iter().enumerate() {
        let expect_row = want.start + i as u64;
        if *r != expect_row {
            return Err(format!(
                "row #{i} is {r}, expected {expect_row} (gap or repeat)"
            ));
        }
        // GPUI snaps origins to whole pixels: a row may sit up to 1 px from its exact
        // fractional position, and consecutive rows must be one row height apart.
        let y = f64::from(b.origin.y - body.origin.y);
        let exp = f64_of(i as u64) * ROW_H - p.offset;
        let bh = f64::from(b.size.height);
        if (y - exp).abs() >= 1.0 || !(ROW_H - 1.01..=ROW_H + 0.01).contains(&bh) {
            return Err(format!(
                "row {r} at y={y:.3} h={bh:.3}, expected y={exp:.3} h={ROW_H}"
            ));
        }
        if let Some(py) = prev_y
            && ((y - py) - ROW_H).abs() > 1.0
        {
            return Err(format!(
                "row {r} is {:.3} px below the previous row",
                y - py
            ));
        }
        prev_y = Some(y);
        if y + ROW_H <= h + 0.01 {
            last_full = Some(*r);
        }
    }
    let (Some(first), Some(last)) = (p.rows.first(), p.rows.last()) else {
        return Err("no rows".into());
    };
    let last_y = f64::from(last.1.origin.y - body.origin.y);
    if last_y >= h + 1.0 {
        return Err("last laid-out row is below the viewport".into());
    }
    Ok(Vis {
        first: first.0,
        last: last.0,
        last_full: last_full.unwrap_or(first.0),
        bottom_gap: h - (last_y + ROW_H),
    })
}

/// One expansion of the dominator walk.
#[derive(Debug, Clone, Copy)]
struct Expansion {
    row: u64,
    node: DomNode,
    depth: u32,
    asked: Instant,
}

pub(crate) struct SelfCheck {
    mode: Mode,
    started: Instant,
    phase: Phase,
    n: u64,
    phase_start: Instant,
    last_group: Option<&'static str>,
    last_phase: Phase,
    samples: Vec<Sample>,
    checks: Vec<(String, bool, String)>,
    errors: Vec<String>,
    error_frames: u64,
    frames_checked: u64,
    probe_hist: Rc<RefCell<LayoutProbe>>,
    probe_dom: Rc<RefCell<LayoutProbe>>,
    probe_inst: Rc<RefCell<LayoutProbe>>,
    probe_leak: Rc<RefCell<LayoutProbe>>,
    vs: views::State,
    /// The instance table drawn last frame.
    drawn_table: Option<gpui_kit::EntityId>,
    /// Milliseconds the script took in the last frame.
    last_script: f64,
    /// Frames the tab in `drawn` has been drawn in a row.
    tab_frames: u64,
    /// Which table was drawn last frame (a tab index).
    drawn: Option<usize>,
    prev_vis: Option<Vis>,
    fields: Map<String, Value>,
    rss_before: Option<u64>,
    rss_index: Option<u64>,
    rss_idle: Option<u64>,
    load_start: Option<[f64; 3]>,
    expansions: Vec<Expansion>,
    expand_ms: Vec<f64>,
    pending: Option<Expansion>,
    saved: (u64, f64, Option<u64>),
    unfiltered: u64,
    anchor_node: Option<(DomNode, u64, DomNode)>,
    power: PowerSeen,
    pub done: bool,
}

/// The power and thermal states GPUI reported during the run (both can limit the frame rate).
#[derive(Debug, Default)]
struct PowerSeen {
    power: Vec<&'static str>,
    thermal: Vec<&'static str>,
}

impl PowerSeen {
    fn note(&mut self, cx: &App) {
        let p = match cx.power_mode() {
            gpui_kit::PowerMode::LowPower => "low_power",
            gpui_kit::PowerMode::Balanced => "balanced",
            gpui_kit::PowerMode::HighPower => "high_power",
            gpui_kit::PowerMode::Unknown => "unknown",
        };
        let t = match cx.thermal_state() {
            gpui_kit::ThermalState::Nominal => "nominal",
            gpui_kit::ThermalState::Fair => "fair",
            gpui_kit::ThermalState::Serious => "serious",
            gpui_kit::ThermalState::Critical => "critical",
        };
        if !self.power.contains(&p) {
            self.power.push(p);
        }
        if !self.thermal.contains(&t) {
            self.thermal.push(t);
        }
    }
}

/// Why frames arrived at the pace they did: GPUI's own limits (unfocused window, thermal
/// pressure; the app turns the power-saver limit off) or the compositor's frame callbacks.
fn pacing(samples: &[Sample], power: &PowerSeen) -> Value {
    let mut all: Vec<f64> = samples.iter().map(|x| x.interval).collect();
    all.sort_by(f64::total_cmp);
    let interval = |active: bool| {
        let mut v: Vec<f64> = samples
            .iter()
            .filter(|s| s.group == "scrolling" && s.active == active)
            .map(|s| s.interval)
            .collect();
        v.sort_by(f64::total_cmp);
        (v.len(), quantile(&v, 0.5))
    };
    let (n_active, active_ms) = interval(true);
    let (n_inactive, inactive_ms) = interval(false);
    let median = quantile(&all, 0.5).unwrap_or(0.0);
    let thermal = power
        .thermal
        .iter()
        .any(|t| matches!(*t, "serious" | "critical"));
    let diagnosis = if median > 200.0 {
        format!(
            "frames arrived every {median:.0} ms (median): the window was probably hidden or the \
             screen locked, so the compositor throttled it; rerun with the window visible"
        )
    } else if let Some(a) = active_ms.filter(|&a| a > 20.0) {
        if thermal {
            format!("focused frames every {a:.1} ms under thermal pressure (GPUI's thermal limit)")
        } else {
            format!(
                "focused frames every {a:.1} ms with no GPUI limit in force: the compositor \
                 delivered fewer frame callbacks"
            )
        }
    } else if n_active == 0 && inactive_ms.is_some_and(|i| i > 20.0) {
        format!(
            "the window never had focus while scrolling: GPUI limits unfocused windows to 30 Hz \
             (inactive_frame_interval), so frames came every {:.1} ms",
            inactive_ms.unwrap_or(0.0)
        )
    } else {
        "frames at the display's rate".to_owned()
    };
    json!({
        "diagnosis": diagnosis,
        "median_interval_ms": round3(median),
        "scrolling_frames_focused": n_active,
        "scrolling_interval_ms_focused_p50": active_ms.map(round3),
        "scrolling_frames_unfocused": n_inactive,
        "scrolling_interval_ms_unfocused_p50": inactive_ms.map(round3),
        "power_modes_seen": power.power,
        "thermal_states_seen": power.thermal,
    })
}

fn view(shell: &Shell) -> Option<Entity<MainView>> {
    match &shell.screen {
        Screen::Ready(v) => Some(v.clone()),
        _ => None,
    }
}

fn wheel(window: &mut Window, cx: &mut App, at: Point<gpui_kit::Pixels>, delta: ScrollDelta) {
    window.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position: at,
            ..Default::default()
        }),
        cx,
    );
    window.dispatch_event(
        PlatformInput::Scroll(ScrollEvent {
            position: at,
            delta,
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        }),
        cx,
    );
}

fn key(window: &mut Window, cx: &mut App, k: &'static str) {
    if let Ok(ks) = Keystroke::parse(k) {
        window.dispatch_keystroke(ks, cx);
    }
}

fn stats(samples: &[Sample], group: Option<&str>, f: fn(&Sample) -> f64) -> Value {
    let mut v: Vec<f64> = samples
        .iter()
        .filter(|s| group.is_none_or(|g| s.group == g))
        .map(f)
        .collect();
    v.sort_by(f64::total_cmp);
    if v.is_empty() {
        return Value::Null;
    }
    let q = |p| quantile(&v, p).unwrap_or(0.0);
    json!({
        "frames": v.len(),
        "p50": round3(q(0.5)),
        "p95": round3(q(0.95)),
        "p99": round3(q(0.99)),
        "max": round3(q(1.0)),
    })
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

impl SelfCheck {
    pub(crate) fn new(mode: Mode, started: Instant, before_main: Option<f64>) -> Self {
        let mut fields = Map::new();
        fields.insert(
            "ms_from_process_start_to_main".into(),
            json!(before_main.map(round3)),
        );
        fields.insert("mode".into(), json!(format!("{mode:?}")));
        Self {
            mode,
            started,
            phase: Phase::Open,
            n: 0,
            phase_start: Instant::now(),
            last_group: None,
            last_phase: Phase::Open,
            samples: Vec::new(),
            checks: Vec::new(),
            errors: Vec::new(),
            error_frames: 0,
            frames_checked: 0,
            probe_hist: Rc::default(),
            probe_dom: Rc::default(),
            probe_inst: Rc::default(),
            probe_leak: Rc::default(),
            vs: views::State::default(),
            tab_frames: 0,
            last_script: 0.0,
            drawn_table: None,
            drawn: None,
            prev_vis: None,
            fields,
            rss_before: None,
            rss_index: None,
            rss_idle: None,
            load_start: metrics::load_average(),
            expansions: Vec::new(),
            expand_ms: Vec::new(),
            pending: None,
            saved: (0, 0.0, None),
            unfiltered: 0,
            anchor_node: None,
            power: PowerSeen::default(),
            done: false,
        }
    }

    fn check(&mut self, name: &str, ok: bool, detail: String) {
        self.checks.push((name.into(), ok, detail));
    }

    fn field(&mut self, name: &str, v: Value) {
        self.fields.insert(name.into(), v);
    }

    fn next(&mut self, p: Phase) {
        // The views run goes from the filled histogram to the object views; the tables run
        // from the dominator tree to the leak report.
        self.phase = match (self.mode, p) {
            (Mode::Views, Phase::HistSweep) => Phase::Instances,
            (Mode::Tables, Phase::Instances) => Phase::Leaks,
            _ => p,
        };
        self.n = 0;
        self.phase_start = Instant::now();
        self.prev_vis = None;
    }

    fn timed_out(&mut self, what: &str) -> bool {
        if self.phase_start.elapsed() > PHASE_TIMEOUT {
            self.check(what, false, format!("not ready after {PHASE_TIMEOUT:?}"));
            return true;
        }
        false
    }

    /// Called at the start of every frame of the shell.
    pub(crate) fn on_frame(
        &mut self,
        shell: &mut Shell,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        if self.done {
            return;
        }
        // 1. The previous frame: its timing and, if it drew a table, its layout.
        shell.clock.borrow_mut().detailed = true;
        if let (Some(ft), Some(group)) = (shell.clock.borrow().last, self.last_group) {
            self.samples.push(Sample {
                phase: self.last_phase,
                group,
                interval: ft.interval,
                cpu: (ft.cpu - self.last_script).max(0.0),
                script: self.last_script,
                timing: ft,
                active: window.is_window_active(),
            });
        }
        self.power.note(cx);
        let main = view(shell);
        let vis = match (&main, self.drawn) {
            (Some(m), Some(tab)) => self.verify_drawn(m, tab, cx),
            _ => None,
        };
        // 2. The script.
        let script_start = Instant::now();
        let t = self.phase_start.elapsed().as_secs_f64();
        let n = self.n;
        self.n += 1;
        if let Some(m) = &main {
            self.attach_probes(m, cx);
        }
        match (self.phase, main) {
            (Phase::Open, _) => self.open(shell, window, cx),
            (Phase::Indexing, main) => self.indexing(shell, main.as_ref(), window, cx),
            (_, None) => {
                self.check(
                    "main_window_shown",
                    false,
                    "the main window went away".into(),
                );
                self.next(Phase::Done);
            }
            (Phase::Settle, Some(m)) => self.settle(&m, n, cx),
            (Phase::HistSweep, Some(m)) => self.hist_sweep(&m, t, vis, cx),
            (Phase::HistPaging, Some(m)) => self.hist_paging(&m, n, vis, cx),
            (Phase::HistInput, Some(m)) => self.hist_input(&m, n, vis, window, cx),
            (Phase::HistSort, Some(m)) => self.hist_sort(&m, n, cx),
            (Phase::HistFilter, Some(m)) => self.hist_filter(&m, n, window, cx),
            (Phase::HistUi, Some(m)) => self.hist_ui(&m, window, cx),
            (Phase::HistSortAll, Some(m)) => self.hist_sort_all(&m, window, cx),
            (Phase::Theme, Some(m)) => self.theme(&m, window, cx),
            (Phase::DomLoad, Some(m)) => self.dom_load(&m, window, cx),
            (Phase::DomExpand, Some(m)) => self.dom_expand(&m, cx),
            (Phase::DomSweep, Some(m)) => self.dom_sweep(&m, t, vis, cx),
            (Phase::DomAnchor, Some(m)) => self.dom_anchor(&m, n, cx),
            (Phase::Instances, Some(m)) => self.instances(&m, window, cx),
            (Phase::Panel, Some(m)) => self.panel(&m, window, cx),
            (Phase::Reveal, Some(m)) => self.reveal(&m, window, cx),
            (Phase::Threads, Some(m)) => self.threads(&m, window, cx),
            (Phase::Leaks, Some(m)) => self.leaks(&m, n, window, cx),
            (Phase::Done, _) => {}
        }
        if self.phase == Phase::Done {
            self.finish(shell, "completed", cx);
            return;
        }
        self.last_script = script_start.elapsed().as_secs_f64() * 1e3;
        self.last_group = Some(self.phase.group());
        self.last_phase = self.phase;
        let drawn = view(shell).map(|m| m.read(cx).tab);
        // A tab whose table was replaced (a new instance list) starts over too.
        let table = view(shell).and_then(|m| m.read(cx).instances.as_ref().map(Entity::entity_id));
        let same_table = table == self.drawn_table;
        self.drawn_table = table;
        self.tab_frames = if drawn == self.drawn && same_table {
            self.tab_frames + 1
        } else {
            0
        };
        self.drawn = drawn;
    }

    fn verify_drawn(&mut self, m: &Entity<MainView>, tab: usize, cx: &App) -> Option<Vis> {
        let mv = m.read(cx);
        let res = match tab {
            TAB_HISTOGRAM if mv.tab == tab => verify(&self.probe_hist.borrow()),
            TAB_DOMINATORS if mv.tab == tab => verify(&self.probe_dom.borrow()),
            TAB_INSTANCES if mv.tab == tab && mv.instances.is_some() => {
                verify(&self.probe_inst.borrow())
            }
            TAB_LEAKS if mv.tab == tab && matches!(mv.leak, Some(Ok(_))) => {
                verify(&self.probe_leak.borrow())
            }
            _ => return None,
        };
        self.frames_checked += 1;
        match res {
            Ok(v) => Some(v),
            // The first frames of a tab lay out before its height is known.
            Err(_) if self.n < 3 && matches!(self.phase, Phase::Settle | Phase::DomLoad) => None,
            // A tab's first frames, before its body height is known.
            Err(_) if self.tab_frames < 3 => None,
            Err(e) => {
                self.error_frames += 1;
                if self.errors.len() < 20 {
                    self.errors
                        .push(format!("{:?} frame {}: {e}", self.phase, self.n));
                }
                None
            }
        }
    }

    fn indexing(
        &mut self,
        shell: &mut Shell,
        main: Option<&Entity<MainView>>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        if self.rss_before.is_none() {
            self.rss_before = metrics::rss_bytes();
        }
        let Some(m) = main else {
            if matches!(shell.screen, Screen::Start { .. }) && self.n > 2 {
                self.check("index_built", false, "indexing failed".into());
                self.next(Phase::Done);
            }
            return;
        };
        self.rss_index = metrics::rss_bytes();
        let ready = shell.index_ready.unwrap_or_default();
        self.field("index_ready_ms", json!(round3(ready.as_secs_f64() * 1e3)));
        self.check("index_built", true, String::new());
        let (ph, pd) = (self.probe_hist.clone(), self.probe_dom.clone());
        m.update(cx, |v, cx| {
            v.hist.update(cx, |t, _| t.probe = Some(ph));
            v.dom.update(cx, |t, _| t.probe = Some(pd));
            v.set_tab(TAB_HISTOGRAM, window, cx);
        });
        self.next(Phase::Settle);
    }

    fn settle(&mut self, m: &Entity<MainView>, n: u64, cx: &mut Context<Shell>) {
        let mv = m.read(cx);
        let filled = {
            let p = self.probe_hist.borrow();
            p.placeholders == 0 && !p.rows.is_empty()
        };
        let retained = mv.histogram_has_retained(cx) && mv.queries_pending == 0;
        if !(filled && retained && n >= 10) {
            if self.timed_out("histogram_filled_with_retained_sizes") {
                self.next(Phase::HistSweep);
            }
            return;
        }
        self.field(
            "histogram_retained_column_s",
            json!(mv.retained_seconds.map(round3)),
        );
        self.field("histogram_classes_shown", json!(mv.hist.read(cx).count()));
        self.check("histogram_filled_with_retained_sizes", true, String::new());
        self.rss_idle = metrics::rss_bytes();
        self.next(Phase::HistSweep);
    }

    fn hist(m: &Entity<MainView>, cx: &App) -> Entity<HistTable> {
        m.read(cx).hist.clone()
    }

    fn dom(m: &Entity<MainView>, cx: &App) -> Entity<DomTable> {
        m.read(cx).dom.clone()
    }

    fn hist_sweep(
        &mut self,
        m: &Entity<MainView>,
        t: f64,
        vis: Option<Vis>,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        if let (Some(v), Some(p)) = (vis, self.prev_vis)
            && v.first < p.first
        {
            self.errors
                .push(format!("histogram sweep went backwards at {}", v.first));
        }
        self.prev_vis = vis.or(self.prev_vis);
        if t < 1.0 {
            h.update(cx, |tb, cx| {
                tb.set_fraction(t);
                cx.notify();
            });
        } else if self.n < 1000 && t < 1.2 {
            h.update(cx, |tb, cx| {
                tb.set_fraction(1.0);
                cx.notify();
            });
        } else {
            let count = h.read(cx).count();
            let v = vis.unwrap_or(Vis {
                first: 0,
                last: 0,
                last_full: 0,
                bottom_gap: -1.0,
            });
            self.check(
                "histogram_sweep_reaches_last_row",
                v.last + 1 == count && v.last_full + 1 == count,
                format!("last visible {} fully {} of {count}", v.last, v.last_full),
            );
            self.check(
                "histogram_last_row_flush_with_bottom",
                v.bottom_gap.abs() < 0.01 || count <= h.read(cx).scroll.full_rows(),
                format!("gap {:.4} px", v.bottom_gap),
            );
            self.next(Phase::HistPaging);
        }
    }

    fn hist_paging(
        &mut self,
        m: &Entity<MainView>,
        n: u64,
        vis: Option<Vis>,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        let (count, full) = {
            let t = h.read(cx);
            (t.count(), t.scroll.full_rows())
        };
        if n >= 2
            && let (Some(v), Some(p)) = (vis, self.prev_vis)
        {
            let clamped = v.last + 1 == count && v.first <= p.last_full + 1;
            if v.first != p.last_full + 1 && !clamped {
                self.errors.push(format!(
                    "histogram paging: previous last full row {} then first {}",
                    p.last_full, v.first
                ));
            }
        }
        if n >= 1 {
            self.prev_vis = vis;
        }
        if n < 12 {
            h.update(cx, |tb, cx| {
                tb.scroll_to_row(n * full);
                cx.notify();
            });
        } else {
            self.check(
                "histogram_paging_contiguous",
                true,
                format!("{n} pages of {full}"),
            );
            self.next(Phase::HistInput);
        }
    }

    #[allow(clippy::too_many_lines)] // one scripted step per frame
    fn hist_input(
        &mut self,
        m: &Entity<MainView>,
        n: u64,
        vis: Option<Vis>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let h = Self::hist(m, cx);
        let (count, first, offset, sel, full) = {
            let t = h.read(cx);
            (
                t.count(),
                t.scroll.first,
                t.scroll.offset,
                t.selected,
                t.scroll.full_rows(),
            )
        };
        let center = self
            .probe_hist
            .borrow()
            .body
            .map_or(point(px(300.), px(300.)), |b| b.center());
        let moved = |saved: (u64, f64, Option<u64>)| {
            (f64_of(first) - f64_of(saved.0)) * ROW_H + (offset - saved.1)
        };
        let lh = f64::from(window.line_height());
        match n {
            0 => {
                h.read(cx).focus.clone().focus(window, cx);
                h.update(cx, |t, cx| {
                    t.scroll_to_row(count / 2);
                    cx.notify();
                });
            }
            1 => {
                self.saved = (first, offset, sel);
                wheel(
                    window,
                    cx,
                    center,
                    ScrollDelta::Pixels(point(px(0.), px(-1.))),
                );
            }
            2 => {
                let d = moved(self.saved);
                let ok = (d - 1.0).abs() < 0.01 || count <= full;
                self.check("wheel_1px_moves_1px", ok, format!("moved {d:.3} px"));
                self.saved = (first, offset, sel);
                wheel(window, cx, center, ScrollDelta::Lines(point(0., -3.)));
            }
            3 => {
                let d = moved(self.saved);
                let ok = (d - 3.0 * lh).abs() < 0.01 || count <= full;
                self.check("wheel_3_lines", ok, format!("moved {d:.3} px, line {lh}"));
                key(window, cx, "end");
            }
            4 => {
                // Events dispatched in a frame's script are drawn in that frame, so `vis` is
                // the layout after the key.
                let last_full = vis.map(|v| v.last_full);
                self.check(
                    "key_end_selects_and_shows_last_row",
                    sel.is_some_and(|s| s + 1 == count) && last_full == Some(count - 1),
                    format!("selected {sel:?}, last full row {last_full:?} of {count}"),
                );
                key(window, cx, "home");
            }
            5 => {
                self.check(
                    "key_home",
                    sel == Some(0) && first == 0 && offset == 0.0,
                    format!("selected {sel:?} first {first} offset {offset}"),
                );
                key(window, cx, "down");
            }
            6 => {
                self.check(
                    "key_down",
                    sel == Some(1.min(count.saturating_sub(1))),
                    format!("{sel:?}"),
                );
                key(window, cx, "pagedown");
            }
            7 => {
                let want = (1 + full).min(count.saturating_sub(1));
                self.check(
                    "key_pagedown",
                    sel == Some(want),
                    format!("{sel:?}, want {want}"),
                );
                self.next(Phase::HistSort);
            }
            _ => {}
        }
    }

    fn hist_sort(&mut self, m: &Entity<MainView>, n: u64, cx: &mut Context<Shell>) {
        let hist = Self::hist(m, cx);
        let pending = m.read(cx).queries_pending;
        match n {
            0 => hist.update(cx, |tb, cx| tb.header_click(1, cx)), // Objects, descending
            _ if pending > 0 || n < 3 => {
                let _ = self.timed_out("histogram_sort");
            }
            _ => {
                let tb = hist.read(cx);
                let src = tb.model.source();
                let count = src.row_count();
                let desc = tb.sort == Some((1, true));
                let mut sorted = true;
                let mut prev = None;
                for r in 0..count {
                    let v = src.values(r).map(|v| v.0);
                    if let (Some(p), Some(v)) = (prev, v) {
                        sorted &= if desc { p >= v } else { p <= v };
                    }
                    prev = v;
                }
                let name = if desc {
                    "histogram_sort_objects_descending"
                } else {
                    "histogram_sort_objects_ascending"
                };
                self.check(name, sorted, format!("{count} rows, sort {:?}", tb.sort));
                if desc {
                    hist.update(cx, |tb, cx| tb.header_click(1, cx));
                    self.n = 1;
                } else {
                    self.unfiltered = count;
                    self.next(Phase::HistFilter);
                }
            }
        }
    }

    fn hist_filter(
        &mut self,
        m: &Entity<MainView>,
        n: u64,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let set = |m: &Entity<MainView>,
                   text: &'static str,
                   window: &mut Window,
                   cx: &mut Context<Shell>| {
            m.update(cx, |v, cx| {
                v.filter.update(cx, |s, cx| s.set_value(text, window, cx));
                text.clone_into(&mut v.query.filter);
                v.requery(Anchor::Top, cx);
            });
        };
        let pending = m.read(cx).queries_pending;
        let filtered = m.read(cx).query.filter == FILTER;
        match n {
            0 => set(m, FILTER, window, cx),
            _ if pending > 0 || n < 3 => {
                let _ = self.timed_out("histogram_filter");
            }
            _ if filtered => {
                let h = Self::hist(m, cx);
                let t = h.read(cx);
                let src = t.model.source();
                let count = src.row_count();
                let all_match = (0..count).all(|r| {
                    src.name(r).is_some_and(|s| {
                        s.as_bytes()
                            .windows(FILTER.len())
                            .any(|w| w.eq_ignore_ascii_case(FILTER.as_bytes()))
                    })
                });
                self.check(
                    "histogram_filter_keeps_matching_classes",
                    all_match && count > 0 && count < self.unfiltered,
                    format!("{count} of {} classes", self.unfiltered),
                );
                set(m, "", window, cx);
                self.n = 1;
            }
            _ => {
                let count = Self::hist(m, cx).read(cx).count();
                self.check(
                    "histogram_filter_cleared",
                    count == self.unfiltered,
                    format!("{count} of {}", self.unfiltered),
                );
                self.next(Phase::HistUi);
            }
        }
    }

    fn dom_load(&mut self, m: &Entity<MainView>, window: &mut Window, cx: &mut Context<Shell>) {
        let d = Self::dom(m, cx);
        let ready = {
            let t = d.read(cx);
            t.model.loaded() && t.model.pending == 0 && !self.probe_dom.borrow().rows.is_empty()
        };
        if !ready {
            if self.timed_out("dominator_top_level_loaded") {
                self.next(Phase::Done);
            }
            return;
        }
        let _ = window;
        let t = d.read(cx);
        let heap = t.model.source().heap.clone();
        let count = t.count();
        let (mut sorted, mut parents, mut sum) = (true, true, 0u64);
        let mut prev = u64::MAX;
        for r in 0..count {
            let Some(row) = t.model.row(r) else { break };
            let ret = heap.retained(row.node);
            sorted &= ret <= prev;
            parents &= row.parent == DOM_ROOT && row.depth == 0;
            prev = ret;
            sum += ret;
        }
        self.field("dominator_top_level", json!(count));
        self.field(
            "dominator_top_level_ready_ms_after_index",
            json!(round3(self.phase_start.elapsed().as_secs_f64() * 1e3)),
        );
        self.check(
            "dominator_top_level_largest_first",
            sorted,
            format!("{count} nodes"),
        );
        self.check("dominator_top_level_under_root", parents, String::new());
        self.check(
            "dominator_top_level_sums_to_reachable_bytes",
            sum == heap.reachable_bytes(),
            format!("{sum} vs {}", heap.reachable_bytes()),
        );
        self.next(Phase::DomExpand);
    }

    /// Children rows of the expanded `e`: checks them against their parent.
    fn check_children(&mut self, d: &Entity<DomTable>, e: Expansion, cx: &App) -> Option<u64> {
        let tb = d.read(cx);
        let heap = tb.model.source().heap.clone();
        let parent_ret = heap.retained(e.node);
        let (mut n, mut sum, mut prev, mut ok) = (0u64, 0u64, u64::MAX, true);
        let mut first_expandable = None;
        let mut k = e.row + 1;
        while let Some(row) = tb.model.row(k) {
            if row.depth <= e.depth {
                break;
            }
            if row.depth == e.depth + 1 {
                let ret = heap.retained(row.node);
                ok &= row.parent == e.node && ret <= parent_ret && ret <= prev;
                prev = ret;
                sum += ret;
                n += 1;
                if first_expandable.is_none() && tb.model.tree_info(k).is_some_and(|i| i.expandable)
                {
                    first_expandable = Some(k);
                }
            }
            k += 1;
        }
        let exact = sum + heap.shallow(e.node) == parent_ret;
        self.check(
            &format!("dominator_level_{}_children_within_parent", e.depth),
            ok && n > 0,
            format!("{n} children"),
        );
        self.check(
            &format!(
                "dominator_level_{}_retained_is_shallow_plus_children",
                e.depth
            ),
            exact,
            format!("{} + {sum} vs {parent_ret}", heap.shallow(e.node)),
        );
        first_expandable
    }

    fn dom_expand(&mut self, m: &Entity<MainView>, cx: &mut Context<Shell>) {
        let d = Self::dom(m, cx);
        if let Some(e) = self.pending {
            let done = {
                let t = d.read(cx);
                t.model.pending == 0 && t.model.row(e.row).is_some_and(|r| r.expanded && !r.loading)
            };
            if !done {
                if self.timed_out("dominator_expand") {
                    self.next(Phase::DomSweep);
                }
                return;
            }
            self.expand_ms
                .push(round3(e.asked.elapsed().as_secs_f64() * 1e3));
            self.pending = None;
            self.expansions.push(e);
            let next = self.check_children(&d, e, cx);
            match next {
                Some(row) if self.expansions.len() < EXPAND_LEVELS => self.ask_expand(&d, row, cx),
                _ => self.next(Phase::DomSweep),
            }
            return;
        }
        self.ask_expand(&d, 0, cx);
    }

    fn ask_expand(&mut self, d: &Entity<DomTable>, row: u64, cx: &mut Context<Shell>) {
        let Some(r) = d.read(cx).model.row(row) else {
            self.next(Phase::DomSweep);
            return;
        };
        let e = Expansion {
            row,
            node: r.node,
            depth: r.depth,
            asked: Instant::now(),
        };
        self.pending = Some(e);
        self.phase_start = Instant::now();
        d.update(cx, |t, cx| {
            t.select(row, cx);
            t.toggle(row, cx);
        });
    }

    fn dom_sweep(
        &mut self,
        m: &Entity<MainView>,
        t: f64,
        vis: Option<Vis>,
        cx: &mut Context<Shell>,
    ) {
        let d = Self::dom(m, cx);
        if let Some(v) = vis {
            let tb = d.read(cx);
            let heap = tb.model.source().heap.clone();
            for r in v.first..=v.last {
                if let Some(row) = tb.model.row(r)
                    && heap.retained(row.node) > heap.retained(row.parent)
                {
                    self.errors
                        .push(format!("dominator row {r} retains more than its parent"));
                }
            }
        }
        if t < 1.0 {
            d.update(cx, |tb, cx| {
                tb.set_fraction(t);
                cx.notify();
            });
        } else if t < 1.2 {
            d.update(cx, |tb, cx| {
                tb.scroll_to_end();
                cx.notify();
            });
        } else {
            let count = d.read(cx).count();
            let v = vis.unwrap_or(Vis {
                first: 0,
                last: 0,
                last_full: 0,
                bottom_gap: -1.0,
            });
            self.check(
                "dominator_sweep_reaches_last_row",
                v.last + 1 == count,
                format!("last {} of {count}", v.last),
            );
            self.next(Phase::DomAnchor);
        }
    }

    /// Collapses everything, scrolls to row 20, then expands a node above the viewport: the
    /// first visible node and the selection must stay put.
    fn dom_anchor(&mut self, m: &Entity<MainView>, n: u64, cx: &mut Context<Shell>) {
        let d = Self::dom(m, cx);
        match n {
            0 => d.update(cx, |t, cx| {
                if t.model.row(0).is_some_and(|r| r.expanded) {
                    t.toggle(0, cx);
                }
                t.scroll_to_row(20);
                t.select(25, cx);
            }),
            1 => {
                let t = d.read(cx);
                let first = t.scroll.first;
                let node = t.model.row(first).map(|r| r.node);
                let sel = t.selected.and_then(|s| t.model.row(s)).map(|r| r.node);
                let target = (0..first).find(|&r| {
                    t.model
                        .tree_info(r)
                        .is_some_and(|i| i.expandable && !i.expanded)
                });
                match (node, sel, target) {
                    (Some(node), Some(sel), Some(target)) if first > 0 => {
                        self.anchor_node = Some((node, target, sel));
                        d.update(cx, |t, cx| t.toggle(target, cx));
                    }
                    _ => {
                        self.check("dominator_anchor_kept", true, "too few rows to test".into());
                        self.next(Phase::Instances);
                    }
                }
            }
            _ => {
                let Some((node, target, sel)) = self.anchor_node else {
                    self.next(Phase::Instances);
                    return;
                };
                let t = d.read(cx);
                let loaded =
                    t.model.pending == 0 && t.model.row(target).is_some_and(|r| !r.loading);
                if !loaded {
                    if self.timed_out("dominator_anchor_kept") {
                        self.next(Phase::Instances);
                    }
                    return;
                }
                let now = t.model.row(t.scroll.first).map(|r| r.node);
                let now_sel = t.selected.and_then(|s| t.model.row(s)).map(|r| r.node);
                self.check(
                    "dominator_anchor_kept_when_expanding_above",
                    now == Some(node) && now_sel == Some(sel) && t.scroll.first > 20,
                    format!("first row now {}", t.scroll.first),
                );
                self.next(Phase::Instances);
            }
        }
    }

    fn by_phase(&self) -> Map<String, Value> {
        let mut m = Map::new();
        for s in &self.samples {
            m.entry(format!("{:?}", s.phase)).or_insert(Value::Null);
        }
        for (k, v) in &mut m {
            let mut xs: Vec<f64> = self
                .samples
                .iter()
                .filter(|s| format!("{:?}", s.phase) == *k)
                .map(|s| s.cpu)
                .collect();
            xs.sort_by(f64::total_cmp);
            *v = json!({"frames": xs.len(), "p50": quantile(&xs, 0.5).map(round3), "p99": quantile(&xs, 0.99).map(round3)});
        }
        m
    }

    /// Shows the leak report tab once the report is built.
    fn leaks(
        &mut self,
        m: &Entity<MainView>,
        n: u64,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let mv = m.read(cx);
        let Some(leak) = &mv.leak else {
            if self.timed_out("leak_report_built") {
                self.next(Phase::Done);
            }
            return;
        };
        let lines = if leak.is_ok() { mv.leak_lines } else { 0 };
        let secs = mv.leak_seconds;
        if n == 0 || mv.tab != TAB_LEAKS {
            m.update(cx, |v, cx| v.set_tab(TAB_LEAKS, window, cx));
            return;
        }
        if n < 5 {
            return; // a few frames of the report on screen, for the timings
        }
        self.field("leak_report_s", json!(secs.map(round3)));
        self.field("leak_report_lines", json!(lines));
        self.check("leak_report_built", lines > 0, format!("{lines} lines"));
        let first = self.probe_leak.borrow().rows.first().map(|r| r.0);
        self.check(
            "leak_report_drawn_as_a_table",
            first.is_some(),
            format!("first row drawn {first:?}"),
        );
        self.next(Phase::Done);
    }

    /// Prints the result and quits.
    pub(crate) fn finish(&mut self, shell: &Shell, status: &str, cx: &mut App) {
        if self.done {
            return;
        }
        self.done = true;
        let clock = shell.clock.borrow();
        let rss_end = metrics::rss_bytes();
        let peak = metrics::peak_rss_bytes();
        let mut tree = Map::new();
        if let Some(m) = view(shell) {
            let mv = m.read(cx);
            let d = mv.dom.read(cx);
            let (nodes, entries) = d.model.stored();
            tree.insert("expanded_nodes_stored".into(), json!(nodes));
            tree.insert("child_list_entries_stored".into(), json!(entries));
            let h = mv.hist.read(cx);
            let st = h.model.stats();
            self.fields.insert(
                "histogram_pages".into(),
                json!({
                    "requested": st.requested,
                    "cancelled": st.cancelled,
                    "stale_dropped": st.stale_dropped,
                    "applied": st.applied,
                    "cached_now": h.model.cached_pages(),
                }),
            );
            self.fields.insert(
                "index_bytes_estimate".into(),
                json!(mv.heap.index_bytes_estimate()),
            );
            let counts = mv.heap.counts();
            self.fields.insert("objects".into(), json!(counts.objects));
            self.fields
                .insert("index_peak_rss_bytes".into(), json!(mv.heap.run.peak_rss));
            if let (Some(end), Some(before), Some(after)) =
                (rss_end, self.rss_before, self.rss_index)
            {
                // What the app holds beyond the index: RSS now minus what indexing added.
                let index = after.saturating_sub(before);
                self.fields.insert(
                    "app_rss_beyond_index_bytes".into(),
                    json!(end.saturating_sub(index)),
                );
            }
        }
        tree.insert("expand_ms".into(), json!(self.expand_ms));
        tree.insert("levels_expanded".into(), json!(self.expansions.len()));
        let all_ok = status == "completed"
            && self.errors.is_empty()
            && self.error_frames == 0
            && self.checks.iter().all(|c| c.1);
        let value = json!({
            "status": status,
            "frame_pacing": pacing(&self.samples, &self.power),
            "all_ok": all_ok,
            "restarted_without_vk_icd_filenames": crate::gpu::is_retry(),
            "ms_spent_before_restart": u64::try_from(crate::gpu::time_before_retry().as_millis()).unwrap_or(u64::MAX),
            "load_average_start": self.load_start,
            "load_average_end": metrics::load_average(),
            "time_to_first_frame_ms": clock.first_paint.map(|d| round3(d.as_secs_f64() * 1e3)),
            "startup_ms_since_main": metrics::marks().into_iter().map(|(k, v)| json!([k, round3(v)])).collect::<Vec<_>>(),
            "run_ms": round3(self.started.elapsed().as_secs_f64() * 1e3),
            "frame_cpu_ms": {
                "all": stats(&self.samples, None, |s| s.cpu),
                "indexing": stats(&self.samples, Some("indexing"), |s| s.cpu),
                "idle": stats(&self.samples, Some("idle"), |s| s.cpu),
                "scrolling": stats(&self.samples, Some("scrolling"), |s| s.cpu),
                "other": stats(&self.samples, Some("other"), |s| s.cpu),
            },
            "frame_cpu_ms_p99_by_phase": self.by_phase(),
            "slow_frames": self.samples.iter().enumerate().filter(|(_, s)| s.cpu > 50.0).take(20).map(|(i, s)| json!({"frame": i, "phase": format!("{:?}", s.phase), "cpu_ms": round3(s.cpu), "selfcheck_script_ms": round3(s.script), "layout_prepaint_ms": round3(s.timing.layout), "ui_thread_on_cpu_ms": s.timing.on_cpu.map(round3), "ui_thread_waiting_for_cpu_ms": s.timing.runqueue.map(round3), "interval_ms": round3(s.interval)})).collect::<Vec<_>>(),
            "frame_interval_ms": {
                "all": stats(&self.samples, None, |s| s.interval),
                "indexing": stats(&self.samples, Some("indexing"), |s| s.interval),
                "scrolling": stats(&self.samples, Some("scrolling"), |s| s.interval),
            },
            "rss_bytes": {
                "before_index": self.rss_before,
                "after_index": self.rss_index,
                "idle": self.rss_idle,
                "end": rss_end,
                "peak": peak,
            },
            "fields": self.fields,
            "dominator_tree": tree,
            "frames_layout_checked": self.frames_checked,
            "frames_with_layout_errors": self.error_frames,
            "checks": self.checks.iter().map(|(n, ok, d)| json!({"check": n, "ok": ok, "detail": d})).collect::<Vec<_>>(),
            "errors": self.errors,
        });
        out::json(&value);
        EXIT_CODE.store(i32::from(!all_ok), Ordering::Release);
        cx.quit();
        exit_soon();
    }
}

/// Exits from a helper thread 2 s from now, in case the event loop does not return after
/// `quit` (the status is [`EXIT_CODE`]).
pub(crate) fn exit_soon() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            std::process::exit(EXIT_CODE.load(Ordering::Acquire));
        });
    });
}

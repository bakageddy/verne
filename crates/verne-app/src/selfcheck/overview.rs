//! The overview: at the graph stage its pie waits as a ring, at the full stage the pie's
//! slices add up to the reachable heap, largest first, one per top dominator of at least 1%
//! of it (at most twelve) and the remainder last; a click on a slice selects its object
//! (then Ctrl+J closes the object panel, a row selected in the histogram leaves it closed,
//! Ctrl+J opens it on that row), a link opens its view, a folded section opens and folds
//! again; and the page lays out (labels inside the chart and apart, the pie inside it, the
//! sections one under the other) in both themes at both stages.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{
    App, Bounds, Context, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, PlatformInput, Window, point, px, size,
};
use verne_engine::DomChildren;

use super::views::click;
use super::{Phase, SelfCheck, TAB_HISTOGRAM, TAB_OVERVIEW, key};
use crate::ui::main_view::MainView;
use crate::ui::registry::ViewKind;
use crate::ui::shell::Shell;
use crate::ui::style::pal;
use crate::ui::views::overview::{LinkTo, MAX_SLICES, MIN_SHARE_PCT, OverviewView, Probe, Section};
use crate::ui::views::pie;

#[derive(Default)]
pub(super) struct State {
    step: u32,
    since: u64,
    /// The chart's bounds at the graph stage (the full stage must draw it in the same place).
    graph_chart: Option<Bounds<Pixels>>,
    /// The object of the slice clicked.
    clicked: Option<u32>,
    /// The object of the histogram row selected while the panel is closed.
    other: Option<u32>,
    /// Where the link clicked was.
    link: Option<Bounds<Pixels>>,
    /// The page was scrolled to bring the link on screen; the link was on screen when pressed.
    scrolled: bool,
    link_seen: bool,
}

fn overlaps(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

fn inside(a: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    let e = px(0.5);
    a.origin.x >= outer.origin.x - e
        && a.origin.y >= outer.origin.y - e
        && a.origin.x + a.size.width <= outer.origin.x + outer.size.width + e
        && a.origin.y + a.size.height <= outer.origin.y + outer.size.height + e
}

/// The page's layout as the probe saw it last frame.
fn layout(pr: &Probe, placeholder: bool) -> Result<String, String> {
    let content = pr.content.ok_or("no content bounds")?;
    let chart = pr.chart.ok_or("no chart drawn")?;
    if pr.placeholder != placeholder {
        return Err(format!(
            "placeholder {} wanted {placeholder}",
            pr.placeholder
        ));
    }
    if !inside(chart, content) {
        return Err(format!("chart {chart:?} outside the page {content:?}"));
    }
    let (cx, cy, r) = (pr.center.0, pr.center.1, pr.radius + pie::LIFT);
    let disc = Bounds {
        origin: point(px(cx - r), px(cy - r)),
        size: size(px(2.0 * r), px(2.0 * r)),
    };
    if !inside(disc, chart) {
        return Err(format!("pie {disc:?} outside the chart {chart:?}"));
    }
    if placeholder && !pr.labels.is_empty() {
        return Err("labels on the placeholder".into());
    }
    for (k, &(s, l)) in pr.labels.iter().enumerate() {
        if !inside(l, chart) {
            return Err(format!("label of slice {s} {l:?} outside the chart"));
        }
        if overlaps(l, disc) {
            return Err(format!("label of slice {s} over the pie"));
        }
        if let Some((t, _)) = pr.labels[k + 1..].iter().find(|(_, m)| overlaps(l, *m)) {
            return Err(format!("labels of slices {s} and {t} overlap"));
        }
    }
    let headers: Vec<Bounds<Pixels>> = pr.sections.iter().filter_map(|s| s[0]).collect();
    if headers.len() != Section::ALL.len() {
        return Err(format!("{} section headers drawn", headers.len()));
    }
    for (k, h) in headers.iter().enumerate() {
        if !inside(*h, content) {
            return Err(format!("header {k} outside the page"));
        }
        if headers[k + 1..].iter().any(|o| overlaps(*h, *o)) {
            return Err(format!("header {k} overlaps another"));
        }
    }
    if pr.links.len() != 11 || pr.links.iter().any(|(_, b)| !inside(*b, content)) {
        return Err(format!("{} links, some outside the page", pr.links.len()));
    }
    Ok(format!(
        "{} labels, pie radius {:.0}, chart {:.0} x {:.0}",
        pr.labels.len(),
        pr.radius,
        f32::from(chart.size.width),
        f32::from(chart.size.height)
    ))
}

/// A point in the middle of slice `i` of the pie (as last painted) and the slice's object:
/// where a click selects it. `None` for a slice without an object (the remainder).
fn slice_click(o: &OverviewView, i: usize) -> Option<(Bounds<Pixels>, u32)> {
    let pr = o.probe.borrow();
    let pie = o.pie()?;
    let id = pie.slices.get(i)?.target?.object;
    let v: Vec<u64> = pie.slices.iter().map(|s| s.retained).collect();
    let (a0, a1) = pie::angles(&v).get(i).copied().unwrap_or_default();
    let at = pie::polar(pr.center, pr.radius * 0.6, f32::midpoint(a0, a1));
    let b = Bounds {
        origin: point(px(at.0), px(at.1)),
        size: size(px(0.), px(0.)),
    };
    Some((b, id))
}

/// The left button down (after the pointer moved there) or up, in the middle of `b`.
fn press(window: &mut Window, cx: &mut App, b: Bounds<Pixels>, down: bool) {
    let at = b.center();
    if down {
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: at,
                ..Default::default()
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
    } else {
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
    }
}

fn other_theme(window: &mut Window, cx: &mut Context<Shell>) {
    let mode = if cx.theme().mode.is_dark() {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    Theme::change(mode, Some(window), cx);
}

fn theme_name(cx: &Context<Shell>) -> &'static str {
    if cx.theme().mode.is_dark() {
        "dark"
    } else {
        "light"
    }
}

impl SelfCheck {
    fn os_step(&mut self, step: u32) {
        self.os.step = step;
        self.os.since = self.n;
    }

    fn os_frames(&self) -> u64 {
        self.n.saturating_sub(self.os.since)
    }

    fn overview_view(m: &Entity<MainView>, cx: &Context<Shell>) -> Option<Entity<OverviewView>> {
        m.read(cx).body_of::<OverviewView>(ViewKind::Overview)
    }

    /// Opens the overview with its probe on.
    fn open_overview(m: &Entity<MainView>, window: &mut Window, cx: &mut Context<Shell>) {
        m.update(cx, |v, cx| v.set_tab(TAB_OVERVIEW, window, cx));
        if let Some(o) = Self::overview_view(m, cx) {
            o.update(cx, |o, cx| {
                o.probe.borrow_mut().on = true;
                cx.notify();
            });
        }
    }

    /// The slices' colours: the remainder in the track colour, the others in the palette's
    /// kind hues, no two neighbours alike.
    fn colours_ok(pr: &Probe, cx: &Context<Shell>) -> bool {
        let p = pal(cx);
        let hues = pie::hues(p);
        let n = pr.colors.len();
        n > 0
            && pr.colors[n - 1] == p.track
            && pr.colors[..n - 1].iter().all(|c| hues.contains(c))
            && pr.colors.windows(2).all(|w| w[0] != w[1])
    }

    /// The graph stage (full stage held back): the ring in both themes, then back to the
    /// histogram for the staged checks.
    pub(super) fn overview_staged(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(o) = Self::overview_view(m, cx).filter(|_| self.os.step > 0) else {
            Self::open_overview(m, window, cx);
            self.os_step(1);
            return;
        };
        if self.os_frames() < 4 {
            return;
        }
        let res = layout(&o.read(cx).probe.borrow(), true);
        let theme = theme_name(cx);
        match self.os.step {
            1 | 2 => {
                self.check(
                    &format!("overview_graph_stage_ring_lays_out_{theme}"),
                    res.is_ok(),
                    format!("{res:?}"),
                );
                if self.os.step == 1 {
                    self.os.graph_chart = o.read(cx).probe.borrow().chart;
                }
                other_theme(window, cx);
                let next = self.os.step + 1;
                self.os_step(next);
            }
            _ => {
                o.update(cx, |o, _| o.probe.borrow_mut().on = false);
                m.update(cx, |v, cx| v.set_tab(TAB_HISTOGRAM, window, cx));
                self.os_step(0);
                self.next(Phase::Staged);
            }
        }
    }

    /// The full stage: the pie's data, its layout in both themes, a click on a slice, a
    /// folded section, a link.
    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one step per arm
    pub(super) fn overview(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let o = Self::overview_view(m, cx).filter(|_| self.os.step > 0);
        let Some(o) = o else {
            Self::open_overview(m, window, cx);
            self.os_step(1);
            return;
        };
        let settle = match self.os.step {
            7 => 1,
            2..=4 => 4,
            5.. => 3,
            _ => 0,
        };
        if self.os_frames() < settle {
            return;
        }
        match self.os.step {
            1 => {
                let loaded = o.read(cx).pie().is_some();
                if !loaded || self.os_frames() < 4 {
                    let _ = self.timed_out("overview_pie_computed");
                    return;
                }
                let heap = m.read(cx).heap(cx);
                let reachable = heap.counts().reachable_bytes.unwrap_or(0);
                let (values, objects): (Vec<u64>, Vec<Option<u32>>) =
                    o.read(cx).pie().map_or_default(|p| {
                        p.slices
                            .iter()
                            .map(|s| (s.retained, s.target.map(|t| t.object)))
                            .unzip()
                    });
                let sum: u64 = values.iter().sum();
                let n = values.len().saturating_sub(1);
                let descending = values[..n].windows(2).all(|w| w[0] >= w[1]);
                let remainder_last = objects.last().is_some_and(Option::is_none)
                    && objects[..n].iter().all(Option::is_some);
                self.check(
                    "overview_pie_adds_up_to_the_reachable_heap",
                    sum == reachable,
                    format!("{sum} of {reachable} bytes"),
                );
                self.check(
                    "overview_pie_is_largest_first_with_the_remainder_last",
                    descending && remainder_last,
                    format!("{n} slices and the remainder"),
                );
                // The 1% rule, counted again from the dominator tree.
                let want = heap
                    .with(|q| {
                        let (Some(h), Some(f)) = (q.heap.as_ref(), q.index.full.as_ref()) else {
                            return 0;
                        };
                        let top = DomChildren::new(h, None);
                        (0..top.len())
                            .filter_map(|i| top.get(h, i))
                            .map(|id| f.retained.get(id as usize).copied().unwrap_or(0))
                            .filter(|&r| {
                                r > 0
                                    && u128::from(r) * 100
                                        >= u128::from(reachable) * u128::from(MIN_SHARE_PCT)
                            })
                            .count()
                            .min(MAX_SLICES)
                    })
                    .unwrap_or(0);
                self.check(
                    "overview_pie_has_a_slice_per_top_dominator_of_1_percent",
                    n == want,
                    format!("{n} slices, {want} expected"),
                );
                self.field("overview_slices", serde_json::json!(n));
                let same = {
                    let pr = o.read(cx).probe.borrow();
                    match (self.os.graph_chart, pr.chart) {
                        (Some(a), Some(b)) => Some(a == b),
                        _ => None,
                    }
                };
                if let Some(same) = same {
                    self.check(
                        "overview_pie_fills_in_where_the_ring_was",
                        same,
                        String::new(),
                    );
                }
                self.os_step(2);
            }
            2 | 3 => {
                let theme = theme_name(cx);
                let (res, colours) = {
                    let r = o.read(cx);
                    let pr = r.probe.borrow();
                    (layout(&pr, false), Self::colours_ok(&pr, cx))
                };
                self.check(
                    &format!("overview_full_stage_lays_out_{theme}"),
                    res.is_ok() && colours,
                    format!("{res:?}, colours from the palette {colours}"),
                );
                other_theme(window, cx);
                let next = self.os.step + 1;
                self.os_step(next);
            }
            // A folded section, opened with Enter on its header and folded again.
            4..=6 => {
                // Back after the page scrolled: the section was checked already.
                if !self.os.scrolled {
                    let i = Section::Dump.index();
                    let (open, body) = {
                        let r = o.read(cx);
                        let pr = r.probe.borrow();
                        (r.is_open(Section::Dump), pr.sections[i][1].is_some())
                    };
                    let (name, want) = match self.os.step {
                        4 => ("overview_dump_section_folded_at_first", false),
                        5 => ("overview_folded_section_opens", true),
                        _ => ("overview_section_folds_again", false),
                    };
                    self.check(
                        name,
                        open == want && body == want,
                        format!("open {open}, body drawn {body}"),
                    );
                }
                if self.os.step < 6 {
                    o.update(cx, |o, cx| o.focus_header(Section::Dump, window, cx));
                    key(window, cx, "enter");
                } else {
                    // A click on a link. The object panel can cover it, so the page
                    // scrolls it on screen first and the press waits for the new layout.
                    let (link, view) = {
                        let r = o.read(cx);
                        let pr = r.probe.borrow();
                        let link = pr
                            .links
                            .iter()
                            .find(|(to, _)| *to == LinkTo::View(ViewKind::Histogram))
                            .map(|l| l.1);
                        (link, pr.view)
                    };
                    let seen = |b| view.is_some_and(|v| inside(b, v));
                    if let Some(b) = link
                        && !seen(b)
                        && !self.os.scrolled
                    {
                        o.update(cx, |o, cx| o.scroll_into_view(b, cx));
                        self.os.scrolled = true;
                        self.os_step(6);
                        return;
                    }
                    if let Some(b) = link {
                        window.defer(cx, move |window, cx| press(window, cx, b, true));
                    }
                    self.os.link = link;
                    self.os.link_seen = link.is_some_and(seen);
                }
                let next = self.os.step + 1;
                self.os_step(next);
            }
            // The button goes up a frame after it went down, as a hand's click.
            7 => {
                if let Some(b) = self.os.link {
                    window.defer(cx, move |window, cx| press(window, cx, b, false));
                }
                self.os_step(8);
            }
            8 => {
                let kind = m.read(cx).active_kind();
                self.check(
                    "overview_link_opens_its_view",
                    kind == Some(ViewKind::Histogram) && self.os.link_seen,
                    format!(
                        "{kind:?}, link at {:?} (on screen when pressed: {}), page on screen {:?}, \
                         window {:?}",
                        self.os.link,
                        self.os.link_seen,
                        o.read(cx).probe.borrow().view,
                        window.viewport_size()
                    ),
                );
                // Back to the page's top, where the next steps find the chart.
                let content = o.read(cx).probe.borrow().content;
                if let Some(b) = content {
                    o.update(cx, |o, cx| o.scroll_into_view(b, cx));
                }
                m.update(cx, |v, cx| v.set_tab(TAB_OVERVIEW, window, cx));
                self.os_step(9);
            }
            // A click in the middle of the biggest slice.
            9 => {
                if let Some((b, id)) = slice_click(o.read(cx), 0) {
                    self.os.clicked = Some(id);
                    window.defer(cx, move |window, cx| click(window, cx, b));
                }
                self.os_step(10);
            }
            10 => {
                let shown = m.read(cx).panel.read(cx).subject;
                let visible = m.read(cx).panel_visible(cx);
                // Without an object of 1% there is nothing to click (the remainder is all).
                if self.os.clicked.is_none() {
                    self.os_step(15);
                    return;
                }
                self.check(
                    "overview_click_on_a_slice_selects_its_object",
                    shown == self.os.clicked && visible,
                    format!(
                        "panel shows {shown:?}, slice {:?}, panel visible {visible}",
                        self.os.clicked
                    ),
                );
                // Ctrl+J from inside the main window (the focus on a section's header).
                o.update(cx, |o, cx| o.focus_header(Section::Dump, window, cx));
                key(window, cx, "ctrl-j");
                self.os_step(11);
            }
            // The panel closed. Another object is selected in the histogram's table: the pie
            // can have a single slice with an object (the fixture's has), the table has rows.
            11 => {
                let visible = m.read(cx).panel_visible(cx);
                let open = m.read(cx).panel_open;
                self.check(
                    "overview_ctrl_j_closes_the_object_panel",
                    !visible && !open,
                    format!("panel visible {visible}, open {open}"),
                );
                m.update(cx, |v, cx| v.set_tab(TAB_HISTOGRAM, window, cx));
                self.os_step(12);
            }
            // A frame later the table is drawn and takes the keys: Down selects a row.
            12 => {
                if let Some(t) = m.read(cx).active_table(cx) {
                    t.focus(cx).focus(window, cx);
                }
                key(window, cx, "down");
                self.os_step(13);
            }
            13 => {
                let (shown, visible, current, selected) = {
                    let v = m.read(cx);
                    let selected = v
                        .active_table(cx)
                        .and_then(|t| t.target(t.selected(cx)?, cx))
                        .map(|t| t.object);
                    (
                        v.panel.read(cx).subject,
                        v.panel_visible(cx),
                        v.history.get(v.history_pos).and_then(|p| p.object),
                        selected,
                    )
                };
                self.os.other = selected;
                // The selection is recorded in the history as with the panel open; the panel
                // stays closed and keeps the slice's object (nothing loaded into it).
                self.check(
                    "overview_selection_leaves_a_closed_panel_closed",
                    !visible
                        && shown == self.os.clicked
                        && selected.is_some()
                        && selected != self.os.clicked
                        && current == selected,
                    format!(
                        "panel visible {visible}, shows {shown:?}, slice {:?}, row selected \
                         {selected:?}, history at {current:?}",
                        self.os.clicked
                    ),
                );
                key(window, cx, "ctrl-j");
                self.os_step(14);
            }
            14 => {
                let shown = m.read(cx).panel.read(cx).subject;
                let visible = m.read(cx).panel_visible(cx);
                self.check(
                    "overview_ctrl_j_opens_the_panel_on_the_selection",
                    visible && shown.is_some() && shown == self.os.other,
                    format!(
                        "panel visible {visible}, shows {shown:?}, row selected {:?}",
                        self.os.other
                    ),
                );
                m.update(cx, |v, cx| v.set_tab(TAB_OVERVIEW, window, cx));
                self.os_step(15);
            }
            _ => {
                o.update(cx, |o, _| o.probe.borrow_mut().on = false);
                self.os = State::default();
                self.next(Phase::Registry);
            }
        }
    }
}

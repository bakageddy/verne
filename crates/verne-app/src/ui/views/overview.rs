//! The overview, in sections with a header each that folds them: the heap's figures on one
//! line; a pie of the biggest objects by retained size (the top of the dominator tree) with the
//! one under the pointer or selected described under it; links to the views to go on with; and,
//! folded at first, the biggest classes, what the dump and its index are, the JVM, and how the
//! index was built. Which sections are open is kept per window while the app runs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, EventEmitter, FocusHandle,
    FontWeight, Global, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement as _, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, WindowId, canvas, div, px,
};
use verne_engine::{DomChildren, JvmInfo};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, percent, seconds};
use crate::objects::labelled;
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState};
use crate::ui::object_panel::NEEDS_FULL;
use crate::ui::registry::{Arg, Stage, ViewKind, spec};
use crate::ui::style::{
    Kind, LABEL_W, Palette, RADIUS, RADIUS_LG, TEXT_MD, TEXT_SM, heading, marker, middle_ellipsis,
    name_runs, pal, share_bar, sp,
};
use crate::ui::views::pie;
use crate::ui::vtable::{ObjectAction, Target};

/// Entries in the list of the biggest classes.
const TOP: usize = 8;
/// Slices of the pie, besides the remainder.
pub(crate) const MAX_SLICES: usize = 12;
/// A slice's least share of the reachable heap, in percent.
pub(crate) const MIN_SHARE_PCT: u64 = 1;
/// Widest the page is set.
const PAGE_W: f32 = 1180.0;
/// Narrowest a column of links is before the columns stack.
const COLUMN_MIN_W: f32 = 280.0;
/// The two lines describing a slice under the pie.
const DESCRIBE_H: f32 = 44.0;

/// One entry of the classes' list: what it opens, its name, and its retained bytes.
#[derive(Debug, Clone)]
struct Entry {
    target: Target,
    name: SharedString,
    kind: Option<Kind>,
    retained: u64,
}

/// A slice of the pie: one of the biggest objects, or (the last one) the remainder.
#[derive(Debug, Clone)]
pub(crate) struct Slice {
    /// The object; `None` for the remainder.
    pub target: Option<Target>,
    pub name: SharedString,
    pub kind: Option<Kind>,
    pub shallow: u64,
    pub retained: u64,
}

/// The pie's data, computed once per heap.
#[derive(Debug, Default)]
pub(crate) struct Pie {
    /// The biggest objects, largest first, then the remainder.
    pub slices: Vec<Slice>,
    /// Bytes of the reachable heap (what the slices add up to).
    pub total: u64,
    angles: Vec<(f32, f32)>,
    /// The slices' sizes, as their labels show them.
    labels: Vec<SharedString>,
}

impl Pie {
    /// The slices that are objects (all but the remainder).
    fn objects(&self) -> usize {
        self.slices.len().saturating_sub(1)
    }
}

/// What the full stage gives the overview.
#[derive(Debug, Default)]
struct Loaded {
    pie: Rc<Pie>,
    classes: Vec<Entry>,
}

/// The [`TOP`] classes by retained size, and the pie: the dominator tree's top entries of at
/// least [`MIN_SHARE_PCT`] percent of the reachable heap (at most [`MAX_SLICES`]) and the rest
/// as one slice.
fn load(heap: &Heap) -> (Pie, Vec<Entry>) {
    heap.with(|q| {
        let v = q.index;
        let Some(f) = v.full.as_ref() else {
            return (Pie::default(), Vec::new());
        };
        let mut classes: Vec<(u32, u64)> = f
            .class_retained
            .iter()
            .enumerate()
            .filter_map(|(c, &r)| Some((u32::try_from(c).ok()?, r)))
            .filter(|&(_, r)| r > 0)
            .collect();
        classes.sort_by_key(|&(c, r)| (std::cmp::Reverse(r), c));
        classes.truncate(TOP);
        let classes = classes
            .into_iter()
            .map(|(c, r)| Entry {
                target: Target {
                    object: c,
                    class: Some(c),
                },
                name: v
                    .classes
                    .get(c)
                    .map_or_else(|| "?".into(), |x| x.name.clone().into()),
                kind: Some(Kind::Class),
                retained: r,
            })
            .collect();
        let total = f.reachable_bytes;
        let mut slices = Vec::with_capacity(MAX_SLICES + 1);
        if let Some(h) = q.heap.as_ref() {
            // In retained order: the first too small ends the pie.
            let top = DomChildren::new(h, None);
            for i in 0..top.len().min(MAX_SLICES as u64) {
                let Some(id) = top.get(h, i) else { break };
                let retained = f.retained.get(id as usize).copied().unwrap_or(0);
                if u128::from(retained) * 100 < u128::from(total) * u128::from(MIN_SHARE_PCT)
                    || retained == 0
                {
                    break;
                }
                let (name, kind) = labelled(q, id, 60);
                slices.push(Slice {
                    target: Some(Target {
                        object: id,
                        class: v.class_of(id),
                    }),
                    name: name.into(),
                    kind,
                    shallow: v.shallow_of(id).unwrap_or(0),
                    retained,
                });
            }
        }
        let rest = total.saturating_sub(slices.iter().map(|s| s.retained).sum());
        slices.push(Slice {
            target: None,
            name: "Remainder".into(),
            kind: None,
            shallow: 0,
            retained: rest,
        });
        let values: Vec<u64> = slices.iter().map(|s| s.retained).collect();
        let pie = Pie {
            angles: pie::angles(&values),
            labels: slices.iter().map(|s| bytes(s.retained).into()).collect(),
            slices,
            total,
        };
        (pie, classes)
    })
    .unwrap_or_default()
}

// ---- sections ----

/// The overview's sections, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Details,
    Biggest,
    Actions,
    Reports,
    Explore,
    Classes,
    Dump,
    Jvm,
    Times,
}

impl Section {
    pub(crate) const ALL: [Self; 9] = [
        Self::Details,
        Self::Biggest,
        Self::Actions,
        Self::Reports,
        Self::Explore,
        Self::Classes,
        Self::Dump,
        Self::Jvm,
        Self::Times,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Details => "Details",
            Self::Biggest => "Biggest objects by retained size",
            Self::Actions => "Actions",
            Self::Reports => "Reports",
            Self::Explore => "Explore",
            Self::Classes => "Biggest classes by retained size",
            Self::Dump => "Dump and index",
            Self::Jvm => "JVM",
            Self::Times => "Indexing times",
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }

    fn bit(self) -> u16 {
        1 << self.index()
    }

    /// The sections open in a new window.
    fn default_open() -> u16 {
        [
            Self::Details,
            Self::Biggest,
            Self::Actions,
            Self::Reports,
            Self::Explore,
        ]
        .iter()
        .fold(0, |m, s| m | s.bit())
    }
}

/// The open sections of each window's overview (kept while the app runs).
#[derive(Default)]
struct OpenSections(HashMap<WindowId, u16>);

impl Global for OpenSections {}

// ---- links ----

/// Where a link goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkTo {
    View(ViewKind),
    /// The top bar menu's "Compare with another dump…" (asks for the dump).
    Compare,
}

struct Link {
    to: LinkTo,
    blurb: &'static str,
}

const fn view(kind: ViewKind, blurb: &'static str) -> Link {
    Link {
        to: LinkTo::View(kind),
        blurb,
    }
}

const ACTIONS: [Link; 4] = [
    view(ViewKind::Histogram, "Objects and their sizes, per class"),
    view(
        ViewKind::Dominators,
        "The biggest objects and what they keep alive",
    ),
    view(
        ViewKind::TopConsumers,
        "The biggest objects by class and package",
    ),
    view(
        ViewKind::DuplicateClasses,
        "Classes defined by more than one loader",
    ),
];

const REPORTS: [Link; 3] = [
    view(
        ViewKind::LeakReport,
        "Objects that hold a large share of the heap",
    ),
    Link {
        to: LinkTo::Compare,
        blurb: "What changed since another dump of the same JVM",
    },
    view(ViewKind::Threads, "Each thread's stack and what it retains"),
];

const EXPLORE: [Link; 4] = [
    view(
        ViewKind::Collections,
        "How full the collections are, per class",
    ),
    view(
        ViewKind::DuplicateStrings,
        "Strings with the same text held more than once",
    ),
    view(ViewKind::SystemProperties, "The JVM's system properties"),
    view(ViewKind::GcRoots, "The objects the collector starts from"),
];

fn links_of(s: Section) -> &'static [Link] {
    match s {
        Section::Actions => &ACTIONS,
        Section::Reports => &REPORTS,
        Section::Explore => &EXPLORE,
        _ => &[],
    }
}

// ---- the layout probe (the self-check) ----

/// What the overview laid out last frame, for the self-check (recorded only while `on`).
#[derive(Debug, Default)]
pub(crate) struct Probe {
    pub on: bool,
    /// The page's content.
    pub content: Option<Bounds<Pixels>>,
    /// The part of the page on screen.
    pub view: Option<Bounds<Pixels>>,
    /// Each section's header and (when open) body, by [`Section::ALL`]'s order.
    pub sections: [[Option<Bounds<Pixels>>; 2]; 9],
    /// The links, in the order of their sections.
    pub links: Vec<(LinkTo, Bounds<Pixels>)>,
    /// The chart, the pie's centre (in the window) and radius.
    pub chart: Option<Bounds<Pixels>>,
    pub center: (f32, f32),
    pub radius: f32,
    /// The ring drawn while the dominators are computed.
    pub placeholder: bool,
    /// The labels drawn (in the window), with their slices.
    pub labels: Vec<(usize, Bounds<Pixels>)>,
    /// The slices' colours, in order.
    pub colors: Vec<Hsla>,
}

/// The chart's geometry, from its last layout: hit testing and the labels.
#[derive(Default)]
struct Geom {
    bounds: Bounds<Pixels>,
    c: (f32, f32),
    r: f32,
    /// What `placed` was laid out for: the chart's size, the pie, the font.
    key: Option<(u32, u32, usize, SharedString)>,
    placed: Vec<pie::Placed>,
}

pub(crate) struct OverviewView {
    state: Entity<DumpState>,
    loaded: Option<Loaded>,
    /// Class loaders (read once, in the background).
    loaders: Option<usize>,
    /// What the heap tells of the JVM (read once, in the background).
    pub jvm: Option<JvmInfo>,
    open: u16,
    window: WindowId,
    show_args: bool,
    /// Slices under the pointer, under the keyboard's cursor, and selected.
    hover: Option<usize>,
    cursor: Option<usize>,
    selected: Option<usize>,
    chart_focus: FocusHandle,
    /// The sections' headers, then the links (in their sections' order).
    header_focus: Vec<FocusHandle>,
    link_focus: Vec<FocusHandle>,
    geom: Rc<RefCell<Geom>>,
    /// The page's scrolling.
    scroll: ScrollHandle,
    pub probe: Rc<RefCell<Probe>>,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    let window_id = window.window_handle().window_id();
    let open = cx
        .try_global::<OpenSections>()
        .and_then(|o| o.0.get(&window_id).copied())
        .unwrap_or_else(Section::default_open);
    Rc::new(cx.new(|cx| {
        let heap = state.read(cx).heap.clone();
        let links = ACTIONS.len() + REPORTS.len() + EXPLORE.len();
        let v = OverviewView {
            _subs: vec![cx.observe(&state, |_, _, cx| cx.notify())],
            state,
            loaded: None,
            loaders: None,
            jvm: None,
            open,
            window: window_id,
            show_args: false,
            hover: None,
            cursor: None,
            selected: None,
            chart_focus: cx.focus_handle().tab_stop(true),
            header_focus: (0..Section::ALL.len())
                .map(|_| cx.focus_handle().tab_stop(true))
                .collect(),
            link_focus: (0..links)
                .map(|_| cx.focus_handle().tab_stop(true))
                .collect(),
            geom: Rc::default(),
            scroll: ScrollHandle::new(),
            probe: Rc::default(),
        };
        OverviewView::load_jvm(heap.clone(), cx);
        OverviewView::load(heap, cx);
        v
    }))
}

impl OverviewView {
    /// The JVM's version and arguments (a read of the system properties and of the
    /// management classes' argument list), and the class loaders.
    fn load_jvm(heap: Arc<Heap>, cx: &mut Context<Self>) {
        let work = platform::background(cx, move || {
            heap.with(|q| {
                (
                    verne_engine::jvm_info(&q.objects).unwrap_or_default(),
                    verne_engine::class_loaders(&q.objects).map_or(0, |l| l.len()),
                )
            })
            .unwrap_or_default()
        });
        cx.spawn(async move |this, cx| {
            let (j, loaders) = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.jvm = Some(j);
                this.loaders = Some(loaders);
                cx.notify();
            });
        })
        .detach();
    }

    fn load(heap: Arc<Heap>, cx: &mut Context<Self>) {
        if !heap.has_full() {
            return;
        }
        let work = platform::background(cx, move || load(&heap));
        cx.spawn(async move |this, cx| {
            let (pie, classes) = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.loaded = Some(Loaded {
                    pie: Rc::new(pie),
                    classes,
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// The pie, once computed.
    pub(crate) fn pie(&self) -> Option<&Pie> {
        self.loaded.as_ref().map(|l| &*l.pie)
    }

    pub(crate) fn is_open(&self, s: Section) -> bool {
        self.open & s.bit() != 0
    }

    /// Opens or folds a section (the window keeps it).
    pub(crate) fn toggle(&mut self, s: Section, cx: &mut Context<Self>) {
        self.open ^= s.bit();
        let (id, open) = (self.window, self.open);
        cx.default_global::<OpenSections>().0.insert(id, open);
        cx.notify();
    }

    /// Focuses a section's header (the self-check's keyboard steps).
    pub(crate) fn focus_header(&self, s: Section, window: &mut Window, cx: &mut App) {
        self.header_focus[s.index()].focus(window, cx);
    }

    /// Selects slice `i`'s object, as a table's row is selected (the object panel shows it).
    fn select(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(target) = self
            .pie()
            .and_then(|p| p.slices.get(i))
            .and_then(|s| s.target)
        else {
            return;
        };
        self.selected = Some(i);
        cx.emit(BodyEvent::Object {
            action: ObjectAction::Select,
            target,
        });
        cx.notify();
    }

    /// Slice `i`'s object in the dominator tree.
    fn reveal(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(target) = self
            .pie()
            .and_then(|p| p.slices.get(i))
            .and_then(|s| s.target)
        {
            cx.emit(BodyEvent::Object {
                action: ObjectAction::ShowInDominatorTree,
                target,
            });
        }
    }

    /// The slice under `at` (in the window).
    fn hit(&self, at: gpui_kit::Point<Pixels>) -> Option<usize> {
        let pie = self.pie()?;
        let g = self.geom.borrow();
        let rel = (
            f32::from(at.x - g.bounds.origin.x),
            f32::from(at.y - g.bounds.origin.y),
        );
        pie::slice_at(&pie.angles, g.c, g.r, rel)
    }

    fn follow(to: LinkTo, cx: &mut Context<Self>) {
        cx.emit(match to {
            LinkTo::View(k) => BodyEvent::Open(k),
            LinkTo::Compare => BodyEvent::Compare,
        });
    }

    /// Why a link cannot be followed now.
    fn unavailable(&self, to: LinkTo, cx: &App) -> Option<SharedString> {
        let LinkTo::View(kind) = to else { return None };
        let st = self.state.read(cx);
        if spec(kind).needs == Stage::Graph || st.heap.has_full() {
            return None;
        }
        Some(match &st.full_error {
            Some(_) => format!("{} needs the dominators, which failed", spec(kind).title).into(),
            None => format!("{NEEDS_FULL}\u{2026}").into(),
        })
    }
}

impl EventEmitter<BodyEvent> for OverviewView {}

impl Body for OverviewView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        None
    }

    fn set_heap(&mut self, heap: Arc<Heap>, _: &mut Window, cx: &mut Context<Self>) {
        Self::load(heap, cx);
    }
}

/// A count in a few characters: `402`, `27.5k`, `181.6M`.
fn compact(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)] // a figure to read
    let f = n as f64;
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", f / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1}M", f / 1e6),
        _ => format!("{:.1}G", f / 1e9),
    }
}

impl OverviewView {
    /// A section: its header (a click or Enter or Space folds it) and, open, its body.
    fn section(
        &self,
        s: Section,
        body: impl FnOnce(&mut Context<Self>) -> Div,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = pal(cx);
        let open = self.is_open(s);
        let i = s.index();
        let focus = self.header_focus[i].clone();
        let probe = self.probe.clone();
        let header = h_flex()
            .id(("section", i))
            .track_focus(&focus)
            .h(px(28.))
            .px(px(sp::S))
            .gap(px(sp::S))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .focus(|d| d.border_color(p.accent))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| this.toggle(s, cx)),
            )
            .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle(s, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(14.))
                .text_color(p.text_faint),
            )
            .child(heading(s.title(), p).whitespace_nowrap())
            .child(
                div()
                    .flex_1()
                    .min_w(px(sp::M))
                    .ml(px(sp::S))
                    .h(px(1.))
                    .bg(p.border),
            );
        v_flex()
            .gap(px(sp::S))
            .when(self.probe.borrow().on, |d| {
                d.on_children_prepainted(move |b, _, _| {
                    let mut pr = probe.borrow_mut();
                    pr.sections[i] = [b.first().copied(), b.get(1).copied()];
                })
            })
            .child(header)
            .when(open, |d| d.child(body(cx).px(px(sp::S))))
    }

    /// The figures on one line, each with its exact value on hover; the unreachable objects
    /// as a link to their view.
    fn details(&self, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let st = self.state.read(cx);
        let c = st.counts;
        let full = c.reachable_bytes.is_some();
        let figure = |id: &'static str, k: &'static str, v: String, exact: String| {
            h_flex()
                .id(id)
                .gap(px(sp::S))
                .whitespace_nowrap()
                .child(div().text_color(p.text_muted).child(k))
                .child(
                    div()
                        .font_family(mono.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(v),
                )
                .tooltip(move |w, cx| Tooltip::new(exact.clone()).build(w, cx))
        };
        let all = if full {
            ""
        } else {
            " (every object, reachable or not, until the dominators are computed)"
        };
        let size = c.reachable_bytes.unwrap_or(c.total_bytes);
        let objects = c.reachable_objects.unwrap_or(c.objects);
        let unreachable = self.unavailable(LinkTo::View(ViewKind::Unreachable), cx);
        let link_text = match (c.unreachable_objects, c.unreachable_bytes) {
            (Some(n), Some(b)) => format!("{} objects, {}", compact(n), bytes(b)),
            _ => "\u{2026}".to_owned(),
        };
        let uspec = spec(ViewKind::Unreachable);
        h_flex()
            .flex_wrap()
            .gap_x(px(sp::XL))
            .gap_y(px(sp::S))
            .text_size(px(TEXT_MD))
            .child(figure(
                "d-size",
                "Size",
                bytes(size),
                format!("{} bytes{all}", group_digits(size)),
            ))
            .child(figure(
                "d-classes",
                "Classes",
                compact(c.classes),
                format!("{} classes", group_digits(c.classes)),
            ))
            .child(figure(
                "d-objects",
                "Objects",
                compact(objects),
                format!("{} objects{all}", group_digits(objects)),
            ))
            .child(figure(
                "d-loaders",
                "Class loaders",
                self.loaders
                    .map_or_else(|| "\u{2026}".into(), |n| compact(n as u64)),
                self.loaders.map_or_else(
                    || "Counting the class loaders\u{2026}".into(),
                    |n| format!("{} class loaders", group_digits(n as u64)),
                ),
            ))
            .child(figure(
                "d-roots",
                "GC roots",
                compact(c.gc_roots),
                format!("{} GC roots", group_digits(c.gc_roots)),
            ))
            .child(
                h_flex()
                    .id("d-unreachable")
                    .gap(px(sp::S))
                    .whitespace_nowrap()
                    .map(|d| match unreachable.clone() {
                        Some(why) => d
                            .text_color(p.text_faint)
                            .tooltip(move |w, cx| Tooltip::new(why.clone()).build(w, cx)),
                        None => d
                            .text_color(p.accent)
                            .cursor_pointer()
                            .hover(gpui_kit::Styled::underline)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_, _: &MouseDownEvent, _, cx| {
                                    Self::follow(LinkTo::View(ViewKind::Unreachable), cx);
                                }),
                            ),
                    })
                    .child(Icon::from(uspec.icon).size(px(14.)))
                    .child(uspec.title)
                    .child(div().text_color(p.text_muted).child(link_text)),
            )
    }

    /// The pie, its total, and the slice described under it.
    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // the chart, its events, its overlays
    fn biggest(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let family = cx.theme().font_family.clone();
        let mono = cx.theme().mono_font_family.clone();
        let vp = window.viewport_size();
        let diam = pie::diameter(f32::from(vp.width), f32::from(vp.height));
        let h = pie::chart_h(diam);
        let st = self.state.read(cx);
        let waiting = match (&st.full_error, &st.full_step) {
            (Some(e), _) => format!("The dominators could not be computed: {e}"),
            (None, Some(s)) if !s.is_empty() => format!("Computing {s}\u{2026}"),
            _ => "Computing the dominators\u{2026}".to_owned(),
        };
        let failed = st.full_error.is_some();
        let pie = self.loaded.as_ref().map(|l| l.pie.clone());
        let n = pie.as_ref().map_or(0, |p| p.objects());
        let remainder_drawn = pie
            .as_ref()
            .is_some_and(|p| p.slices.last().is_some_and(|s| s.retained > 0));
        let hues = pie::hues(p);
        let mut colors = [p.track; MAX_SLICES + 1];
        for (i, c) in colors.iter_mut().enumerate().take(n) {
            *c = hues[pie::hue(i, n, remainder_drawn)];
        }
        let focused = self.chart_focus.is_focused(window);
        let shown_cursor = self.cursor.filter(|_| focused);
        let lifted = [self.hover, shown_cursor, self.selected];
        let selected = self.selected;
        let geom = self.geom.clone();
        let probe = self.probe.clone();
        let chart = {
            let pie = pie.clone();
            let pie2 = pie.clone();
            let geom2 = geom.clone();
            let family2 = family.clone();
            canvas(
                move |b, window, _| {
                    let (w, hh) = (f32::from(b.size.width), f32::from(b.size.height));
                    let r = pie::radius(w, hh, diam);
                    let c = (w / 2.0, hh / 2.0);
                    let mut g = geom.borrow_mut();
                    g.bounds = b;
                    g.c = c;
                    g.r = r;
                    if let Some(pie) = &pie {
                        let key = (
                            w.to_bits(),
                            hh.to_bits(),
                            Rc::as_ptr(pie) as usize,
                            family.clone(),
                        );
                        if g.key.as_ref() != Some(&key) {
                            let widths = pie::measure(&pie.labels, &family, window);
                            g.placed = pie::place_labels(&pie.angles, &widths, c, r, (w, hh));
                            g.key = Some(key);
                        }
                    } else {
                        g.placed.clear();
                        g.key = None;
                    }
                    let mut pr = probe.borrow_mut();
                    if pr.on {
                        pr.chart = Some(b);
                        pr.center = (f32::from(b.origin.x) + c.0, f32::from(b.origin.y) + c.1);
                        pr.radius = r;
                        pr.placeholder = pie.is_none();
                        pr.labels = g
                            .placed
                            .iter()
                            .map(|l| {
                                let mut t = l.text;
                                t.origin += b.origin;
                                (l.slice, t)
                            })
                            .collect();
                        pr.colors = colors[..pie.as_ref().map_or(0, |p| p.slices.len())]
                            .iter()
                            .enumerate()
                            .map(|(i, c)| if i == n { p.track } else { *c })
                            .collect();
                    }
                },
                move |b, (), window, cx| {
                    let g = geom2.borrow();
                    match &pie2 {
                        Some(pie) => {
                            let mut lift = [usize::MAX; 3];
                            for (k, l) in lifted.iter().enumerate() {
                                if let Some(i) = l {
                                    lift[k] = *i;
                                }
                            }
                            let mut cols = colors;
                            cols[n.min(MAX_SLICES)] = p.track;
                            pie::paint(
                                b,
                                &pie::Paint {
                                    c: g.c,
                                    r: g.r,
                                    placed: &g.placed,
                                    family: &family2,
                                    angles: &pie.angles,
                                    colors: &cols,
                                    lifted: &lift,
                                    selected,
                                    labels: &pie.labels,
                                    p,
                                },
                                window,
                                cx,
                            );
                        }
                        None => pie::paint_ring(b, g.c, g.r, p, window),
                    }
                },
            )
            .absolute()
            .size_full()
        };
        // The slice the tooltip names: under the pointer, else the keyboard's.
        let tip = self.hover.or(shown_cursor).and_then(|i| {
            let pie = pie.as_ref()?;
            let s = pie.slices.get(i)?;
            let &(a0, a1) = pie.angles.get(i)?;
            let g = self.geom.borrow();
            let at = pie::polar(g.c, g.r * 0.55, f32::midpoint(a0, a1));
            let w = f32::from(g.bounds.size.width);
            let x = (at.0 + sp::L).min(w - 320.0).max(0.0);
            Some((s.clone(), x, at.1 + sp::L, pie.total))
        });
        let describe = self
            .selected
            .or(self.hover)
            .or(shown_cursor)
            .or(Some(0))
            .and_then(|i| Some((i, pie.as_ref()?.slices.get(i)?.clone())));
        let total = pie.as_ref().map(|p| p.total);
        v_flex()
            .w_full()
            .items_center()
            .gap(px(sp::S))
            .child(
                div()
                    .id("pie")
                    .track_focus(&self.chart_focus)
                    .relative()
                    .w_full()
                    .h(px(h))
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .focus(|d| d.border_color(p.accent_soft))
                    .when(self.hover.is_some_and(|i| i < n), gpui_kit::Styled::cursor_pointer)
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                        let at = this.hit(e.position);
                        if at != this.hover {
                            this.hover = at;
                            cx.notify();
                        }
                    }))
                    .on_hover(cx.listener(|this, over: &bool, _, cx| {
                        if !*over && this.hover.is_some() {
                            this.hover = None;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, window, cx| {
                            this.chart_focus.focus(window, cx);
                            if let Some(i) = this.hit(e.position) {
                                this.cursor = Some(i);
                                this.select(i, cx);
                                if e.click_count == 2 {
                                    this.reveal(i, cx);
                                }
                            }
                        }),
                    )
                    .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                        let count = this.pie().map_or(0, |p| p.slices.len());
                        if count == 0 {
                            return;
                        }
                        let cur = this.cursor.or(this.selected).unwrap_or(0);
                        let k = &e.keystroke;
                        match k.key.as_str() {
                            "right" | "down" => this.cursor = Some((cur + 1) % count),
                            "left" | "up" => this.cursor = Some((cur + count - 1) % count),
                            "enter" => this.select(cur, cx),
                            "d" if k.modifiers.control || k.modifiers.platform => {
                                this.reveal(cur, cx);
                            }
                            _ => return,
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .child(chart)
                    .when(pie.is_none(), |d| {
                        d.child(
                            div()
                                .absolute()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .max_w(px(diam * 0.6))
                                        .text_center()
                                        .text_size(px(TEXT_SM))
                                        .text_color(if failed { p.danger } else { p.text_muted })
                                        .child(waiting.clone()),
                                ),
                        )
                    })
                    .when_some(tip, |d, (s, x, y, total)| {
                        d.child(
                            v_flex()
                                .absolute()
                                .left(px(x))
                                .top(px(y))
                                .max_w(px(320.))
                                .px(px(sp::M))
                                .py(px(sp::S))
                                .gap(px(sp::XS))
                                .rounded(px(RADIUS_LG))
                                .border_1()
                                .border_color(p.border)
                                .bg(p.raised)
                                .text_size(px(TEXT_SM))
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(name_runs(s.name.clone(), p)),
                                )
                                .child(
                                    div().text_color(p.text_muted).child(format!(
                                        "{}, {} of the heap",
                                        bytes(s.retained),
                                        percent(s.retained, total)
                                    )),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(TEXT_SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child(format!(
                        "Total: {}",
                        total.map_or_else(|| "\u{2026}".to_owned(), bytes)
                    )),
            )
            .child(
                v_flex()
                    .w_full()
                    .h(px(DESCRIBE_H))
                    .gap(px(sp::XS))
                    .justify_center()
                    .text_size(px(TEXT_MD))
                    .map(|d| match (describe, total) {
                        (Some((i, s)), Some(total)) => {
                            let color = colors.get(i).copied().unwrap_or(p.track);
                            let first = h_flex()
                                .gap(px(sp::M))
                                .min_w_0()
                                .child(div().size(px(10.)).rounded_full().bg(if i == n {
                                    p.track
                                } else {
                                    color
                                }))
                                .children(s.kind.map(|k| marker(k, p, &mono)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(if s.target.is_some() {
                                            name_runs(s.name.clone(), p).into_any_element()
                                        } else {
                                            "Remainder: what the other objects at the top of the dominator tree retain"
                                                .into_any_element()
                                        }),
                                );
                            let size = |k: &'static str, v: String| {
                                h_flex()
                                    .gap(px(sp::S))
                                    .child(div().text_color(p.text_muted).child(k))
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(v),
                                    )
                            };
                            d.child(first).child(
                                h_flex()
                                    .gap(px(sp::XL))
                                    .pl(px(10. + sp::M))
                                    .when(s.target.is_some(), |d| {
                                        d.child(size("Shallow size", bytes(s.shallow)))
                                    })
                                    .child(size(
                                        "Retained size",
                                        format!(
                                            "{} ({})",
                                            bytes(s.retained),
                                            percent(s.retained, total)
                                        ),
                                    )),
                            )
                        }
                        _ => d.child(
                            div()
                                .text_size(px(TEXT_SM))
                                .text_color(p.text_faint)
                                .child("The biggest objects show here once the dominators are computed."),
                        ),
                    }),
            )
    }

    /// A column of links: each with its view's icon and what it shows.
    fn links(&self, s: Section, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let base: usize = Section::ALL[..s.index()]
            .iter()
            .map(|x| links_of(*x).len())
            .sum();
        let probe = self.probe.clone();
        let list = links_of(s);
        v_flex()
            .gap(px(sp::XS))
            .when(self.probe.borrow().on, |d| {
                d.on_children_prepainted(move |b, _, _| {
                    let mut pr = probe.borrow_mut();
                    pr.links.retain(|(to, _)| !list.iter().any(|l| l.to == *to));
                    pr.links.extend(list.iter().zip(b).map(|(l, b)| (l.to, b)));
                })
            })
            .children(list.iter().enumerate().map(|(k, l)| {
                let to = l.to;
                let (title, icon) = match to {
                    LinkTo::View(kind) => (spec(kind).title.to_owned(), spec(kind).icon),
                    LinkTo::Compare => (
                        "Compare with another dump\u{2026}".to_owned(),
                        gpui_kit::assets::IconName::GitCompare,
                    ),
                };
                let why = self.unavailable(to, cx);
                let off = why.is_some();
                let focus = self.link_focus[base + k].clone();
                h_flex()
                    .id(("link", base + k))
                    .track_focus(&focus)
                    .items_start()
                    .gap(px(sp::M))
                    .px(px(sp::S))
                    .py(px(sp::S))
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .focus(|d| d.border_color(p.accent))
                    .map(|d| match why.clone() {
                        Some(why) => d.tooltip(move |w, cx| Tooltip::new(why.clone()).build(w, cx)),
                        None => d
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                    Self::follow(to, cx);
                                }),
                            )
                            .on_key_down(cx.listener(move |_, e: &KeyDownEvent, _, cx| {
                                if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                                    Self::follow(to, cx);
                                    cx.stop_propagation();
                                }
                            })),
                    })
                    .child(div().pt(px(1.)).child(
                        Icon::from(icon).size(px(16.)).text_color(if off {
                            p.text_faint
                        } else {
                            p.accent
                        }),
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(TEXT_MD))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if off { p.text_faint } else { p.text })
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(TEXT_SM))
                                    .text_color(p.text_muted)
                                    .child(why.unwrap_or_else(|| l.blurb.into())),
                            ),
                    )
            }))
    }

    /// A list of classes, each with its share of the reachable heap; a click lists its
    /// instances.
    fn classes(&self, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let total = self.state.read(cx).counts.reachable_bytes.unwrap_or(0);
        let entries = self.loaded.as_ref().map(|l| l.classes.clone());
        let waiting = entries.is_none();
        let rows: Vec<AnyElement> = entries
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, e)| {
                #[allow(clippy::cast_precision_loss)] // a share for a bar
                let f = if total == 0 {
                    0.0
                } else {
                    e.retained as f32 / total as f32
                };
                let target = e.target;
                h_flex()
                    .id(("big-class", i))
                    .h(px(28.))
                    .px(px(sp::M))
                    .gap(px(sp::M))
                    .rounded(px(RADIUS_LG))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(BodyEvent::Object {
                            action: ObjectAction::ListInstances,
                            target,
                        });
                    }))
                    .children(e.kind.map(|k| marker(k, p, &mono)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TEXT_MD))
                            .child(name_runs(e.name, p)),
                    )
                    .child(div().w(px(80.)).flex().child(share_bar(f, p)))
                    .child(
                        div()
                            .w(px(84.))
                            .flex()
                            .justify_end()
                            .text_size(px(TEXT_SM))
                            .font_family(mono.clone())
                            .text_color(p.text_muted)
                            .child(bytes(e.retained)),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .max_w(px(720.))
            .gap(px(sp::XS))
            .when(waiting, |d| {
                d.child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_faint)
                        .child("With the retained sizes, once the dominators are computed."),
                )
            })
            .children(rows)
    }
}

/// A fact: a label and a value (shortened in the middle; whole on hover, copied on click).
fn fact(
    id: &'static str,
    k: &'static str,
    v: String,
    p: &'static Palette,
    mono: &SharedString,
    cx: &mut Context<OverviewView>,
) -> Div {
    let short = middle_ellipsis(&v, 72);
    let whole = v.clone();
    h_flex()
        .h(px(22.))
        .gap(px(sp::XL))
        .text_size(px(TEXT_MD))
        .child(
            div()
                .w(px(LABEL_W))
                .flex_shrink_0()
                .text_color(p.text_muted)
                .child(k),
        )
        .child(
            div()
                .id(id)
                .font_family(mono.clone())
                .overflow_hidden()
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(|s| s.text_color(p.accent))
                .tooltip(move |w, cx| Tooltip::new(format!("{whole} (click to copy)")).build(w, cx))
                .on_click(cx.listener(move |_, _, _, cx| platform::copy_text(cx, v.clone())))
                .child(short),
        )
}

impl OverviewView {
    /// What the dump and its index are.
    #[allow(clippy::too_many_lines)] // one fact per line
    fn dump(&self, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let st = self.state.read(cx);
        let heap = st.heap.clone();
        let counts = st.counts;
        let mem = st.memory.unwrap_or_default();
        let stage = if heap.has_full() {
            "index complete: dominators, retained sizes and inbound references".to_owned()
        } else if let Some(e) = &st.full_error {
            format!("graph stage only: the full stage failed ({e})")
        } else {
            format!(
                "graph stage; computing {}",
                st.full_step
                    .as_ref()
                    .map_or("the dominators", |s| s.as_ref())
            )
        };
        let waiting = || "\u{2026}".to_owned();
        let with_bytes = |b: u64| format!("{} ({} bytes)", bytes(b), group_digits(b));
        v_flex()
            .gap(px(sp::XS))
            .child(fact(
                "f-file",
                "File",
                heap.run.path.display().to_string(),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-size",
                "Size",
                with_bytes(heap.run.file_bytes),
                p,
                &mono,
                cx,
            ))
            .child(fact("f-stage", "Stage", stage, p, &mono, cx))
            .child(fact(
                "f-objects",
                "All objects",
                format!(
                    "{} objects, {}",
                    group_digits(counts.objects),
                    bytes(counts.total_bytes)
                ),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-reachable",
                "Reachable",
                match (counts.reachable_objects, counts.reachable_bytes) {
                    (Some(n), Some(b)) => format!("{} objects, {}", group_digits(n), bytes(b)),
                    _ => waiting(),
                },
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-threads",
                "Threads",
                group_digits(counts.threads),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-index",
                "Index",
                heap.run
                    .index_dir
                    .as_ref()
                    .map_or_else(|| "in memory".into(), |d| d.display().to_string()),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-index-size",
                "Index size",
                heap.run
                    .index_bytes
                    .map_or_else(|| "n/a".into(), with_bytes),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-refs",
                "References",
                format!(
                    "{} outbound, {} inbound from reachable objects",
                    group_digits(counts.outbound_edges),
                    counts.inbound_edges.map_or_else(waiting, group_digits)
                ),
                p,
                &mono,
                cx,
            ))
            .child(fact(
                "f-memory",
                "App memory",
                format!(
                    "{} allocated, {} of mapped files, {} at the peak",
                    mem.anon.map_or_else(|| "n/a".into(), bytes),
                    mem.file.map_or_else(|| "n/a".into(), bytes),
                    mem.peak.map_or_else(|| "n/a".into(), bytes)
                ),
                p,
                &mono,
                cx,
            ))
    }

    /// The JVM's version, vendor and arguments (folded).
    fn jvm(&self, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let unknown = || "not in the dump".to_owned();
        let jvm = self.jvm.clone();
        let args_open = self.show_args;
        v_flex()
            .gap(px(sp::XS))
            .when_some(jvm.clone(), |d, j| {
                let vm = match (&j.vm_name, &j.vm_version) {
                    (Some(n), Some(v)) => format!("{n} {v}"),
                    (Some(n), None) => n.clone(),
                    (None, Some(v)) => v.clone(),
                    (None, None) => unknown(),
                };
                d.child(fact(
                    "j-version",
                    "Java version",
                    j.java_version.clone().unwrap_or_else(unknown),
                    p,
                    &mono,
                    cx,
                ))
                .child(fact("j-vm", "VM", vm, p, &mono, cx))
                .child(fact(
                    "j-vendor",
                    "Vendor",
                    j.vendor.clone().unwrap_or_else(unknown),
                    p,
                    &mono,
                    cx,
                ))
            })
            .when(jvm.is_none(), |d| {
                d.child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_faint)
                        .child("Reading the system properties\u{2026}"),
                )
            })
            .when_some(jvm.map(|j| j.arguments), |d, args| match args {
                None => d.child(fact(
                    "j-args",
                    "JVM arguments",
                    "not in the dump (nothing asked for them before it was written)".into(),
                    p,
                    &mono,
                    cx,
                )),
                Some(args) => d
                    .child(
                        h_flex()
                            .id("jvm-args")
                            .h(px(22.))
                            .gap(px(sp::S))
                            .cursor_pointer()
                            .text_size(px(TEXT_MD))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_args = !this.show_args;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if args_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(14.))
                                .text_color(p.text_faint),
                            )
                            .child(
                                div()
                                    .text_color(p.text_muted)
                                    .child(format!("{} JVM arguments", args.len())),
                            ),
                    )
                    .when(args_open, |d| {
                        d.children(args.into_iter().enumerate().map(|(i, a)| {
                            div()
                                .id(("jvm-arg", i))
                                .pl(px(sp::XL + sp::S))
                                .text_size(px(TEXT_SM))
                                .font_family(mono.clone())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(a)
                        }))
                    }),
            })
    }

    /// How long each step of indexing took.
    fn times(&self, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let heap = self.state.read(cx).heap.clone();
        let times: Vec<(String, f64)> = heap
            .run
            .graph_times
            .iter()
            .chain(&heap.run.full_times)
            .map(|(s, t)| (s.replace('_', " "), *t))
            .collect();
        let total_s: f64 = times.iter().map(|t| t.1).sum();
        let built_now = heap.run.built_graph || heap.run.built_full;
        v_flex()
            .gap(px(sp::XS))
            .child(
                div()
                    .text_size(px(TEXT_MD))
                    .text_color(p.text_muted)
                    .pb(px(sp::XS))
                    .child(format!(
                        "Indexed {}: {} in all, opened in {}",
                        if built_now {
                            "this run"
                        } else {
                            "when the index was built"
                        },
                        seconds(total_s),
                        seconds(heap.run.open_seconds)
                    )),
            )
            .children(times.into_iter().map(|(s, t)| {
                h_flex()
                    .h(px(20.))
                    .gap(px(sp::XL))
                    .text_size(px(TEXT_SM))
                    .child(div().w(px(LABEL_W)).text_color(p.text_muted).child(s))
                    .child(div().font_family(mono.clone()).child(seconds(t)))
            }))
    }
}

impl OverviewView {
    /// Scrolls the page so that `b` (in the window) is on screen; nothing when it already is.
    pub(crate) fn scroll_into_view(&self, b: Bounds<Pixels>, cx: &mut Context<Self>) {
        let view = self.scroll.bounds();
        let dy = if b.top() < view.top() || b.size.height > view.size.height {
            b.top() - view.top()
        } else if b.bottom() > view.bottom() {
            b.bottom() - view.bottom()
        } else {
            return;
        };
        let mut off = self.scroll.offset();
        let max = f32::from(self.scroll.max_offset().y);
        off.y = px((f32::from(off.y) - f32::from(dy)).clamp(-max, 0.));
        self.scroll.set_offset(off);
        cx.notify();
    }
}

impl Render for OverviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let probe = self.probe.clone();
        let probing = probe.borrow().on;
        let scroll = self.scroll.clone();
        let details = self.section(Section::Details, |cx| self.details(cx), cx);
        let biggest = self.section(Section::Biggest, |cx| self.biggest(window, cx), cx);
        let column = |this: &Self, s: Section, cx: &mut Context<Self>| {
            this.section(s, |cx| this.links(s, cx), cx)
                .flex_1()
                .min_w(px(COLUMN_MIN_W))
        };
        let columns = h_flex()
            .flex_wrap()
            .items_start()
            .gap_x(px(sp::XL))
            .gap_y(px(sp::L))
            .child(column(self, Section::Actions, cx))
            .child(column(self, Section::Reports, cx))
            .child(column(self, Section::Explore, cx));
        let classes = self.section(Section::Classes, |cx| self.classes(cx), cx);
        let dump = self.section(Section::Dump, |cx| self.dump(cx), cx);
        let jvm = self.section(Section::Jvm, |cx| self.jvm(cx), cx);
        let times = self.section(Section::Times, |cx| self.times(cx), cx);
        div()
            .id("overview")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, window, cx| {
                // Tab and Shift+Tab go through the headers, the chart and the links.
                if e.keystroke.key == "tab" {
                    if e.keystroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(
                v_flex()
                    .max_w(px(PAGE_W))
                    .px(px(sp::XXL))
                    .py(px(sp::XL))
                    .gap(px(sp::L))
                    .when(probing, |d| {
                        d.on_children_prepainted(move |b, _, _| {
                            let mut pr = probe.borrow_mut();
                            pr.content = b.iter().copied().reduce(|a, b| a.union(&b));
                            pr.view = Some(scroll.bounds());
                        })
                    })
                    .child(details)
                    .child(biggest)
                    .child(columns)
                    .child(classes)
                    .child(dump)
                    .child(jvm)
                    .child(times),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_read_in_a_few_characters() {
        assert_eq!(compact(402), "402");
        assert_eq!(compact(27_500), "27.5k");
        assert_eq!(compact(181_600_000), "181.6M");
    }

    #[test]
    fn the_first_sections_are_open() {
        let open = Section::default_open();
        for s in Section::ALL {
            let want = matches!(
                s,
                Section::Details
                    | Section::Biggest
                    | Section::Actions
                    | Section::Reports
                    | Section::Explore
            );
            assert_eq!(open & s.bit() != 0, want, "{s:?}");
        }
    }

    #[test]
    fn links_go_to_views_with_a_stage_they_can_wait_for() {
        for s in Section::ALL {
            for l in links_of(s) {
                if let LinkTo::View(k) = l.to {
                    assert!(spec(k).group.is_some(), "{k:?} is not in the sidebar");
                }
            }
        }
    }
}

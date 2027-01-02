//! A view over one engine summary ([`Records`]): built through the dump's data (off the UI
//! thread, or on a server) when the tab opens (and again when the full stage arrives, for views
//! that show its sizes), then a table, with the summary's headline figures above it. A view may
//! offer several modes (the collections view: by size, fill ratio, map collisions), one build
//! each. Every summary view is a [`SummaryKind`] (its build function) and a registry entry.
//!
//! The view shows its frame (the mode switch and the table's place) at once and a progress
//! state where the table goes while it computes. When the full stage arrives the summary is
//! computed again; a table built here keeps its scroll, selection, sort and expanded rows, one
//! on a server is replaced by the new tree, in the table's sort.

use std::rc::Rc;
use std::sync::Arc;
use web_time::Instant;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use serde::{Deserialize, Serialize};

use crate::adapter::Heap;
use crate::data::TreeSrc;
use crate::format::seconds;
use crate::records::Records;
use crate::remote::FromTreeSpec;
use crate::remote::proto::TreeKind;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::registry::Arg;
use crate::ui::style::{StateTone, TEXT_SM, centred_state, pal, sp};
use crate::ui::tree_table::{TreeModel, TreeSource as _};
use crate::ui::views::{
    Figure, Work, chip, collections, compare, figures, strings, summaries, toolbar,
};
use crate::ui::vtable::{Anchor, ObjectAction, TableModel as _, VTable};

pub(crate) type RecTable = VTable<TreeModel<Records>>;

/// A summary's rows and the line its table's footer shows.
pub(crate) struct Built {
    pub records: Records,
    pub status: String,
    /// What Enter and a double click do on a row (inspecting its object by default).
    pub default_action: Option<ObjectAction>,
    /// Headline figures above the table (empty: none).
    pub figures: Vec<Figure>,
    /// Shown instead of the table, when the summary does not apply: a title and why.
    pub instead: Option<(String, String)>,
}

impl Built {
    pub(crate) fn new(records: Records, status: String) -> Self {
        Self {
            records,
            status,
            default_action: None,
            figures: Vec::new(),
            instead: None,
        }
    }

    pub(crate) fn action(mut self, a: ObjectAction) -> Self {
        self.default_action = Some(a);
        self
    }

    pub(crate) fn figures(mut self, f: Vec<Figure>) -> Self {
        self.figures = f;
        self
    }

    /// The rows, carrying what else the build said and that it took `seconds`.
    fn into_records(self, seconds: f64) -> Records {
        let info = SummaryInfo {
            status: self.status,
            default_action: self.default_action,
            figures: self.figures,
            instead: self.instead,
            seconds,
            error: None,
        };
        self.records.with_facts(info)
    }
}

/// What a summary tree is built from: the summary, what its view was opened for, the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SummarySpec {
    pub kind: SummaryKind,
    pub arg: Arg,
    pub mode: usize,
}

/// What a summary view shows besides the rows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SummaryInfo {
    /// The table footer's line (without the time the build took).
    pub status: String,
    /// What Enter and a double click do on a row (`None`: inspecting its object).
    pub default_action: Option<ObjectAction>,
    /// Headline figures above the table (empty: none).
    pub figures: Vec<Figure>,
    /// Shown instead of the table: a title and why.
    pub instead: Option<(String, String)>,
    /// How long the build took.
    pub seconds: f64,
    /// Why the build failed (the rows are then empty).
    pub error: Option<String>,
}

impl FromTreeSpec for Records {
    const KIND: TreeKind = TreeKind::Summary;
    type Spec = SummarySpec;
    type Info = SummaryInfo;

    fn build(heap: &Arc<Heap>, spec: &SummarySpec) -> Self {
        let t = Instant::now();
        match spec.kind.build()(heap, spec.arg, spec.mode) {
            Ok(b) => b.into_records(t.elapsed().as_secs_f64()),
            Err(e) => failed(heap, t, e),
        }
    }

    fn info(&self) -> SummaryInfo {
        self.facts().clone()
    }
}

/// No rows, for a build over `heap` started at `t` that failed with `e`.
fn failed(heap: &Arc<Heap>, t: Instant, e: String) -> Records {
    Records::list(Arc::clone(heap), Vec::new(), Vec::new(), 0).with_facts(SummaryInfo {
        seconds: t.elapsed().as_secs_f64(),
        error: Some(e),
        ..SummaryInfo::default()
    })
}

/// Computes a summary (on the background executor) in a mode (an index into the view's modes;
/// 0 for views with one).
pub(crate) type Build = fn(&Arc<Heap>, Arg, usize) -> Result<Built, String>;

/// The summaries a summary view computes over one dump, named so a server can build them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SummaryKind {
    GcRoots,
    ClassLoaders,
    DuplicateClasses,
    TopConsumers,
    BigDrops,
    RetainedSet,
    ImmediateDominators,
    Collections,
    Arrays,
    DuplicateStrings,
    CharWaste,
}

impl SummaryKind {
    /// The function that computes this summary.
    pub(crate) fn build(self) -> Build {
        match self {
            Self::GcRoots => summaries::build_gc_roots,
            Self::ClassLoaders => summaries::build_class_loaders,
            Self::DuplicateClasses => summaries::build_duplicate_classes,
            Self::TopConsumers => summaries::build_top_consumers,
            Self::BigDrops => summaries::build_big_drops,
            Self::RetainedSet => summaries::build_retained_set,
            Self::ImmediateDominators => summaries::build_immediate_dominators,
            Self::Collections => collections::build_collections,
            Self::Arrays => collections::build_arrays,
            Self::DuplicateStrings => strings::build_duplicates,
            Self::CharWaste => strings::build_char_waste,
        }
    }
}

/// What a comparison view asks for: its mode, the name filter and whether unchanged rows go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiffAsk {
    pub mode: usize,
    /// A regular expression the names must contain a match of (empty: all).
    pub filter: String,
    pub changed_only: bool,
}

/// Computes a comparison of the baseline (first) and the dump open (second).
pub(crate) type BuildDiff = fn(&Arc<Heap>, &Arc<Heap>, &DiffAsk) -> Result<Built, String>;

/// The comparisons a comparison view computes, named so a server can build them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DiffKind {
    Histogram,
    Dominators,
    Threads,
}

impl DiffKind {
    /// The function that computes this comparison.
    pub(crate) fn build(self) -> BuildDiff {
        match self {
            Self::Histogram => compare::build_histogram_diff,
            Self::Dominators => compare::build_dominator_diff,
            Self::Threads => compare::build_thread_diff,
        }
    }
}

/// Why a comparison cannot be built.
pub(crate) const NO_BASELINE: &str = "No baseline is open: compare with another dump first";

/// What a comparison tree is built from: the comparison and what its view asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiffSpec {
    pub kind: DiffKind,
    pub ask: DiffAsk,
}

impl DiffSpec {
    /// The comparison of `baseline` with `heap`; a failure is in the rows' facts.
    pub(crate) fn build(&self, baseline: &Arc<Heap>, heap: &Arc<Heap>) -> Records {
        let t = Instant::now();
        match self.kind.build()(baseline, heap, &self.ask) {
            Ok(b) => b.into_records(t.elapsed().as_secs_f64()),
            Err(e) => failed(heap, t, e),
        }
    }
}

/// How a summary view computes its rows.
#[derive(Clone, Copy)]
pub(crate) enum Builder {
    One(SummaryKind),
    /// Over the baseline and the dump open; `bool`: it offers the filter and "changed only".
    Two(DiffKind, bool),
}

/// What the table shows, once built.
pub(crate) struct Shown {
    pub table: Entity<RecTable>,
    pub figures: Vec<Figure>,
    pub instead: Option<(String, String)>,
}

pub(crate) struct SummaryView {
    state: Entity<DumpState>,
    pub table: Work<Shown>,
    what: &'static str,
    arg: Arg,
    build: Builder,
    /// The comparison's name filter (comparisons that offer one).
    pub filter: Option<Entity<InputState>>,
    pub changed_only: bool,
    _filter_sub: Option<Subscription>,
    /// The modes' labels (none or one: no switch).
    modes: &'static [&'static str],
    pub mode: usize,
    /// Bumped by each build: a build's result replaces the table only if it is the last one.
    generation: u64,
    /// A build in flight whose result refreshes the table shown (the full stage arrived).
    pub refreshing: bool,
}

/// Opens a summary view: `what` is what its waiting state says it computes.
pub(crate) fn open_with(
    state: &Entity<DumpState>,
    arg: Arg,
    what: &'static str,
    kind: SummaryKind,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_modes(state, arg, what, kind, &[], cx)
}

/// Opens a summary view with a mode switch.
pub(crate) fn open_modes(
    state: &Entity<DumpState>,
    arg: Arg,
    what: &'static str,
    kind: SummaryKind,
    modes: &'static [&'static str],
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let mut v = SummaryView {
            state,
            table: Work::running(what),
            what,
            arg,
            build: Builder::One(kind),
            filter: None,
            changed_only: false,
            _filter_sub: None,
            modes,
            mode: 0,
            generation: 0,
            refreshing: false,
        };
        v.start(false, cx);
        v
    }))
}

/// Opens a comparison view: the baseline against the dump open.
pub(crate) fn open_diff(
    state: &Entity<DumpState>,
    what: &'static str,
    kind: DiffKind,
    modes: &'static [&'static str],
    options: bool,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let (filter, sub) = if options {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("A regular expression found in the names (Enter applies)")
            });
            let sub = cx.subscribe(&input, |this: &mut SummaryView, _, e: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = e {
                    this.rebuild(cx);
                }
            });
            (Some(input), Some(sub))
        } else {
            (None, None)
        };
        let mut v = SummaryView {
            state,
            table: Work::running(what),
            what,
            arg: Arg::None,
            build: Builder::Two(kind, options),
            filter,
            changed_only: options,
            _filter_sub: sub,
            modes,
            mode: 0,
            generation: 0,
            refreshing: false,
        };
        v.start(false, cx);
        v
    }))
}

impl SummaryView {
    /// Computes the summary again from the start (an option changed).
    pub(crate) fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.table = Work::running(self.what);
        self.start(false, cx);
    }

    pub(crate) fn set_changed_only(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.changed_only != on {
            self.changed_only = on;
            self.rebuild(cx);
        }
    }

    /// Builds the summary in the background; `refresh` keeps the table shown and updates it in
    /// place (same rows with more figures).
    fn start(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.generation += 1;
        self.refreshing = refresh;
        let generation = self.generation;
        let work = match self.build {
            Builder::One(kind) => {
                let spec = SummarySpec {
                    kind,
                    arg: self.arg,
                    mode: self.mode,
                };
                self.state.read(cx).data.tree::<Records>(spec, cx)
            }
            Builder::Two(kind, _) => {
                let ask = DiffAsk {
                    mode: self.mode,
                    filter: self
                        .filter
                        .as_ref()
                        .map_or_else(String::new, |f| f.read(cx).value().trim().to_owned()),
                    changed_only: self.changed_only,
                };
                self.state.read(cx).data.diff(kind, ask, cx)
            }
        };
        cx.spawn(async move |this, cx| {
            let r = work.await.and_then(|src| {
                let info = src.info()?;
                match info.error {
                    Some(e) => Err(e),
                    None => Ok((info, src)),
                }
            });
            let _ = this.update(cx, |this: &mut Self, cx| {
                if this.generation != generation {
                    return;
                }
                this.refreshing = false;
                this.arrived(r, refresh, cx);
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        cx.emit(BodyEvent::Changed);
        cx.notify();
    }

    fn arrived(
        &mut self,
        r: Result<(SummaryInfo, TreeSrc<Records>), String>,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        let (info, src) = match r {
            Ok(r) => r,
            Err(e) => {
                self.table = Work::Failed(e.into());
                return;
            }
        };
        let status: SharedString = format!("{}, in {}", info.status, seconds(info.seconds)).into();
        if refresh && let Work::Done(shown) = &mut self.table {
            shown.figures = info.figures;
            shown.instead = info.instead;
            shown.table.update(cx, |t, cx| {
                t.status = status;
                let sort = t.sort();
                t.mutate(Anchor::Keep, cx, |m, cx| match src {
                    TreeSrc::Direct(records) => {
                        let records = match sort {
                            Some((col, desc)) => {
                                records.sorted_by(col, desc).map_or(records, Arc::new)
                            }
                            None => records,
                        };
                        m.refresh_source(records, cx);
                    }
                    src => {
                        m.set_tree(src, cx);
                        if let Some((col, desc)) = sort
                            && m.sort_order() != sort
                        {
                            m.sort_by(col, desc, cx);
                        }
                    }
                });
            });
            return;
        }
        let table = cx.new(|cx| {
            let mut t = VTable::new(TreeModel::over(src), cx);
            t.status = status;
            if let Some(a) = info.default_action {
                t.default_action = a;
            }
            t
        });
        forward_objects(&table, cx).detach();
        self.table = Work::Done(Shown {
            table,
            figures: info.figures,
            instead: info.instead,
        });
    }

    /// Switches to mode `m`: the summary is computed again.
    pub(crate) fn set_mode(&mut self, m: usize, cx: &mut Context<Self>) {
        if m == self.mode || m >= self.modes.len() {
            return;
        }
        self.mode = m;
        self.table = Work::running(self.what);
        self.start(false, cx);
    }

    pub(crate) fn table_entity(&self) -> Option<&Entity<RecTable>> {
        self.table.done().map(|s| &s.table)
    }

    /// The mode shown.
    pub(crate) fn mode(&self) -> usize {
        self.mode
    }

    /// Once computed: whether an explanation shows instead of the table.
    pub(crate) fn explained(&self) -> Option<bool> {
        self.table.done().map(|s| s.instead.is_some())
    }
}

impl EventEmitter<BodyEvent> for SummaryView {}

impl Body for SummaryView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .filter(|s| s.instead.is_none())
            .map(|s| Rc::new(s.table.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        if self.refreshing {
            return Some(format!("{} with the retained sizes", self.what).into());
        }
        self.table.busy()
    }

    fn set_heap(&mut self, _heap: Arc<Heap>, _window: &mut Window, cx: &mut Context<Self>) {
        // The sizes of the full stage: the summary again, into the table shown.
        let refresh = self.table.done().is_some();
        if !refresh {
            self.table = Work::running(self.what);
        }
        self.start(refresh, cx);
    }
}

impl Render for SummaryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let options = matches!(self.build, Builder::Two(_, true));
        let modes = (self.modes.len() > 1 || options).then(|| {
            let chips = self.modes.iter().enumerate().map(|(i, &label)| {
                chip(("mode", i), label, self.mode == i, cx)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_mode(i, cx)))
            });
            let changed = self.changed_only;
            toolbar(cx)
                .when(self.modes.len() > 1, |d| {
                    d.child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .child("Show"),
                    )
                    .child(h_flex().gap(px(sp::XS)).children(chips))
                })
                .when_some(self.filter.clone(), |d, f| {
                    d.child(
                        div()
                            .w(px(360.))
                            .child(Input::new(&f).cleanable(true).small()),
                    )
                })
                .when(options, |d| {
                    d.child(chip("changed-only", "Changed only", changed, cx).on_click(
                        cx.listener(move |this, _, _, cx| this.set_changed_only(!changed, cx)),
                    ))
                })
        });
        let body = match &self.table {
            Work::Done(s) => {
                let main = match &s.instead {
                    Some((title, why)) => centred_state(
                        StateTone::Empty,
                        title.clone(),
                        Some(why.clone().into()),
                        None,
                        p,
                    )
                    .into_any_element(),
                    None => s.table.clone().into_any_element(),
                };
                v_flex()
                    .size_full()
                    .when(!s.figures.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .px(px(sp::L))
                                .py(px(sp::M))
                                .child(figures(&s.figures, cx)),
                        )
                    })
                    .child(div().flex_1().min_h_0().child(main))
                    .into_any_element()
            }
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        };
        v_flex()
            .size_full()
            .children(modes)
            .child(div().flex_1().min_h_0().child(body))
    }
}

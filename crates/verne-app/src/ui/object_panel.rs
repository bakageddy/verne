//! The object panel: what one object is (class, address, id, sizes, GC root), what it refers
//! to and what refers to it (two lazy trees labelled with fields and array indexes), the
//! shortest paths to it from GC roots, and its fields (the inspector). Any view that lists
//! objects fills it by reporting [`ObjectAction::Inspect`] or a selection; rows inside the
//! panel report their own actions, which the owner ([`crate::ui::main_view::MainView`]) turns
//! into navigation.
//!
//! Incoming references and paths need the full stage; until it is there their tabs say so,
//! and they fill in when [`ObjectPanel::set_heap`] brings it. The outgoing tree keeps its
//! expansions and scroll then (only its sizes fill in).

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _,
    checkbox::Checkbox,
    h_flex,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, Entity, EventEmitter, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Subscription, Window, div,
};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, percent};
use crate::inspector::Fields;
use crate::objects::{Dir, PathTree, RefTree, object_label, root_kinds_of};
use crate::platform;
use crate::ui::paged::PagedModel;
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, LayoutProbe, TableEvent, VTable};

pub(crate) type RefTable = VTable<TreeModel<RefTree>>;
pub(crate) type PathTable = VTable<TreeModel<PathTree>>;
pub(crate) type FieldTable = VTable<PagedModel<Fields>>;

/// The panel's tabs, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelTab {
    Outgoing,
    Incoming,
    Path,
    Fields,
}

impl PanelTab {
    pub(crate) const ALL: [Self; 4] = [Self::Outgoing, Self::Incoming, Self::Path, Self::Fields];

    fn label(self) -> &'static str {
        match self {
            Self::Outgoing => "Outgoing references",
            Self::Incoming => "Incoming references",
            Self::Path => "Paths from GC roots",
            Self::Fields => "Fields",
        }
    }
}

/// What the panel reports: an action on an object in one of its tables.
pub(crate) type PanelEvent = TableEvent;

/// Said where a view waits for the full stage.
pub(crate) const NEEDS_FULL: &str = "Computing dominators and retained sizes";

pub(crate) struct ObjectPanel {
    heap: Arc<Heap>,
    pub subject: Option<u32>,
    pub tab: PanelTab,
    pub outgoing: Option<Entity<RefTable>>,
    pub incoming: Option<Entity<RefTable>>,
    pub path: Option<Entity<PathTable>>,
    pub fields: Option<Entity<FieldTable>>,
    /// Follow weak, soft and phantom references in the path search.
    pub include_weak: bool,
    /// The path search in flight: `(subject, include_weak)`.
    pub path_pending: Option<(u32, bool)>,
    pub fields_pending: Option<u32>,
    /// The current step of the full stage, while it builds.
    pub full_step: Option<SharedString>,
    pub probe_out: Option<std::rc::Rc<std::cell::RefCell<LayoutProbe>>>,
    /// Where the weak-references toggle was last painted (the self-check clicks it).
    pub weak_toggle: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    subs: Vec<Subscription>,
    path_sub: Option<Subscription>,
    fields_sub: Option<Subscription>,
}

impl EventEmitter<PanelEvent> for ObjectPanel {}

impl ObjectPanel {
    pub(crate) fn new(heap: Arc<Heap>) -> Self {
        Self {
            heap,
            subject: None,
            tab: PanelTab::Outgoing,
            outgoing: None,
            incoming: None,
            path: None,
            fields: None,
            include_weak: false,
            path_pending: None,
            fields_pending: None,
            full_step: None,
            probe_out: None,
            weak_toggle: std::rc::Rc::default(),
            subs: Vec::new(),
            path_sub: None,
            fields_sub: None,
        }
    }

    /// Swaps in the full stage: the outgoing tree keeps its place, the rest is read again.
    pub(crate) fn set_heap(&mut self, heap: Arc<Heap>, cx: &mut Context<Self>) {
        self.heap = heap;
        self.full_step = None;
        let Some(id) = self.subject else { return };
        if let Some(out) = &self.outgoing {
            let src = Arc::new(RefTree::new(self.heap.clone(), id, Dir::Outgoing));
            out.update(cx, |t, cx| {
                t.mutate(Anchor::Keep, cx, |m, _| m.set_source(src));
            });
        }
        let inc = self.ref_table(id, Dir::Incoming, cx);
        self.incoming = Some(inc);
        self.path = None;
        self.path_pending = None;
        self.fields = None;
        self.fields_pending = None;
        self.load_tab(cx);
        cx.notify();
    }

    fn ref_table(&mut self, id: u32, dir: Dir, cx: &mut Context<Self>) -> Entity<RefTable> {
        let src = Arc::new(RefTree::new(self.heap.clone(), id, dir));
        let t = cx.new(|cx| VTable::new(TreeModel::new(src), cx));
        self.subs
            .push(cx.subscribe(&t, |_, _, e: &TableEvent, cx| cx.emit(*e)));
        t
    }

    /// Shows `id`: new reference trees (their first level is read in place, so this is cheap
    /// for any object) and whatever the open tab needs.
    pub(crate) fn show(&mut self, id: u32, cx: &mut Context<Self>) {
        if self.subject == Some(id) {
            return;
        }
        self.subject = Some(id);
        self.subs.clear();
        let out = self.ref_table(id, Dir::Outgoing, cx);
        let inc = self.ref_table(id, Dir::Incoming, cx);
        if let Some(p) = &self.probe_out {
            out.update(cx, |t, _| t.probe = Some(p.clone()));
        }
        self.outgoing = Some(out);
        self.incoming = Some(inc);
        self.path = None;
        self.path_pending = None;
        self.fields = None;
        self.fields_pending = None;
        self.load_tab(cx);
        cx.notify();
    }

    pub(crate) fn set_tab(&mut self, tab: PanelTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.load_tab(cx);
        cx.notify();
    }

    /// Starts what the open tab shows, if it is not there.
    fn load_tab(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            PanelTab::Path if self.path.is_none() => self.find_path(cx),
            PanelTab::Fields if self.fields.is_none() => self.inspect(cx),
            _ => {}
        }
    }

    pub(crate) fn set_include_weak(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.include_weak == on {
            return;
        }
        self.include_weak = on;
        self.path = None;
        self.path_pending = None;
        if self.tab == PanelTab::Path {
            self.find_path(cx);
        }
        cx.notify();
    }

    /// The table of the open tab.
    pub(crate) fn focus_table(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = match self.tab {
            PanelTab::Outgoing => self.outgoing.as_ref().map(|t| t.read(cx).focus.clone()),
            PanelTab::Incoming => self.incoming.as_ref().map(|t| t.read(cx).focus.clone()),
            PanelTab::Path => self.path.as_ref().map(|t| t.read(cx).focus.clone()),
            PanelTab::Fields => self.fields.as_ref().map(|t| t.read(cx).focus.clone()),
        };
        if let Some(f) = focus {
            f.focus(window, cx);
        }
    }

    /// Searches the paths from GC roots to the subject in the background.
    fn find_path(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        if !self.heap.has_full() {
            return;
        }
        let key = (id, self.include_weak);
        if self.path_pending == Some(key) {
            return;
        }
        self.path_pending = Some(key);
        let heap = self.heap.clone();
        let work = platform::background(cx, move || PathTree::find(&heap, key.0, key.1));
        cx.spawn(async move |this, cx| {
            let path = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                if this.path_pending != Some((path.object, path.include_weak)) {
                    return; // the subject or the toggle changed while searching
                }
                this.path_pending = None;
                let mut chain = path.first_path();
                chain.truncate(crate::objects::REVEAL_LEVELS);
                let status: SharedString = path.status_text().into();
                let table = cx.new(|cx| VTable::new(TreeModel::new(path), cx));
                this.path_sub = Some(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                table.update(cx, |t, cx| {
                    t.status = status;
                    if !chain.is_empty() {
                        t.reveal(chain, cx);
                    }
                });
                this.path = Some(table);
                cx.notify();
            });
        })
        .detach();
    }

    /// Reads the subject's fields in the background.
    fn inspect(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        if self.fields_pending == Some(id) {
            return;
        }
        self.fields_pending = Some(id);
        let heap = self.heap.clone();
        let work = platform::background(cx, move || Fields::build(heap, id));
        cx.spawn(async move |this, cx| {
            let fields = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                if this.fields_pending != Some(fields.object) {
                    return;
                }
                this.fields_pending = None;
                let status: SharedString = match (&fields.error, fields.length) {
                    (Some(e), _) => format!("Cannot read the object: {e}").into(),
                    (None, 0) => SharedString::default(),
                    (None, n) => format!(
                        "{} elements of type {}",
                        group_digits(n),
                        fields.element_type
                    )
                    .into(),
                };
                let table = cx.new(|cx| VTable::new(PagedModel::new(fields), cx));
                this.fields_sub =
                    Some(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                table.update(cx, |t, _| t.status = status);
                this.fields = Some(table);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_summary(&self, id: u32, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let h = &self.heap;
        let retained = h.has_full().then(|| h.retained(id));
        let roots = root_kinds_of(h, id);
        let (label, address) = h
            .with(|q| {
                (
                    object_label(q, id, crate::objects::ROW_STRING_CHARS),
                    q.index.address_of(id).unwrap_or(0),
                )
            })
            .unwrap_or_else(|_| (format!("object {id}"), 0));
        let fact = |k: &'static str, v: String| {
            h_flex()
                .gap_2()
                .child(div().text_color(theme.muted_foreground).child(k))
                .child(div().font_family(theme.mono_font_family.clone()).child(v))
        };
        v_flex()
            .px_2()
            .py_1()
            .gap_1()
            .text_sm()
            .child(
                div()
                    .font_weight(gpui_kit::FontWeight::BOLD)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(label),
            )
            .child(
                h_flex()
                    .gap_6()
                    .flex_wrap()
                    .child(fact("id", id.to_string()))
                    .child(fact("address", format!("{address:#x}")))
                    .child(fact("shallow", group_digits(h.shallow(id))))
                    .child(fact(
                        "retained",
                        retained.map_or_else(
                            || "\u{2026}".to_owned(),
                            |r| format!("{} ({})", group_digits(r), bytes(r)),
                        ),
                    ))
                    .child(fact(
                        "of reachable",
                        retained.map_or_else(String::new, |r| percent(r, h.reachable_bytes())),
                    ))
                    .child(fact(
                        "GC root",
                        if roots.is_empty() { "no".into() } else { roots },
                    )),
            )
            .into_any_element()
    }

    fn waiting(&self, what: &str, cx: &mut Context<Self>) -> AnyElement {
        let step = self
            .full_step
            .as_ref()
            .map_or_else(String::new, |s| format!(" ({s})"));
        div()
            .p_4()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(format!(
                "{NEEDS_FULL}{step}\u{2026} {what} appear when they are ready."
            ))
            .into_any_element()
    }

    fn render_path(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.heap.has_full() {
            return self.waiting("Paths from GC roots", cx);
        }
        let toggle = self.weak_toggle.clone();
        let body = match &self.path {
            Some(t) => t.clone().into_any_element(),
            None => div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Searching the shortest paths from GC roots\u{2026}")
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .on_prepaint(move |b, _, _| toggle.set(Some(b)))
                    .child(
                        Checkbox::new("include-weak")
                            .label("Include weak, soft and phantom references")
                            .checked(self.include_weak)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.set_include_weak(*on, cx);
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

impl Render for ObjectPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let Some(id) = self.subject else {
            return div()
                .size_full()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Select an object to see its references, its fields and its paths from GC roots.")
                .into_any_element();
        };
        let ix = PanelTab::ALL
            .iter()
            .position(|t| *t == self.tab)
            .unwrap_or(0);
        let body: AnyElement = match self.tab {
            PanelTab::Outgoing => self
                .outgoing
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            PanelTab::Incoming if !self.heap.has_full() => self.waiting("Incoming references", cx),
            PanelTab::Incoming => self
                .incoming
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            PanelTab::Path => self.render_path(cx),
            PanelTab::Fields => match &self.fields {
                Some(t) => t.clone().into_any_element(),
                None => div()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Reading the object\u{2026}")
                    .into_any_element(),
            },
        };
        v_flex()
            .size_full()
            .border_t_1()
            .border_color(theme.border)
            .child(self.render_summary(id, cx))
            .child(
                TabBar::new("panel-tabs")
                    .selected_index(ix)
                    .children(PanelTab::ALL.map(|t| Tab::new().label(t.label())))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some(&t) = PanelTab::ALL.get(*ix) {
                            this.set_tab(t, cx);
                        }
                    })),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

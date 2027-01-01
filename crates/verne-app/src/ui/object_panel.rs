//! The object panel: what one object is (class, address, id, sizes, GC root), what it refers
//! to and what refers to it (two lazy trees read in place from the index), and the shortest
//! path to it from a GC root. Any view that lists objects fills it by reporting
//! [`ObjectAction::Inspect`] or a selection; rows inside the panel report their own actions,
//! which the owner ([`crate::ui::main_view::MainView`]) turns into navigation.
//!
//! The field values of the object (an inspector) come later, from the object-decoding API
//! being reworked elsewhere: [`PanelTab::Fields`] is their place.

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, Window, div,
};
use verne_engine::ThreadNames;

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, percent};
use crate::objects::{Dir, GcPath, PathQuery, RefTree, object_name, root_kinds_of};
use crate::platform;
use crate::ui::paged::PagedModel;
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, LayoutProbe, TableEvent, VTable};

pub(crate) type RefTable = VTable<TreeModel<RefTree>>;
pub(crate) type PathTable = VTable<PagedModel<GcPath>>;

/// The panel's tabs, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelTab {
    Outgoing,
    Incoming,
    Path,
    /// Field values: not built yet (see the module docs).
    Fields,
}

impl PanelTab {
    pub(crate) const ALL: [Self; 4] = [Self::Outgoing, Self::Incoming, Self::Path, Self::Fields];

    fn label(self) -> &'static str {
        match self {
            Self::Outgoing => "Outgoing references",
            Self::Incoming => "Incoming references",
            Self::Path => "Path to GC roots",
            Self::Fields => "Fields",
        }
    }
}

/// What the panel reports: an action on an object in one of its tables.
pub(crate) type PanelEvent = TableEvent;

pub(crate) struct ObjectPanel {
    heap: Arc<Heap>,
    /// Thread names for the path view (`none` until the leak report has read them).
    names: Arc<ThreadNames>,
    pub subject: Option<u32>,
    pub tab: PanelTab,
    pub outgoing: Option<Entity<RefTable>>,
    pub incoming: Option<Entity<RefTable>>,
    pub path: Option<Entity<PathTable>>,
    /// The path search in flight, for the subject it was started for.
    pub path_pending: Option<u32>,
    pub probe_out: Option<std::rc::Rc<std::cell::RefCell<LayoutProbe>>>,
    subs: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for ObjectPanel {}

impl ObjectPanel {
    pub(crate) fn new(heap: Arc<Heap>) -> Self {
        Self {
            heap,
            names: Arc::new(ThreadNames::none()),
            subject: None,
            tab: PanelTab::Outgoing,
            outgoing: None,
            incoming: None,
            path: None,
            path_pending: None,
            probe_out: None,
            subs: Vec::new(),
        }
    }

    pub(crate) fn set_names(&mut self, names: Arc<ThreadNames>) {
        self.names = names;
    }

    /// Shows `id`: new reference trees (their first level is read in place, so this is cheap
    /// for any object) and, when the path tab is open, a new path search.
    pub(crate) fn show(&mut self, id: u32, cx: &mut Context<Self>) {
        if self.subject == Some(id) {
            return;
        }
        self.subject = Some(id);
        self.subs.clear();
        let mk = |dir: Dir, cx: &mut Context<Self>| {
            let src = Arc::new(RefTree {
                heap: self.heap.clone(),
                subject: id,
                dir,
            });
            cx.new(|cx| VTable::new(TreeModel::new(src), cx))
        };
        let out = mk(Dir::Outgoing, cx);
        let inc = mk(Dir::Incoming, cx);
        if let Some(p) = &self.probe_out {
            out.update(cx, |t, _| t.probe = Some(p.clone()));
        }
        self.subs
            .push(cx.subscribe(&out, |_, _, e: &TableEvent, cx| cx.emit(*e)));
        self.subs
            .push(cx.subscribe(&inc, |_, _, e: &TableEvent, cx| cx.emit(*e)));
        self.outgoing = Some(out);
        self.incoming = Some(inc);
        self.path = None;
        self.path_pending = None;
        if self.tab == PanelTab::Path {
            self.find_path(cx);
        }
        cx.notify();
    }

    pub(crate) fn set_tab(&mut self, tab: PanelTab, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == PanelTab::Path && self.path.is_none() {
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
            PanelTab::Fields => None,
        };
        if let Some(f) = focus {
            f.focus(window, cx);
        }
    }

    /// Searches the shortest path from a GC root to the subject in the background.
    fn find_path(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        if self.path_pending == Some(id) {
            return;
        }
        self.path_pending = Some(id);
        let (heap, names) = (self.heap.clone(), self.names.clone());
        let work = platform::background(cx, move || GcPath::find(heap, &names, PathQuery::new(id)));
        cx.spawn(async move |this, cx| {
            let path = Arc::new(work.await);
            let _ = this.update(cx, |this, cx| {
                if this.subject != Some(path.query.object) {
                    return; // the subject changed while searching
                }
                this.path_pending = None;
                let table = cx.new(|cx| VTable::new(PagedModel::new(path.clone()), cx));
                this.subs
                    .push(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                table.update(cx, |t, cx| {
                    t.mutate(Anchor::Top, cx, |_, _| ());
                    t.status = path.status_text().into();
                });
                this.path = Some(table);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_summary(&self, id: u32, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let h = &self.heap;
        let retained = h.retained(id);
        let roots = root_kinds_of(h, id);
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
                    .child(object_name(h, id)),
            )
            .child(
                h_flex()
                    .gap_6()
                    .flex_wrap()
                    .child(fact("id", id.to_string()))
                    .child(fact("address", format!("{:#x}", h.address(id))))
                    .child(fact("shallow", group_digits(h.shallow(id))))
                    .child(fact(
                        "retained",
                        format!("{} ({})", group_digits(retained), bytes(retained)),
                    ))
                    .child(fact("of reachable", percent(retained, h.reachable_bytes())))
                    .child(fact(
                        "GC root",
                        if roots.is_empty() { "no".into() } else { roots },
                    )),
            )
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
                .child("Select an object to see its references and its path to a GC root.")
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
            PanelTab::Incoming => self
                .incoming
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            PanelTab::Path => match &self.path {
                Some(t) => t.clone().into_any_element(),
                None => div()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Searching the shortest path from a GC root\u{2026}")
                    .into_any_element(),
            },
            PanelTab::Fields => div()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(
                    "Field values will appear here once the object-decoding API is ready.",
                ))
                .into_any_element(),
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

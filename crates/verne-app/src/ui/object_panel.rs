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

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, ElementExt as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, Entity, EventEmitter, FontWeight, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Subscription, Window, div, px,
};

use crate::contents::Contents;
use crate::data::{Data, Src, TreeSrc};
use crate::format::{bytes, group_digits, percent};
use crate::inspector::{Fields, FieldsInfo};
use crate::objects::{Dir, PathSpec, PathTree, RefSpec, RefTree};
use crate::remote::asks::{Header, ObjectHeader};
use crate::ui::paged::PagedModel;
use crate::ui::registry::ViewKind;
use crate::ui::style::{TEXT_MD, TEXT_SM, marker, name_runs, pal, sp};
use crate::ui::tree_table::TreeModel;
use crate::ui::vtable::{Anchor, LayoutProbe, ObjectAction, TableEvent, Target, VTable};

pub(crate) type RefTable = VTable<TreeModel<RefTree>>;
pub(crate) type PathTable = VTable<TreeModel<PathTree>>;
pub(crate) type FieldTable = VTable<PagedModel<Fields>>;
pub(crate) type ContentTable = VTable<PagedModel<Contents>>;

/// The panel's tabs, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelTab {
    Outgoing,
    Incoming,
    Path,
    Fields,
    /// A collection's members (offered only for collections verne reads).
    Contents,
}

impl PanelTab {
    pub(crate) const ALL: [Self; 5] = [
        Self::Outgoing,
        Self::Incoming,
        Self::Path,
        Self::Fields,
        Self::Contents,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Outgoing => "Outgoing references",
            Self::Incoming => "Incoming references",
            Self::Path => "Paths from GC roots",
            Self::Fields => "Fields",
            Self::Contents => "Contents",
        }
    }
}

/// What the panel reports: an action on an object in one of its tables.
pub(crate) type PanelEvent = TableEvent;

/// The header's close button was clicked. An event of its own rather than a
/// [`TableEvent`] variant, which every table of the app would then have to handle.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClosePanel;

/// Said where a view waits for the full stage.
pub(crate) const NEEDS_FULL: &str = "Computing dominators and retained sizes";

pub(crate) struct ObjectPanel {
    /// What the panel reads.
    data: Data,
    /// Whether the dump has the full stage (the header's actions that need it).
    full: bool,
    pub subject: Option<u32>,
    /// What the header shows of the subject: `(subject, answer)`, once it arrives.
    header: Option<(u32, Header)>,
    /// Bumped by each header question: only the last one's answer is kept.
    header_gen: u64,
    /// Bumped when the reference trees are asked for again: only the last ones are kept.
    refs_gen: u64,
    pub tab: PanelTab,
    pub outgoing: Option<Entity<RefTable>>,
    pub incoming: Option<Entity<RefTable>>,
    pub path: Option<Entity<PathTable>>,
    pub fields: Option<Entity<FieldTable>>,
    /// The subject's members, when it is a collection.
    pub contents: Option<Entity<ContentTable>>,
    /// The collection read in the background: its id.
    pub contents_pending: Option<u32>,
    pub contents_summary: SharedString,
    /// Follow weak, soft and phantom references in the path search.
    pub include_weak: bool,
    /// The path search in flight: `(subject, include_weak)`.
    pub path_pending: Option<(u32, bool)>,
    pub fields_pending: Option<u32>,
    /// What the Fields tab shows first: an array's length and type, or how many fields.
    pub fields_summary: SharedString,
    /// The current step of the full stage, while it builds.
    pub full_step: Option<SharedString>,
    pub probe_out: Option<std::rc::Rc<std::cell::RefCell<LayoutProbe>>>,
    /// Where the weak-references toggle was last painted (the self-check clicks it).
    pub weak_toggle: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    subs: Vec<Subscription>,
    path_sub: Option<Subscription>,
    fields_sub: Option<Subscription>,
    contents_sub: Option<Subscription>,
}

impl EventEmitter<PanelEvent> for ObjectPanel {}
impl EventEmitter<ClosePanel> for ObjectPanel {}

impl ObjectPanel {
    pub(crate) fn new(data: Data, full: bool) -> Self {
        Self {
            data,
            full,
            subject: None,
            header: None,
            header_gen: 0,
            refs_gen: 0,
            tab: PanelTab::Outgoing,
            outgoing: None,
            incoming: None,
            path: None,
            fields: None,
            contents: None,
            contents_pending: None,
            contents_summary: SharedString::default(),
            include_weak: false,
            path_pending: None,
            fields_pending: None,
            fields_summary: SharedString::default(),
            full_step: None,
            probe_out: None,
            weak_toggle: std::rc::Rc::default(),
            subs: Vec::new(),
            path_sub: None,
            fields_sub: None,
            contents_sub: None,
        }
    }

    /// Swaps in the full stage: the outgoing tree keeps its place, the rest is read again.
    pub(crate) fn set_heap(&mut self, data: Data, full: bool, cx: &mut Context<Self>) {
        self.data = data;
        self.full = full;
        self.full_step = None;
        let Some(id) = self.subject else { return };
        self.ask_header(cx);
        self.refs_gen += 1;
        if let Some(out) = self.outgoing.clone() {
            match &self.data {
                Data::Direct(heap, _) => {
                    let src = Arc::new(RefTree::new(Arc::clone(heap), id, Dir::Outgoing));
                    out.update(cx, |t, cx| {
                        t.mutate(Anchor::Keep, cx, |m, _| m.set_source(src));
                    });
                }
                // The tree shown stays until the new one arrives.
                Data::Remote { .. } => self.open_refs(&out, id, Dir::Outgoing, cx),
            }
        }
        let inc = self.ref_table(id, Dir::Incoming, cx);
        self.incoming = Some(inc);
        self.path = None;
        self.path_pending = None;
        self.fields = None;
        self.fields_pending = None;
        // Read again with the new stage (the old one's index is let go).
        self.contents = None;
        self.contents_pending = None;
        self.read_contents(cx);
        self.load_tab(cx);
        cx.notify();
    }

    /// A reference tree of `id`: built at once with the index here; a remote one is opened
    /// and replaces the columns when it arrives.
    fn ref_table(&mut self, id: u32, dir: Dir, cx: &mut Context<Self>) -> Entity<RefTable> {
        let src = match &self.data {
            Data::Direct(heap, _) => {
                TreeSrc::Direct(Arc::new(RefTree::new(Arc::clone(heap), id, dir)))
            }
            Data::Remote { .. } => TreeSrc::Pending(RefTree::column_specs(dir)),
        };
        let pending = matches!(src, TreeSrc::Pending(_));
        let t = cx.new(|cx| VTable::new(TreeModel::over(src), cx));
        self.subs
            .push(cx.subscribe(&t, |_, _, e: &TableEvent, cx| cx.emit(*e)));
        if pending {
            self.open_refs(&t, id, dir, cx);
        }
        t
    }

    /// Opens the reference tree of `id` and puts it in `table` when it arrives, unless the
    /// trees were asked for again meanwhile.
    fn open_refs(&self, table: &Entity<RefTable>, id: u32, dir: Dir, cx: &mut Context<Self>) {
        let generation = self.refs_gen;
        let work = self.data.tree::<RefTree>(RefSpec { subject: id, dir }, cx);
        let table = table.downgrade();
        cx.spawn(async move |this, cx| {
            let tree = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.refs_gen != generation {
                    return;
                }
                let _ = table.update(cx, |t, cx| match tree {
                    Ok(src) => {
                        t.columns = src.columns();
                        t.mutate(Anchor::Top, cx, |m, cx| m.set_tree(src, cx));
                    }
                    Err(e) => {
                        t.status = format!("Cannot list the references: {e}").into();
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// Shows `id`: new reference trees (their first level is read in place, so this is cheap
    /// for any object) and whatever the open tab needs.
    pub(crate) fn show(&mut self, id: u32, cx: &mut Context<Self>) {
        if self.subject == Some(id) {
            return;
        }
        self.subject = Some(id);
        self.header = None;
        self.ask_header(cx);
        self.refs_gen += 1;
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
        self.contents = None;
        self.contents_pending = None;
        self.read_contents(cx);
        self.load_tab(cx);
        cx.notify();
    }

    /// The tabs offered for the subject (Contents only for a collection).
    pub(crate) fn tabs(&self) -> Vec<PanelTab> {
        PanelTab::ALL
            .into_iter()
            .filter(|t| *t != PanelTab::Contents || self.contents.is_some())
            .collect()
    }

    /// Asks what the header shows of the subject (answered at once with the index here).
    fn ask_header(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        self.header_gen += 1;
        let generation = self.header_gen;
        let data = self.data.clone();
        data.ask_then(ObjectHeader { id }, self, cx, move |this, answer, cx| {
            if this.header_gen != generation {
                return;
            }
            // A failed question leaves the header at the object's id.
            if let Ok(h) = answer {
                this.header = Some((id, h));
                cx.notify();
            }
        });
    }

    /// Reads whether the subject is a collection, and its header, in the background.
    fn read_contents(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        self.contents_pending = Some(id);
        let work = self.data.rows::<Contents>(id, cx);
        cx.spawn(async move |this, cx| {
            let contents = work.await.and_then(|src| Ok((src.info()?, src)));
            let _ = this.update(cx, |this, cx| {
                if this.contents_pending != Some(id) {
                    return;
                }
                this.contents_pending = None;
                // A failed read offers no Contents tab, as for an object that is no collection.
                if let Some((info, src)) = contents.ok().filter(|(i, _)| i.collection) {
                    this.contents_summary = info.summary.into();
                    let table = cx.new(|cx| VTable::new(PagedModel::over(src), cx));
                    this.contents_sub =
                        Some(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                    this.contents = Some(table);
                } else {
                    this.contents = None;
                    this.contents_sub = None;
                    if this.tab == PanelTab::Contents {
                        this.tab = PanelTab::Outgoing;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Formats the tables' rows again (the size switch changed).
    pub(crate) fn reformat(&mut self, cx: &mut Context<Self>) {
        use crate::ui::body::AnyTable as _;
        for t in [&self.outgoing, &self.incoming].into_iter().flatten() {
            t.reformat(cx);
        }
        if let Some(t) = &self.path {
            t.reformat(cx);
        }
        if let Some(t) = &self.fields {
            t.reformat(cx);
        }
        if let Some(t) = &self.contents {
            t.reformat(cx);
        }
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
            PanelTab::Contents => self.contents.as_ref().map(|t| t.read(cx).focus.clone()),
        };
        if let Some(f) = focus {
            f.focus(window, cx);
        }
    }

    /// Whether the focus is in one of the panel's tables (closing the panel moves it out).
    pub(crate) fn has_focus(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        let out = self.outgoing.as_ref().map(|t| t.read(cx).focus.clone());
        let inc = self.incoming.as_ref().map(|t| t.read(cx).focus.clone());
        let path = self.path.as_ref().map(|t| t.read(cx).focus.clone());
        let fields = self.fields.as_ref().map(|t| t.read(cx).focus.clone());
        let contents = self.contents.as_ref().map(|t| t.read(cx).focus.clone());
        [out, inc, path, fields, contents]
            .into_iter()
            .flatten()
            .any(|f| f.contains_focused(window, cx))
    }

    /// Searches the paths from GC roots to the subject in the background.
    fn find_path(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.subject else { return };
        if !self.full {
            return;
        }
        let key = (id, self.include_weak);
        if self.path_pending == Some(key) {
            return;
        }
        self.path_pending = Some(key);
        let spec = PathSpec {
            object: id,
            include_weak: key.1,
        };
        let work = self.data.tree::<PathTree>(spec, cx);
        cx.spawn(async move |this, cx| {
            let path = work.await.and_then(|src| Ok((src.info()?, src)));
            let _ = this.update(cx, |this, cx| {
                if this.path_pending != Some(key) {
                    return; // the subject or the toggle changed while searching
                }
                this.path_pending = None;
                let (status, src) = match path {
                    Ok((status, src)) => (SharedString::from(status), src),
                    Err(e) => (
                        format!("The search failed: {e}").into(),
                        TreeSrc::Pending(PathTree::column_specs()),
                    ),
                };
                let table = cx.new(|cx| VTable::new(TreeModel::over(src), cx));
                this.path_sub = Some(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                table.update(cx, |t, cx| {
                    t.status = status;
                    t.reveal_object(id, cx);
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
        let work = self.data.rows::<Fields>(id, cx);
        cx.spawn(async move |this, cx| {
            let fields = work.await.and_then(|src| Ok((src.info()?, src)));
            let _ = this.update(cx, |this, cx| {
                if this.fields_pending != Some(id) {
                    return;
                }
                this.fields_pending = None;
                let (summary, src) = match fields {
                    Ok((info, src)) => (fields_summary(&info), src),
                    Err(e) => (
                        format!("Cannot read the object: {e}").into(),
                        Src::Pending(Fields::column_specs()),
                    ),
                };
                let table = cx.new(|cx| VTable::new(PagedModel::over(src), cx));
                this.fields_sub =
                    Some(cx.subscribe(&table, |_, _, e: &TableEvent, cx| cx.emit(*e)));
                this.fields_summary = summary;
                this.fields = Some(table);
                cx.notify();
            });
        })
        .detach();
    }

    /// The header: what the object is (its kind, its name), its facts, and the actions a row's
    /// menu offers on it, as buttons.
    #[allow(clippy::too_many_lines)] // the header's parts, in display order
    fn render_summary(&self, id: u32, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        // Until the answer arrives the header shows the object's id only.
        let h = self
            .header
            .as_ref()
            .filter(|(i, _)| *i == id)
            .map(|(_, h)| h);
        let label = h.map_or_else(|| format!("object {id}").into(), |h| h.label.clone());
        let kind = h.and_then(|h| h.kind);
        let class = h.and_then(|h| h.class);
        let target = Target { object: id, class };
        let fact = |k: &'static str, v: String| {
            h_flex()
                .gap(px(sp::S))
                .child(div().text_color(p.text_muted).child(k))
                .child(div().font_family(mono.clone()).child(v))
        };
        let full = self.full;
        let action = |name: &'static str,
                      icon: IconName,
                      label: &'static str,
                      a: ObjectAction,
                      enabled: bool,
                      cx: &mut Context<Self>| {
            Button::new(name)
                .ghost()
                .small()
                .icon(Icon::from(icon))
                .label(label)
                .disabled(!enabled)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(TableEvent::Object { action: a, target });
                }))
        };
        v_flex()
            .px(px(sp::L))
            .py(px(sp::M))
            .gap(px(sp::S))
            .text_size(px(TEXT_SM))
            .child(
                h_flex()
                    .gap(px(sp::M))
                    .children(kind.map(|k| marker(k, p, &mono)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TEXT_MD + 1.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name_runs(label, p)),
                    )
                    .children(kind.map(|k| {
                        div()
                            .flex_shrink_0()
                            .text_color(p.text_faint)
                            .child(k.name())
                    }))
                    .child(
                        Button::new("p-close")
                            .ghost()
                            .xsmall()
                            .icon(Icon::from(IconName::Close))
                            .tooltip("Close the object panel (Ctrl+J)")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ClosePanel))),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(sp::XL))
                    .flex_wrap()
                    .child(fact("id", id.to_string()))
                    .children(
                        h.map(|h| {
                            [
                                fact("address", format!("{:#x}", h.address)),
                                fact("shallow", bytes(h.shallow)),
                                fact(
                                    "retained",
                                    h.retained.map_or_else(
                                        || "\u{2026}".to_owned(),
                                        |(r, reachable)| {
                                            format!(
                                                "{} ({} of reachable)",
                                                bytes(r),
                                                percent(r, reachable)
                                            )
                                        },
                                    ),
                                ),
                                fact(
                                    "GC root",
                                    if h.roots.is_empty() {
                                        "no".into()
                                    } else {
                                        h.roots.clone()
                                    },
                                ),
                            ]
                        })
                        .into_iter()
                        .flatten(),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(sp::XS))
                    .flex_wrap()
                    .child(action(
                        "p-instances",
                        crate::ui::registry::spec(ViewKind::Instances).icon,
                        "Instances of the class",
                        ObjectAction::ListInstances,
                        class.is_some(),
                        cx,
                    ))
                    .child(action(
                        "p-dominators",
                        crate::ui::registry::spec(ViewKind::Dominators).icon,
                        "In the dominator tree",
                        ObjectAction::ShowInDominatorTree,
                        true,
                        cx,
                    ))
                    .child(action(
                        "p-retained",
                        crate::ui::registry::spec(ViewKind::RetainedSet).icon,
                        "Retained set",
                        ObjectAction::RetainedSet,
                        full,
                        cx,
                    ))
                    .child(action(
                        "p-idom",
                        crate::ui::registry::spec(ViewKind::ImmediateDominators).icon,
                        "Immediate dominators",
                        ObjectAction::ImmediateDominators,
                        full,
                        cx,
                    ))
                    .child(action(
                        "p-copy",
                        IconName::Copy,
                        "Copy address",
                        ObjectAction::CopyAddress,
                        true,
                        cx,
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
        if !self.full {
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

/// What the Fields tab says first: an array's length and type, or how many fields.
fn fields_summary(info: &FieldsInfo) -> SharedString {
    let plural = |n: u64, one: &str, many: &str| {
        format!("{} {}", group_digits(n), if n == 1 { one } else { many })
    };
    match (&info.error, info.element_type.as_str()) {
        (Some(e), _) => format!("Cannot read the object: {e}").into(),
        (None, "") if info.statics > 0 => format!(
            "A class: {} of its own, {}",
            plural(info.statics, "static field", "static fields"),
            plural(
                info.declared,
                "instance field declared",
                "instance fields declared"
            )
        )
        .into(),
        (None, "") => plural(info.fields, "field", "fields").into(),
        (None, t) => format!(
            "An array of {}, type {t}",
            plural(info.length, "element", "elements")
        )
        .into(),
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
        let tabs = self.tabs();
        let ix = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
        let body: AnyElement = match self.tab {
            PanelTab::Outgoing => self
                .outgoing
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            PanelTab::Incoming if !self.full => self.waiting("Incoming references", cx),
            PanelTab::Incoming => self
                .incoming
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            PanelTab::Path => self.render_path(cx),
            PanelTab::Fields => match &self.fields {
                Some(t) => v_flex()
                    .size_full()
                    .child(
                        div()
                            .px(px(sp::L))
                            .py(px(sp::S))
                            .text_size(px(TEXT_SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.fields_summary.clone()),
                    )
                    .child(div().flex_1().min_h_0().child(t.clone()))
                    .into_any_element(),
                None => div()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Reading the object\u{2026}")
                    .into_any_element(),
            },
            PanelTab::Contents => match &self.contents {
                Some(t) => v_flex()
                    .size_full()
                    .child(
                        div()
                            .px(px(sp::L))
                            .py(px(sp::S))
                            .text_size(px(TEXT_SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.contents_summary.clone()),
                    )
                    .child(div().flex_1().min_h_0().child(t.clone()))
                    .into_any_element(),
                None => div()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Reading the collection\u{2026}")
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
                    .children(tabs.iter().map(|t| Tab::new().label(t.label())))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some(&t) = this.tabs().get(*ix) {
                            this.set_tab(t, cx);
                        }
                    })),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

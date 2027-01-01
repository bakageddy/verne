//! The overview: the dump's figures, its biggest classes and objects (each opens from here),
//! what the dump and its index are, and how the index was built (folded).

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use verne_engine::{DomChildren, JvmInfo};

use crate::adapter::Heap;
use crate::format::{bytes, group_digits, seconds};
use crate::objects::labelled;
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState};
use crate::ui::registry::Arg;
use crate::ui::style::{
    Kind, LABEL_W, Palette, RADIUS_LG, TEXT_LG, TEXT_MD, TEXT_SM, heading, marker, middle_ellipsis,
    name_runs, pal, share_bar, sp,
};
use crate::ui::vtable::{ObjectAction, Target};

/// Entries in each of the overview's two lists.
const TOP: usize = 8;

/// One entry of a list: what it opens, its name, and its retained bytes.
#[derive(Debug, Clone)]
struct Entry {
    target: Target,
    name: SharedString,
    kind: Option<Kind>,
    retained: u64,
}

/// The two lists (with the full stage).
#[derive(Debug, Clone, Default)]
struct Biggest {
    classes: Vec<Entry>,
    objects: Vec<Entry>,
}

/// The [`TOP`] classes by retained size and the [`TOP`] top-level dominators: a pass over the
/// classes' retained sizes, and the dominator tree's first entries.
fn biggest(heap: &Heap) -> Biggest {
    heap.with(|q| {
        let v = q.index;
        let Some(f) = v.full.as_ref() else {
            return Biggest::default();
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
        let objects = q.heap.as_ref().map_or_else(Vec::new, |h| {
            let top = DomChildren::new(h, None);
            (0..top.len().min(TOP as u64))
                .filter_map(|i| top.get(h, i))
                .map(|id| {
                    let (name, kind) = labelled(q, id, 60);
                    Entry {
                        target: Target {
                            object: id,
                            class: v.class_of(id),
                        },
                        name: name.into(),
                        kind,
                        retained: f.retained.get(id as usize).copied().unwrap_or(0),
                    }
                })
                .collect()
        });
        Biggest { classes, objects }
    })
    .unwrap_or_default()
}

pub(crate) struct OverviewView {
    state: Entity<DumpState>,
    biggest: Option<Biggest>,
    /// What the heap tells of the JVM (read once, in the background).
    pub jvm: Option<JvmInfo>,
    show_times: bool,
    show_args: bool,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let heap = state.read(cx).heap.clone();
        let v = OverviewView {
            _subs: vec![cx.observe(&state, |_, _, cx| cx.notify())],
            state,
            biggest: None,
            jvm: None,
            show_times: false,
            show_args: false,
        };
        OverviewView::load_jvm(heap.clone(), cx);
        OverviewView::load(heap, cx);
        v
    }))
}

impl OverviewView {
    /// The JVM's version and arguments: a read of the system properties (a few hundred
    /// entries) and of the management classes' argument list.
    fn load_jvm(heap: Arc<Heap>, cx: &mut Context<Self>) {
        let work = platform::background(cx, move || {
            heap.with(|q| verne_engine::jvm_info(&q.objects).unwrap_or_default())
                .unwrap_or_default()
        });
        cx.spawn(async move |this, cx| {
            let j = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.jvm = Some(j);
                cx.notify();
            });
        })
        .detach();
    }

    fn load(heap: Arc<Heap>, cx: &mut Context<Self>) {
        if !heap.has_full() {
            return;
        }
        let work = platform::background(cx, move || biggest(&heap));
        cx.spawn(async move |this, cx| {
            let b = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.biggest = Some(b);
                cx.notify();
            });
        })
        .detach();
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

/// A figure: its value large, what it is, and a line under it.
fn figure(label: &'static str, value: String, sub: String, p: &Palette, mono: SharedString) -> Div {
    v_flex()
        .min_w(px(150.))
        .flex_1()
        .p(px(sp::L))
        .gap(px(sp::XS))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(p.border)
        .bg(p.surface)
        .child(
            div()
                .text_size(px(TEXT_SM))
                .text_color(p.text_muted)
                .child(label),
        )
        .child(
            div()
                .text_size(px(TEXT_LG + 3.))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(mono)
                .child(value),
        )
        .child(
            div()
                .text_size(px(TEXT_SM))
                .text_color(p.text_faint)
                .child(sub),
        )
}

impl OverviewView {
    /// A list of classes or objects, each with its share of the reachable heap; a click
    /// lists a class's instances or shows an object in the dominator tree.
    fn list(
        id: &'static str,
        title: &'static str,
        entries: Option<&[Entry]>,
        action: ObjectAction,
        total: u64,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let rows: Vec<AnyElement> = entries
            .unwrap_or_default()
            .iter()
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
                    .id((id, i))
                    .h(px(28.))
                    .px(px(sp::M))
                    .gap(px(sp::M))
                    .rounded(px(RADIUS_LG))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(BodyEvent::Object { action, target });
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
                            .child(name_runs(e.name.clone(), p)),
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
        let waiting = entries.is_none();
        v_flex()
            .flex_1()
            .min_w(px(360.))
            .gap(px(sp::XS))
            .child(heading(title, p).px(px(sp::M)).mb(px(sp::XS)))
            .when(waiting, |d| {
                d.child(
                    div()
                        .px(px(sp::M))
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_faint)
                        .child("With the retained sizes, once the dominators are computed."),
                )
            })
            .children(rows)
    }
}

impl Render for OverviewView {
    #[allow(clippy::too_many_lines)] // the page's sections, in display order
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let st = self.state.read(cx);
        let heap = st.heap.clone();
        let counts = st.counts;
        let step = st.full_step.clone();
        let full_error = st.full_error.clone();
        let mem = st.memory.unwrap_or_default();
        let waiting = || "\u{2026}".to_owned();
        let name = heap
            .run
            .path
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        let stage = if heap.has_full() {
            "index complete: dominators, retained sizes and inbound references".to_owned()
        } else if let Some(e) = &full_error {
            format!("graph stage only: the full stage failed ({e})")
        } else {
            format!(
                "graph stage; computing {}",
                step.as_ref().map_or("the dominators", |s| s.as_ref())
            )
        };
        let figures = h_flex()
            .flex_wrap()
            .gap(px(sp::M))
            .child(figure(
                "Reachable heap",
                counts.reachable_bytes.map_or_else(waiting, bytes),
                counts
                    .reachable_objects
                    .map_or_else(String::new, |n| format!("{} objects", group_digits(n))),
                p,
                mono.clone(),
            ))
            .child(figure(
                "Objects",
                group_digits(counts.objects),
                format!("{} in all", bytes(counts.total_bytes)),
                p,
                mono.clone(),
            ))
            .child(figure(
                "Classes",
                group_digits(counts.classes),
                String::new(),
                p,
                mono.clone(),
            ))
            .child(figure(
                "Threads",
                group_digits(counts.threads),
                String::new(),
                p,
                mono.clone(),
            ))
            .child(figure(
                "GC roots",
                group_digits(counts.gc_roots),
                String::new(),
                p,
                mono.clone(),
            ))
            .child(figure(
                "Unreachable",
                counts.unreachable_bytes.map_or_else(waiting, bytes),
                counts
                    .unreachable_objects
                    .map_or_else(String::new, |n| format!("{} objects", group_digits(n))),
                p,
                mono.clone(),
            ));
        let total = counts.reachable_bytes.unwrap_or(0);
        let big = self.biggest.clone();
        let lists = h_flex()
            .flex_wrap()
            .items_start()
            .gap(px(sp::XXL))
            .child(Self::list(
                "big-class",
                "Biggest classes by retained size",
                big.as_ref().map(|b| b.classes.as_slice()),
                ObjectAction::ListInstances,
                total,
                cx,
            ))
            .child(Self::list(
                "big-object",
                "Biggest objects (top of the dominator tree)",
                big.as_ref().map(|b| b.objects.as_slice()),
                ObjectAction::ShowInDominatorTree,
                total,
                cx,
            ));
        // Facts: a label, a value (shortened in the middle; whole on hover, copied on click).
        let fact = |id: &'static str, k: &'static str, v: String, cx: &mut Context<Self>| {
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
                        .tooltip(move |w, cx| {
                            Tooltip::new(format!("{whole} (click to copy)")).build(w, cx)
                        })
                        .on_click(
                            cx.listener(move |_, _, _, cx| platform::copy_text(cx, v.clone())),
                        )
                        .child(short),
                )
        };
        let with_bytes = |b: u64| format!("{} ({} bytes)", bytes(b), group_digits(b));
        let details = v_flex()
            .gap(px(sp::XS))
            .child(heading("Dump and index", p).mb(px(sp::XS)))
            .child(fact(
                "f-file",
                "File",
                heap.run.path.display().to_string(),
                cx,
            ))
            .child(fact("f-size", "Size", with_bytes(heap.run.file_bytes), cx))
            .child(fact(
                "f-index",
                "Index",
                heap.run
                    .index_dir
                    .as_ref()
                    .map_or_else(|| "in memory".into(), |d| d.display().to_string()),
                cx,
            ))
            .child(fact(
                "f-index-size",
                "Index size",
                heap.run
                    .index_bytes
                    .map_or_else(|| "n/a".into(), with_bytes),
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
                cx,
            ));
        let unknown = || "not in the dump".to_owned();
        let jvm = self.jvm.clone();
        let args_open = self.show_args;
        let jvm_section = v_flex()
            .gap(px(sp::XS))
            .child(heading("JVM", p).mb(px(sp::XS)))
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
                    cx,
                ))
                .child(fact("j-vm", "VM", vm, cx))
                .child(fact(
                    "j-vendor",
                    "Vendor",
                    j.vendor.clone().unwrap_or_else(unknown),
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
            });
        let times: Vec<(String, f64)> = heap
            .run
            .graph_times
            .iter()
            .chain(&heap.run.full_times)
            .map(|(s, t)| (s.replace('_', " "), *t))
            .collect();
        let total_s: f64 = times.iter().map(|t| t.1).sum();
        let built_now = heap.run.built_graph || heap.run.built_full;
        let open = self.show_times;
        let timings = v_flex()
            .gap(px(sp::XS))
            .child(
                h_flex()
                    .id("times")
                    .gap(px(sp::S))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_times = !this.show_times;
                        cx.notify();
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
                    .child(heading(
                        format!(
                            "Indexing {}: {} in all, opened in {}",
                            if built_now {
                                "this run"
                            } else {
                                "when it was built"
                            },
                            seconds(total_s),
                            seconds(heap.run.open_seconds)
                        ),
                        p,
                    )),
            )
            .when(open, |d| {
                d.children(times.into_iter().map(|(s, t)| {
                    h_flex()
                        .h(px(20.))
                        .pl(px(sp::XL + sp::S))
                        .gap(px(sp::XL))
                        .text_size(px(TEXT_SM))
                        .child(div().w(px(LABEL_W)).text_color(p.text_muted).child(s))
                        .child(div().font_family(mono.clone()).child(seconds(t)))
                }))
            });
        div().id("overview").size_full().overflow_y_scroll().child(
            v_flex()
                .max_w(px(1180.))
                .p(px(sp::XXL))
                .gap(px(sp::XXL))
                .child(
                    v_flex()
                        .gap(px(sp::XS))
                        .child(
                            div()
                                .text_size(px(TEXT_LG + 3.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(TEXT_SM))
                                .text_color(if full_error.is_some() {
                                    p.danger
                                } else {
                                    p.text_muted
                                })
                                .child(format!("{}, {}", bytes(heap.run.file_bytes), stage)),
                        ),
                )
                .child(figures)
                .child(lists)
                .child(jvm_section)
                .child(details)
                .child(timings),
        )
    }
}

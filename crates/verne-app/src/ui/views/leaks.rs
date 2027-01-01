//! The leak report: MAT's leak suspects (needs the full stage). The verdict first, then each
//! suspect with its share of the heap, the path from its GC root, the chain down to its
//! accumulation point and what that point holds; every object and class opens from here. The
//! same report as text is one click away, and is what "Copy report as text" copies.

use std::rc::Rc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::format::{bytes, group_digits, seconds};
use crate::objects::{LeakModel, LeakObject, Lines, leak_report};
use crate::platform;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState};
use crate::ui::registry::Arg;
use crate::ui::style::{
    Kind, MEASURE, RADIUS_LG, TEXT_LG, TEXT_MD, TEXT_SM, heading, marker, name_runs, pal,
    share_bar, sp,
};
use crate::ui::views::{Work, chip, toolbar};
use crate::ui::vtable::{ObjectAction, Target, VTable};

pub(crate) type LeakTable = VTable<Lines>;

pub(crate) struct LeakView {
    /// The report as text, one row per line (the text view).
    pub table: Work<Entity<LeakTable>>,
    pub model: Option<LeakModel>,
    pub lines: usize,
    pub seconds: Option<f64>,
    /// Shows the text instead of the structured report.
    pub as_text: bool,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let heap = state.read(cx).heap.clone();
    Rc::new(cx.new(|cx| {
        let work = platform::background(cx, move || {
            let t = Instant::now();
            let r = leak_report(&heap);
            (r, t.elapsed().as_secs_f64())
        });
        cx.spawn(async move |this, cx| {
            let (r, s) = work.await;
            let _ = this.update(cx, |this: &mut LeakView, cx| {
                this.seconds = Some(s);
                this.table = match r {
                    Ok(model) => {
                        this.lines = model.lines.len();
                        let lines = model.lines.clone();
                        this.model = Some(model);
                        Work::Done(cx.new(|cx| VTable::new(Lines { lines }, cx)))
                    }
                    Err(e) => Work::Failed(format!("The leak report failed: {e}").into()),
                };
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        LeakView {
            table: Work::running("Finding the leak suspects"),
            model: None,
            lines: 0,
            seconds: None,
            as_text: false,
        }
    }))
}

impl EventEmitter<BodyEvent> for LeakView {}

impl Body for LeakView {
    /// The text's table, when it is the one shown.
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .filter(|_| self.as_text)
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.table.busy()
    }
}

impl LeakView {
    /// An object of the report: a click shows it in the dominator tree.
    fn object_row(
        id: (&'static str, usize),
        o: &LeakObject,
        note: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let target = Target {
            object: o.id,
            class: None,
        };
        h_flex()
            .id(id)
            .h(px(26.))
            .px(px(sp::M))
            .gap(px(sp::M))
            .rounded(px(RADIUS_LG))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(BodyEvent::Object {
                    action: ObjectAction::ShowInDominatorTree,
                    target,
                });
            }))
            .children(o.kind.map(|k| marker(k, p, &mono)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(TEXT_MD))
                    .child(name_runs(o.label.clone(), p)),
            )
            .children(note.map(|n| {
                div()
                    .text_size(px(TEXT_SM))
                    .text_color(p.text_faint)
                    .child(n)
            }))
            .child(
                div()
                    .w(px(90.))
                    .flex()
                    .justify_end()
                    .text_size(px(TEXT_SM))
                    .font_family(mono)
                    .text_color(p.text_muted)
                    .child(bytes(o.retained)),
            )
            .into_any_element()
    }

    /// A vertical list of steps joined by a line on the left.
    fn steps(rows: Vec<AnyElement>, cx: &Context<Self>) -> Div {
        let p = pal(cx);
        v_flex()
            .ml(px(sp::M))
            .pl(px(sp::S))
            .border_l_2()
            .border_color(p.border)
            .children(rows)
    }

    #[allow(clippy::too_many_lines)] // a suspect's sections, in display order
    fn render_report(m: &LeakModel, cx: &mut Context<Self>) -> Div {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let found = !m.suspects.is_empty();
        let verdict = div()
            .p(px(sp::L))
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(if found { p.warning } else { p.success })
            .bg(if found { p.warning_soft } else { p.surface })
            .child(
                h_flex()
                    .gap(px(sp::M))
                    .items_start()
                    .child(
                        Icon::new(if found {
                            IconName::TriangleAlert
                        } else {
                            IconName::CircleCheck
                        })
                        .size(px(16.))
                        .text_color(if found {
                            p.warning
                        } else {
                            p.success
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(TEXT_MD))
                            .child(m.verdict.clone()),
                    ),
            );
        let mut page = v_flex().gap(px(sp::XL)).child(verdict);
        for (i, s) in m.suspects.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)] // a share for a bar
            let f = (s.percent / 100.0) as f32;
            let head = v_flex()
                .gap(px(sp::S))
                .child(
                    h_flex()
                        .gap(px(sp::M))
                        .child(
                            div()
                                .text_size(px(TEXT_SM))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child(format!("SUSPECT {}", i + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(TEXT_LG))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(name_runs(s.title.clone(), p)),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(sp::M))
                        .child(div().w(px(280.)).flex().child(share_bar(f, p)))
                        .child(
                            div()
                                .text_size(px(TEXT_MD))
                                .font_family(mono.clone())
                                .child(format!("{:.2}%", s.percent)),
                        )
                        .child(div().text_size(px(TEXT_SM)).text_color(p.text_muted).child(
                            format!("of the reachable heap, {} retained", bytes(s.retained)),
                        )),
                );
            // The path from the GC root.
            let mut path: Vec<AnyElement> = Vec::with_capacity(s.path.len() + 1);
            path.push(
                h_flex()
                    .h(px(26.))
                    .px(px(sp::M))
                    .gap(px(sp::M))
                    .child(marker(Kind::GcRoot, p, &mono))
                    .child(div().text_size(px(TEXT_MD)).text_color(p.text_muted).child(
                        if s.root_kinds.is_empty() {
                            "GC root".to_owned()
                        } else {
                            format!("GC root: {}", s.root_kinds)
                        },
                    ))
                    .into_any_element(),
            );
            for (j, o) in s.path.iter().enumerate() {
                path.push(Self::object_row(("path", i * 1000 + j), o, None, cx));
            }
            // From the suspect down to the accumulation point.
            let last = s.chain.len().saturating_sub(1);
            let chain: Vec<AnyElement> = s
                .chain
                .iter()
                .enumerate()
                .map(|(j, o)| {
                    let note = (j == last && j > 0).then(|| "accumulation point".into());
                    Self::object_row(("chain", i * 1000 + j), o, note, cx)
                })
                .collect();
            // What the accumulation point holds.
            let holds: Vec<AnyElement> = s
                .holds
                .iter()
                .enumerate()
                .map(|(j, c)| {
                    let target = Target {
                        object: c.class,
                        class: Some(c.class),
                    };
                    h_flex()
                        .id(("held", i * 1000 + j))
                        .h(px(24.))
                        .px(px(sp::M))
                        .gap(px(sp::L))
                        .rounded(px(RADIUS_LG))
                        .cursor_pointer()
                        .hover(|st| st.bg(p.hover))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(BodyEvent::Object {
                                action: ObjectAction::ListInstances,
                                target,
                            });
                        }))
                        .child(marker(Kind::Class, p, &mono))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(TEXT_MD))
                                .child(name_runs(c.name.clone(), p)),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .flex()
                                .justify_end()
                                .text_size(px(TEXT_SM))
                                .font_family(mono.clone())
                                .child(format!("{} objects", group_digits(c.objects))),
                        )
                        .child(
                            div()
                                .w(px(90.))
                                .flex()
                                .justify_end()
                                .text_size(px(TEXT_SM))
                                .font_family(mono.clone())
                                .child(bytes(c.shallow)),
                        )
                        .child(
                            div()
                                .w(px(64.))
                                .flex()
                                .justify_end()
                                .text_size(px(TEXT_SM))
                                .font_family(mono.clone())
                                .text_color(p.text_muted)
                                .child(format!("{:.1}%", c.percent)),
                        )
                        .into_any_element()
                })
                .collect();
            let (rc, ro, rb) = s.rest;
            let sub = |t: &'static str| div().mt(px(sp::M)).child(heading(t, p));
            page = page.child(
                v_flex()
                    .p(px(sp::XL))
                    .gap(px(sp::S))
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(head)
                    .child(sub("Kept alive by"))
                    .child(Self::steps(path, cx))
                    .children(s.path_note.clone().map(|n| {
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_faint)
                            .child(n)
                    }))
                    .child(sub("Down to where the memory accumulates"))
                    .child(Self::steps(chain, cx))
                    .children(s.linked_run.clone().map(|n| {
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .child(n)
                    }))
                    .child(sub("What the accumulation point holds, by class"))
                    .children(holds)
                    .when(rc > 0, |d| {
                        d.child(
                            div()
                                .px(px(sp::M))
                                .text_size(px(TEXT_SM))
                                .text_color(p.text_faint)
                                .child(format!(
                                    "and {} more classes: {} objects, {}",
                                    group_digits(rc),
                                    group_digits(ro),
                                    bytes(rb)
                                )),
                        )
                    }),
            );
        }
        page
    }
}

impl Render for LeakView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Work::Done(t) = &self.table else {
            return self
                .table
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element);
        };
        let p = pal(cx);
        let t = t.clone();
        let as_text = self.as_text;
        let text = self
            .model
            .as_ref()
            .map_or_else(SharedString::default, |m| m.text.clone());
        let bar = toolbar(cx)
            .child(chip("report", "Report", !as_text, cx).on_click(cx.listener(
                |this, _, _, cx| {
                    this.as_text = false;
                    cx.emit(BodyEvent::Changed);
                    cx.notify();
                },
            )))
            .child(
                chip("text", "As text", as_text, cx).on_click(cx.listener(|this, _, _, cx| {
                    this.as_text = true;
                    cx.emit(BodyEvent::Changed);
                    cx.notify();
                })),
            )
            .child(div().flex_1())
            .children(self.seconds.map(|s| {
                div()
                    .text_size(px(TEXT_SM))
                    .text_color(p.text_faint)
                    .child(format!("Computed in {}", seconds(s)))
            }))
            .child(
                Button::new("copy-report")
                    .ghost()
                    .label("Copy report as text")
                    .on_click(move |_, _, cx| platform::copy_text(cx, text.to_string())),
            );
        let body = if as_text {
            div().flex_1().min_h_0().child(t).into_any_element()
        } else {
            let report = self.model.as_ref().map(|m| Self::render_report(m, cx));
            div()
                .id("leak-report")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(
                    div()
                        .max_w(px(MEASURE + 340.))
                        .p(px(sp::XXL))
                        .children(report),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .child(bar)
            .child(body)
            .into_any_element()
    }
}

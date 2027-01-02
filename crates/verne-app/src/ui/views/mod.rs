//! The views a tab shows, one module each, and the parts they share (the toolbar, the states
//! of a view computing in the background).

pub(crate) mod collections;
pub(crate) mod compare;
pub(crate) mod dominators;
pub(crate) mod histogram;
pub(crate) mod instances;
pub(crate) mod leaks;
pub(crate) mod overview;
pub(crate) mod pie;
#[cfg(feature = "sql")]
pub(crate) mod sql;
pub(crate) mod strings;
pub(crate) mod summaries;
pub(crate) mod summary;
pub(crate) mod threads;

use web_time::Instant;

use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Div, ElementId, FontWeight, InteractiveElement as _, ParentElement as _, SharedString,
    Stateful, Styled as _, div, px,
};

use crate::format::seconds;
use crate::ui::style::{
    RADIUS, RADIUS_LG, StateTone, TEXT_MD, TEXT_SM, TOOLBAR_H, centred_state, pal, sp,
};

/// A headline figure over a view's table: what it is, its value, a line under it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Figure {
    pub label: SharedString,
    pub value: SharedString,
    pub sub: SharedString,
}

impl Figure {
    pub(crate) fn new(
        label: impl Into<SharedString>,
        value: impl Into<SharedString>,
        sub: impl Into<SharedString>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            sub: sub.into(),
        }
    }
}

/// A row of headline figures, as compact tiles.
pub(crate) fn figures(f: &[Figure], cx: &App) -> Div {
    let p = pal(cx);
    let mono = cx.theme().mono_font_family.clone();
    h_flex()
        .flex_wrap()
        .gap(px(sp::M))
        .children(f.iter().map(|f| {
            v_flex()
                .min_w(px(140.))
                .px(px(sp::M))
                .py(px(sp::S))
                .gap(px(2.))
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_muted)
                        .child(f.label.clone()),
                )
                .child(
                    div()
                        .text_size(px(TEXT_MD + 2.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_family(mono.clone())
                        .child(f.value.clone()),
                )
                .when(!f.sub.is_empty(), |d| {
                    d.child(
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_faint)
                            .child(f.sub.clone()),
                    )
                })
        }))
}

/// A view's toolbar: its filter and options, over its table.
pub(crate) fn toolbar(cx: &App) -> Div {
    let p = pal(cx);
    h_flex()
        .h(px(TOOLBAR_H))
        .flex_shrink_0()
        .px(px(sp::M))
        .gap(px(sp::M))
        .items_center()
        .bg(p.canvas)
        .border_b_1()
        .border_color(p.border)
}

/// A toggle in a toolbar: a grouping, an option.
pub(crate) fn chip(
    id: impl Into<ElementId>,
    label: &'static str,
    on: bool,
    cx: &App,
) -> Stateful<Div> {
    let p = pal(cx);
    div()
        .id(id)
        .h(px(24.))
        .px(px(sp::M))
        .flex()
        .items_center()
        .rounded(px(RADIUS))
        .border_1()
        .text_size(px(TEXT_SM))
        .cursor_pointer()
        .map(|d| {
            if on {
                d.bg(p.selected).border_color(p.accent).text_color(p.text)
            } else {
                d.border_color(p.border)
                    .text_color(p.text_muted)
                    .hover(|s| s.bg(p.hover).text_color(p.text))
            }
        })
        .child(label)
}

/// Work a view runs in the background, and what it said when it ended.
pub(crate) enum Work<T> {
    Running { what: SharedString, since: Instant },
    Done(T),
    Failed(SharedString),
}

impl<T> Work<T> {
    pub(crate) fn running(what: impl Into<SharedString>) -> Self {
        Self::Running {
            what: what.into(),
            since: Instant::now(),
        }
    }

    pub(crate) fn busy(&self) -> Option<SharedString> {
        match self {
            Self::Running { what, .. } => Some(what.clone()),
            _ => None,
        }
    }

    pub(crate) fn done(&self) -> Option<&T> {
        match self {
            Self::Done(t) => Some(t),
            _ => None,
        }
    }

    /// The centred state of work not done: what runs and for how long, or why it failed.
    pub(crate) fn state(&self, cx: &App) -> Option<Div> {
        let p = pal(cx);
        match self {
            Self::Running { what, since } => Some(centred_state(
                StateTone::Waiting,
                format!("{what}\u{2026}"),
                None,
                Some(seconds(since.elapsed().as_secs_f64()).into()),
                p,
            )),
            Self::Failed(e) => Some(centred_state(
                StateTone::Failed,
                "This view could not be computed",
                Some(e.clone()),
                None,
                p,
            )),
            Self::Done(_) => None,
        }
    }
}

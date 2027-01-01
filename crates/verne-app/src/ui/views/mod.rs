//! The views a tab shows, one module each, and the parts they share (the toolbar, the states
//! of a view computing in the background).

pub(crate) mod dominators;
pub(crate) mod histogram;
pub(crate) mod instances;
pub(crate) mod leaks;
pub(crate) mod overview;
pub(crate) mod summaries;
pub(crate) mod summary;
pub(crate) mod threads;

use std::time::Instant;

use gpui_kit::component::h_flex;
use gpui_kit::{App, Div, SharedString, Styled as _, px};

use crate::format::seconds;
use crate::ui::style::{StateTone, TOOLBAR_H, centred_state, pal, sp};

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

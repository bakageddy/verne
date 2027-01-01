//! The overview: what the dump is, its counts, and how its index was built.

use std::rc::Rc;

use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px,
};

use crate::format::{bytes, group_digits, seconds};
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState};
use crate::ui::registry::Arg;
use crate::ui::style::{LABEL_W, TEXT_MD, heading, middle_ellipsis, pal, sp};

pub(crate) struct OverviewView {
    state: Entity<DumpState>,
    _subs: Vec<Subscription>,
}

pub(crate) fn open(
    state: &Entity<DumpState>,
    _: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| OverviewView {
        _subs: vec![cx.observe(&state, |_, _, cx| cx.notify())],
        state,
    }))
}

impl EventEmitter<BodyEvent> for OverviewView {}

impl Body for OverviewView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        None
    }
}

impl Render for OverviewView {
    #[allow(clippy::too_many_lines)] // one line per fact, in display order
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let mono = cx.theme().mono_font_family.clone();
        let st = self.state.read(cx);
        let h = &st.heap;
        let c = st.counts;
        let line = |k: &str, v: String| {
            h_flex()
                .gap(px(sp::XL))
                .child(
                    div()
                        .w(px(LABEL_W))
                        .flex_shrink_0()
                        .text_color(p.text_muted)
                        .child(k.to_owned()),
                )
                .child(div().font_family(mono.clone()).child(v))
        };
        let section = |title: &str| {
            div()
                .mt(px(sp::XL))
                .mb(px(sp::XS))
                .child(heading(title.to_owned(), p))
        };
        let pending = || {
            st.full_step
                .as_ref()
                .map_or_else(|| "computing".to_owned(), |s| format!("computing ({s})"))
        };
        let full_count = |v: Option<u64>| v.map_or_else(pending, group_digits);
        let full_bytes = |v: Option<u64>| {
            v.map_or_else(pending, |b| format!("{} ({})", group_digits(b), bytes(b)))
        };
        let stage = if h.has_full() {
            "full (graph, dominators, retained sizes, inbound references)".to_owned()
        } else if let Some(e) = &st.full_error {
            format!("graph; the full stage failed: {e}")
        } else {
            format!("graph; {}", pending())
        };
        let mut col = v_flex()
            .p(px(sp::XXL))
            .gap(px(sp::XS))
            .text_size(px(TEXT_MD))
            .child(
                div()
                    .text_size(px(crate::ui::style::TEXT_LG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        h.run
                            .path
                            .file_name()
                            .map_or_else(String::new, |f| f.to_string_lossy().into_owned()),
                    ),
            )
            .child(section("Dump"))
            .child(line(
                "File",
                middle_ellipsis(&h.run.path.display().to_string(), 90),
            ))
            .child(line(
                "Size",
                format!(
                    "{} ({} bytes)",
                    bytes(h.run.file_bytes),
                    group_digits(h.run.file_bytes)
                ),
            ))
            .child(section("Index"))
            .child(line(
                "Location",
                h.run.index_dir.as_ref().map_or_else(
                    || "in memory".into(),
                    |d| middle_ellipsis(&d.display().to_string(), 90),
                ),
            ))
            .child(line(
                "Size",
                h.run.index_bytes.map_or_else(
                    || "n/a".into(),
                    |b| format!("{} ({} bytes)", bytes(b), group_digits(b)),
                ),
            ))
            .child(line("Stage", stage))
            .child(section("Counts"))
            .child(line("Objects", group_digits(c.objects)))
            .child(line("Classes", group_digits(c.classes)))
            .child(line("Threads", group_digits(c.threads)))
            .child(line("GC roots", group_digits(c.gc_roots)))
            .child(line(
                "References (outbound)",
                group_digits(c.outbound_edges),
            ))
            .child(line(
                "References (inbound, reachable)",
                full_count(c.inbound_edges),
            ))
            .child(line("All bytes", full_bytes(Some(c.total_bytes))))
            .child(line("Reachable objects", full_count(c.reachable_objects)))
            .child(line("Reachable bytes", full_bytes(c.reachable_bytes)))
            .child(line(
                "Unreachable objects",
                full_count(c.unreachable_objects),
            ))
            .child(line("Unreachable bytes", full_bytes(c.unreachable_bytes)))
            .child(section(if h.run.built_graph || h.run.built_full {
                "Indexing (this run)"
            } else {
                "Indexing (when the index was built)"
            }));
        let mut total = 0.0;
        for (stage, s) in h.run.graph_times.iter().chain(&h.run.full_times) {
            total += s;
            col = col.child(line(&stage.replace('_', " "), seconds(*s)));
        }
        let m = st.memory.unwrap_or_default();
        col = col
            .child(line("total", seconds(total)))
            .child(line("opened in", seconds(h.run.open_seconds)))
            .child(section("Memory"))
            .child(line(
                "Resident, allocated",
                m.anon.map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Resident, mapped files",
                m.file.map_or_else(|| "n/a".into(), bytes),
            ))
            .child(line(
                "Peak resident",
                m.peak.map_or_else(|| "n/a".into(), bytes),
            ));
        div()
            .id("overview")
            .size_full()
            .overflow_y_scroll()
            .child(col)
    }
}

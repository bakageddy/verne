//! The start screen: "Open heap dump..." next to the dumps opened recently (read from the index
//! root's folders, on the background executor), and the drop target for a dump file. The
//! indexing screen: the stages as they run, the current one marked, and a way back.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;
use web_time::Instant;

#[cfg(not(target_family = "wasm"))]
use gpui_kit::App;
use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, Icon, IconName,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, div,
    px,
};
#[cfg(not(target_family = "wasm"))]
use verne_store::config::Config;
#[cfg(not(target_family = "wasm"))]
use verne_store::index::{IndexRoot, IndexState, RootSource};

use crate::format::{bytes, seconds};
#[cfg(not(target_family = "wasm"))]
use crate::platform::Scripted;
use crate::ui::shell::{Indexing, Shell};
use crate::ui::style::{
    MEASURE, Palette, RADIUS_LG, TEXT_LG, TEXT_MD, TEXT_SM, heading, key_cap, middle_ellipsis, pal,
    sp,
};

/// The most dumps the start screen lists.
pub(crate) const RECENTS: usize = 8;

/// A dump opened before, as its index's metadata has it (only dumps still on disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recent {
    pub path: PathBuf,
    pub bytes: u64,
    /// "graph" or "full".
    pub stage: &'static str,
    pub used: SystemTime,
}

/// The index root the recent list reads. A scripted run (self-checks, shots) reads only the
/// root it was given or `VERNE_INDEX_DIR`: never the user's own, whose dumps must not show
/// in a screenshot.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn recents_root(cx: &App) -> Option<IndexRoot> {
    if let Some(s) = cx.try_global::<Scripted>() {
        return s.index_root.clone().map(IndexRoot::new).or_else(|| {
            IndexRoot::resolve(None, &Config::default())
                .ok()
                .filter(|r| r.source() == RootSource::Env)
        });
    }
    IndexRoot::resolve(None, &Config::load().unwrap_or_default()).ok()
}

/// The dumps of `root`'s complete indexes that still exist, most recently used first, one
/// per path (a few `stat`s per index folder; run it off the UI thread).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn recents(root: &IndexRoot) -> Vec<Recent> {
    let Ok(list) = root.list() else {
        return Vec::new();
    };
    let mut out: Vec<Recent> = Vec::new();
    for info in list.into_iter().rev() {
        let IndexState::Complete {
            dump_path, stage, ..
        } = info.state
        else {
            continue;
        };
        let path = PathBuf::from(dump_path);
        if out.iter().any(|r| r.path == path) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        out.push(Recent {
            path,
            bytes: meta.len(),
            stage: stage.name(),
            used: info.last_used,
        });
        if out.len() == RECENTS {
            break;
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.used));
    out
}

/// "just now", "5 minutes ago", "3 days ago".
fn ago(t: SystemTime) -> String {
    // The current time from web-time (std's panics in the browser); `t` is std's, so both
    // are compared as time since the epoch.
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap_or_default();
    let then = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = now.saturating_sub(then).as_secs();
    let (n, unit) = match s {
        0..60 => return "just now".to_owned(),
        60..3600 => (s / 60, "minute"),
        3600..86_400 => (s / 3600, "hour"),
        _ => (s / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Whether this is the browser build, whose texts differ where the desktop's are false there.
const WEB: bool = cfg!(target_family = "wasm");

/// The start screen's line beside the open key.
const OPEN_HINT: &str = if WEB {
    "The dump is read in this tab: nothing is uploaded."
} else {
    "or drop a .hprof file on the window"
};

/// What the indexing screen says about where the index goes.
const INDEX_KEPT: &str = if WEB {
    "The index is built in this tab's memory."
} else {
    "The index is built once and kept: the next open is immediate."
};

/// What the indexing screen says about going back.
const GOING_BACK: &str = if WEB {
    "Going back stops the build."
} else {
    "Going back leaves the build to finish in the background; the dump then opens at once."
};

/// Where each recent row was last painted (the self-check clicks one).
pub(crate) type RecentRows = Rc<RefCell<Vec<(PathBuf, Bounds<Pixels>)>>>;

#[allow(clippy::too_many_lines)] // the two columns and their rows
pub(crate) fn render_start(
    error: Option<&SharedString>,
    button: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    recents: Option<&[Recent]>,
    rows: &RecentRows,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let p = pal(cx);
    rows.borrow_mut().clear();
    let open = v_flex()
        .w(px(300.))
        .gap(px(sp::L))
        .child(
            div()
                .text_size(px(28.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("verne"),
        )
        .child(
            div()
                .text_size(px(TEXT_MD))
                .text_color(p.text_muted)
                .child("A fast heap dump analyzer for the JVM: histogram, dominator tree, leak suspects, paths to GC roots."),
        )
        .child(
            div().mt(px(sp::M)).on_prepaint(move |b, _, _| button.set(Some(b))).child(
                Button::new("open")
                    .primary()
                    .label("Open heap dump\u{2026}")
                    .on_click(cx.listener(|_, _, window, cx| Shell::pick(window, cx))),
            ),
        )
        .child(
            h_flex()
                .gap(px(sp::S))
                .text_size(px(TEXT_SM))
                .text_color(p.text_faint)
                .child(key_cap("Ctrl O", p))
                .map(|row| {
                    if WEB {
                        // Longer than the column: wrapped beside the key.
                        row.items_start()
                            .child(div().flex_1().min_w_0().child(OPEN_HINT))
                    } else {
                        row.child(OPEN_HINT)
                    }
                }),
        )
        .children(error.map(|e| {
            div()
                .text_size(px(TEXT_SM))
                .text_color(p.danger)
                .child(e.clone())
        }));
    // The column is there before the list is read: the open button does not move when it
    // arrives. The browser keeps no recent dumps.
    let list = Some(recents.unwrap_or_default()).map(|rs| {
        let items = rs.iter().enumerate().map(|(i, r)| {
            let name = r.path.file_name().map_or_else(
                || r.path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let dir = r.path.parent().map_or_else(String::new, |d| {
                middle_ellipsis(&d.display().to_string(), 44)
            });
            let full = r.path.display().to_string();
            let path = r.path.clone();
            let open = r.path.clone();
            let rows = rows.clone();
            div()
                .id(("recent", i))
                .on_prepaint(move |b, _, _| rows.borrow_mut().push((path.clone(), b)))
                .px(px(sp::L))
                .py(px(sp::M))
                .rounded(px(RADIUS_LG))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(w, cx)
                })
                .on_click(
                    cx.listener(move |this, _, window, cx| this.open(open.clone(), window, cx)),
                )
                .child(
                    h_flex()
                        .gap(px(sp::M))
                        .child(
                            Icon::new(IconName::File)
                                .size(px(16.))
                                .text_color(p.text_faint),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(TEXT_MD))
                                        .font_weight(FontWeight::MEDIUM)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_size(px(TEXT_SM))
                                        .text_color(p.text_faint)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(dir),
                                ),
                        )
                        .child(
                            v_flex()
                                .items_end()
                                .text_size(px(TEXT_SM))
                                .text_color(p.text_muted)
                                .child(bytes(r.bytes))
                                .child(format!("{} index, {}", r.stage, ago(r.used))),
                        ),
                )
        });
        v_flex()
            .w(px(460.))
            .gap(px(sp::S))
            .child(heading("Recent dumps", p).px(px(sp::L)))
            .when(recents.is_some() && rs.is_empty(), |d| {
                d.child(
                    div()
                        .px(px(sp::L))
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_faint)
                        .child("Dumps you open are listed here."),
                )
            })
            .children(items)
    });
    h_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(sp::XXXL * 2.))
        .child(open)
        .when_some(list.filter(|_| !WEB), |d, l| {
            d.child(div().w(px(1.)).h(px(280.)).bg(p.border)).child(l)
        })
        .into_any_element()
}

/// The indexing screen's line under the title: the dump's path, left out when it is only the
/// title's name (in the browser, which has no path).
fn path_line(path: &std::path::Path, name: &str, p: &Palette) -> Option<impl IntoElement> {
    let path = path.display().to_string();
    (path != name).then(|| {
        div()
            .text_size(px(TEXT_SM))
            .text_color(p.text_faint)
            .child(middle_ellipsis(&path, 80))
    })
}

/// The indexing screen's memory clause: natively the process's memory. The browser leaves it
/// out: the worker answers one request at a time, so it cannot tell its memory while it
/// indexes.
fn indexing_memory() -> String {
    if cfg!(target_family = "wasm") {
        String::new()
    } else {
        format!(
            ", memory {}",
            crate::metrics::rss_bytes().map_or_else(|| "n/a".into(), bytes)
        )
    }
}

/// The indexing screen: the dump, the stages run so far with their times (the current one
/// marked), the elapsed time and (natively) the process's memory, and "Back to start".
pub(crate) fn render_indexing(ix: &Indexing, cx: &mut Context<Shell>) -> AnyElement {
    let p = pal(cx);
    let now = Instant::now();
    let stages: Vec<(std::borrow::Cow<'static, str>, Instant)> = ix
        .progress
        .lock()
        .map_or_else(|_| Vec::new(), |g| g.stages.clone());
    let rows = stages.iter().enumerate().map(|(i, (name, start))| {
        let start = *start;
        let (end, running) = match stages.get(i + 1) {
            Some(&(_, next)) => (next, false),
            None => (now, true),
        };
        let label = name.replace('_', " ");
        h_flex()
            .h(px(24.))
            .gap(px(sp::M))
            .text_size(px(TEXT_MD))
            .child(
                Icon::new(if running {
                    IconName::LoaderCircle
                } else {
                    IconName::Check
                })
                .size(px(14.))
                .text_color(if running { p.accent } else { p.success }),
            )
            .child(
                div()
                    .flex_1()
                    .text_color(if running { p.text } else { p.text_muted })
                    .when(running, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(label),
            )
            .child(
                div()
                    .text_color(p.text_faint)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(seconds((end - start).as_secs_f64())),
            )
    });
    let name = ix.path.file_name().map_or_else(
        || ix.path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let memory = indexing_memory();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .child(
            v_flex()
                .w(px(MEASURE.min(520.)))
                .gap(px(sp::M))
                .child(
                    div()
                        .text_size(px(TEXT_LG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("Indexing {name}")),
                )
                .children(path_line(&ix.path, &name, p))
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_muted)
                        .child(format!(
                            "{INDEX_KEPT} Elapsed {}{memory}.",
                            seconds(ix.started.elapsed().as_secs_f64()),
                        )),
                )
                .child(
                    v_flex()
                        .mt(px(sp::M))
                        .p(px(sp::L))
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface)
                        .children(rows),
                )
                .child(
                    h_flex().mt(px(sp::M)).child(
                        Button::new("cancel")
                            .label("Back to start")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_indexing(cx))),
                    ),
                )
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(p.text_faint)
                        .child(GOING_BACK),
                ),
        )
        .into_any_element()
}

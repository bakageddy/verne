//! The collection, array and string views against the engine's own answers: each view (and
//! each of its modes) is opened, waited for, and its rows counted and summed against the same
//! query run here in the background; the string search, its bad-pattern message, the strings
//! with one text, the system properties' filter and the object panel's Contents tab likewise.
//! The registry run has laid out, scrolled and sorted each of these views already.
//!
//! Only counts reach the report: the texts these views show can be a customer's.

use std::sync::{Arc, Mutex};
use web_time::Instant;

use gpui_kit::{Context, Entity, Window};
use serde_json::json;
use verne_engine::{
    CollectionScope, ContentCursor, FIND_CHARS, ObjectSet, Pattern, StringsIn, array_fill_ratio,
    arrays_by_size, char_array_waste, classes_named, collection_fill_ratio, collections_by_size,
    constant_arrays, duplicate_strings, find_strings, map_collision_ratio, system_properties,
};

use super::{Phase, SelfCheck, round3};
use crate::adapter::Heap;
use crate::open::query_threads;
use crate::ui::body::AnyTable as _;
use crate::ui::main_view::MainView;
use crate::ui::object_panel::PanelTab;
use crate::ui::registry::{Arg, ViewKind};
use crate::ui::shell::Shell;
use crate::ui::views::collections::SEGMENTS;
use crate::ui::views::strings::{FIND_MAX, FindView, PropsView};
use crate::ui::views::summary::SummaryView;
use crate::ui::vtable::ObjectAction;

/// What the engine says a view should show: its rows and the sum of one column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Want {
    rows: u64,
    sum: u64,
    /// The view explains instead of listing (char array waste on a dump that cannot waste).
    instead: bool,
}

/// One comparison.
#[derive(Debug, Clone, Copy)]
enum Case {
    /// A summary view in one mode; `col` is the value column summed.
    Summary {
        kind: ViewKind,
        class: bool,
        mode: usize,
        col: usize,
    },
    Find {
        pattern: &'static str,
    },
    BadPattern,
    SameText,
    Props,
    Contents,
}

const CASES: [Case; 15] = [
    Case::Summary {
        kind: ViewKind::Collections,
        class: false,
        mode: 0,
        col: 0,
    },
    Case::Summary {
        kind: ViewKind::Collections,
        class: false,
        mode: 1,
        col: 0,
    },
    Case::Summary {
        kind: ViewKind::Collections,
        class: false,
        mode: 2,
        col: 0,
    },
    Case::Summary {
        kind: ViewKind::Collections,
        class: true,
        mode: 0,
        col: 0,
    },
    Case::Summary {
        kind: ViewKind::Arrays,
        class: false,
        mode: 0,
        col: 1,
    },
    Case::Summary {
        kind: ViewKind::Arrays,
        class: false,
        mode: 1,
        col: 0,
    },
    Case::Summary {
        kind: ViewKind::Arrays,
        class: false,
        mode: 2,
        col: 2,
    },
    Case::Summary {
        kind: ViewKind::DuplicateStrings,
        class: false,
        mode: 0,
        col: 1,
    },
    Case::Summary {
        kind: ViewKind::CharArrayWaste,
        class: false,
        mode: 0,
        col: 1,
    },
    Case::Find { pattern: "a" },
    Case::Find {
        pattern: "^java\\.",
    },
    Case::BadPattern,
    Case::SameText,
    Case::Props,
    Case::Contents,
];

/// The class the collections view is opened for: the most common map.
const MAP_CLASS: &str = "java.util.HashMap";

type Slot<T> = Arc<Mutex<Option<T>>>;

#[derive(Default)]
pub(super) struct State {
    case: usize,
    step: u32,
    since: u64,
    opened: Option<Instant>,
    want: Slot<Result<Want, String>>,
    /// The `HashMap` class, the map the Contents tab is checked on, and its size.
    map: Option<(u32, Option<(u32, u64)>)>,
    /// The string the same-text search was started from, and its engine-side count.
    same: Option<u32>,
    /// Milliseconds from opening to the result, per case.
    times: Vec<(String, f64)>,
}

fn label(c: Case) -> String {
    match c {
        Case::Summary {
            kind, class, mode, ..
        } => format!(
            "{}{}_mode{mode}",
            format!("{kind:?}").to_lowercase(),
            if class { "_for_a_class" } else { "" }
        ),
        Case::Find { pattern } => format!("find_strings_{}", pattern.len()),
        Case::BadPattern => "find_strings_bad_pattern".into(),
        Case::SameText => "strings_with_the_same_text".into(),
        Case::Props => "system_properties".into(),
        Case::Contents => "contents_tab".into(),
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Whether the histogram knows the object of `class`'s row (remote rows know it once its
/// page arrived); if not, shows that row so that its page is fetched.
fn hist_row_loaded(
    m: &Entity<MainView>,
    class: Option<u32>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> bool {
    let Some(t) = m.read(cx).table_of(ViewKind::Histogram, cx) else {
        return true;
    };
    let row = m.read(cx).hist_table(cx).and_then(|h| {
        let h = h.read(cx);
        let src = h.model.source();
        (0..h.count()).find(|&r| src.class_at(r) == class)
    });
    let Some(r) = row else { return true };
    if t.target(r, cx).is_some() {
        return true;
    }
    m.update(cx, |v, cx| v.set_tab(ViewKind::Histogram, window, cx));
    let frac = |n: u64| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    t.set_fraction(frac(r) / frac(t.count(cx).max(1)), cx);
    false
}

/// The engine's answer for a summary case.
fn summary_want(
    heap: &Heap,
    kind: ViewKind,
    class: Option<u32>,
    mode: usize,
) -> Result<Want, String> {
    let t = query_threads();
    heap.with(|q| {
        let set = class.map(|c| ObjectSet::instances_of(q.index, &[c], heap.has_full()));
        let scope = set
            .as_ref()
            .map_or(CollectionScope::Heap, CollectionScope::Set);
        let o = &q.objects;
        let sums = |rows: usize, sum: u64| Want {
            rows: rows as u64,
            sum,
            instead: false,
        };
        Ok(match (kind, mode) {
            (ViewKind::Collections, 0) => {
                let r = collections_by_size(o, scope, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::Collections, 1) => {
                let r = collection_fill_ratio(o, scope, SEGMENTS, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::Collections, _) => {
                let r = map_collision_ratio(o, scope, SEGMENTS, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::Arrays, 0) => {
                let r = arrays_by_size(o, scope, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::Arrays, 1) => {
                let r = array_fill_ratio(o, scope, SEGMENTS, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::Arrays, _) => {
                let r = constant_arrays(o, scope, t).map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.objects).sum())
            }
            (ViewKind::DuplicateStrings, _) => {
                let r = duplicate_strings(
                    o,
                    StringsIn::Heap,
                    2,
                    crate::ui::views::strings::DUPLICATE_GROUPS,
                    200,
                    t,
                )
                .map_err(err)?;
                sums(r.rows.len(), r.rows.iter().map(|x| x.strings).sum())
            }
            _ => {
                let r = char_array_waste(o, StringsIn::Heap, 0, 10_000, t).map_err(err)?;
                Want {
                    rows: r.rows.len() as u64,
                    sum: r.rows.iter().map(|x| x.unused_chars).sum(),
                    instead: !r.applies,
                }
            }
        })
    })
    .map_err(err)?
}

/// Matches of `pattern` over the heap's strings: `(matches, strings read)`.
fn find_want(heap: &Heap, pattern: &Pattern) -> Result<Want, String> {
    heap.with(|q| {
        find_strings(
            &q.objects,
            StringsIn::Heap,
            pattern,
            0,
            0,
            0,
            query_threads(),
        )
        .map(|f| Want {
            rows: f.matches,
            sum: f.strings,
            instead: false,
        })
        .map_err(err)
    })
    .map_err(err)?
}

/// The system properties: all of them, and those a filter for `java` keeps.
fn props_want(heap: &Heap) -> Result<Want, String> {
    heap.with(|q| {
        let p = system_properties(&q.objects).map_err(err)?;
        let entries = p.map_or_else(Vec::new, |p| p.entries);
        let kept = entries
            .iter()
            .filter(|e| {
                [&e.key, &e.value].into_iter().any(|t| {
                    t.as_deref()
                        .is_some_and(|t| t.to_lowercase().contains("java"))
                })
            })
            .count();
        Ok(Want {
            rows: entries.len() as u64,
            sum: kept as u64,
            instead: false,
        })
    })
    .map_err(err)?
}

/// The first of class `c`'s instances with two members or more (up to 10,000 looked at), and
/// its member count.
pub(super) fn pick_map(heap: &Heap, c: u32) -> Option<(u32, u64)> {
    heap.with(|q| {
        let set = ObjectSet::instances_of(q.index, &[c], false);
        set.iter().take(10_000).find_map(|id| {
            let cur = ContentCursor::new(&q.objects, id).ok()?.ok()?;
            let n = cur
                .counted()
                .or_else(|| cur.size().and_then(|s| u64::try_from(s).ok()))?;
            (n >= 2).then_some((id, n))
        })
    })
    .ok()
    .flatten()
}

impl SelfCheck {
    fn ds_step(&mut self, step: u32) {
        self.ds.step = step;
        self.ds.since = self.n;
    }

    fn ds_next(&mut self) {
        self.ds.case += 1;
        self.ds.opened = None;
        self.ds_step(0);
        self.phase_start = Instant::now();
    }

    /// Runs `f` in the background; its answer lands in the case's slot.
    fn ds_expect(&mut self, f: impl FnOnce() -> Result<Want, String> + Send + 'static) {
        let slot: Slot<Result<Want, String>> = Arc::default();
        self.ds.want = slot.clone();
        std::thread::spawn(move || {
            let r = f();
            if let Ok(mut g) = slot.lock() {
                *g = Some(r);
            }
        });
    }

    fn ds_want(&self) -> Option<Result<Want, String>> {
        self.ds.want.lock().ok()?.clone()
    }

    fn ds_time(&mut self, name: &str) {
        if let Some(o) = self.ds.opened {
            self.ds
                .times
                .push((name.to_owned(), round3(o.elapsed().as_secs_f64() * 1e3)));
        }
    }

    /// One step of the data checks.
    #[allow(clippy::too_many_lines)] // one case per arm
    pub(super) fn data(
        &mut self,
        m: &Entity<MainView>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(&case) = CASES.get(self.ds.case) else {
            let times = json!(
                self.ds
                    .times
                    .iter()
                    .map(|(k, v)| json!([k, v]))
                    .collect::<Vec<_>>()
            );
            self.field("data_views_ms", times);
            self.ds = State::default();
            self.next(Phase::Compare);
            return;
        };
        let name = label(case);
        let heap = m.read(cx).heap(cx);
        if self.ds.map.is_none() {
            let c = heap
                .with(|q| classes_named(q.index, MAP_CLASS, false).first().copied())
                .ok()
                .flatten();
            self.ds.map = Some((c.unwrap_or(u32::MAX), None));
        }
        let map_class = self.ds.map.map(|m| m.0).filter(|&c| c != u32::MAX);
        match case {
            Case::Summary {
                kind,
                class,
                mode,
                col,
            } => {
                let arg = match (class, map_class) {
                    (false, _) => Arg::None,
                    (true, Some(c)) => Arg::Class(c),
                    (true, None) => {
                        self.check(&format!("data_{name}"), true, "no HashMap class".into());
                        self.ds_next();
                        return;
                    }
                };
                if self.ds.step == 0 && class && !hist_row_loaded(m, map_class, window, cx) {
                    if self.timed_out(&format!("data_{name}_opens")) {
                        self.ds_next();
                    }
                    return;
                }
                if self.ds.step == 0 {
                    self.ds.opened = Some(Instant::now());
                    let h = heap.clone();
                    let c = match arg {
                        Arg::Class(c) => Some(c),
                        _ => None,
                    };
                    self.ds_expect(move || summary_want(&h, kind, c, mode));
                    if class {
                        // Through the histogram row's action, as a user would.
                        let row = m.read(cx).hist_table(cx).and_then(|t| {
                            let t = t.read(cx);
                            let src = t.model.source();
                            (0..t.count()).find(|&r| src.class_at(r) == c)
                        });
                        match row {
                            Some(r) => {
                                if let Some(t) = m.read(cx).table_of(ViewKind::Histogram, cx) {
                                    t.act(ObjectAction::Collections, r, cx);
                                }
                            }
                            None => m.update(cx, |v, cx| {
                                v.open_view(kind, arg, window, cx);
                            }),
                        }
                    } else {
                        m.update(cx, |v, cx| {
                            v.open_view(kind, arg, window, cx);
                        });
                    }
                    self.ds_step(1);
                    return;
                }
                let Some(view) = m.read(cx).body_for::<SummaryView>(kind, arg) else {
                    if self.timed_out(&format!("data_{name}_opens")) {
                        self.ds_next();
                    }
                    return;
                };
                if self.ds.step == 1 {
                    view.update(cx, |v, cx| v.set_mode(mode, cx));
                    self.ds_step(2);
                    return;
                }
                let (shown, want) = {
                    let v = view.read(cx);
                    let shown = (v.mode() == mode).then(|| {
                        v.explained().map(|instead| {
                            let recs = v.table_entity().map(|t| {
                                let s = t.read(cx).model.source();
                                (s.len() as u64, s.sum(col))
                            });
                            (recs, instead)
                        })
                    });
                    (shown.flatten(), self.ds_want())
                };
                let (Some((recs, instead)), Some(want)) = (shown, want) else {
                    if self.timed_out(&format!("data_{name}")) {
                        self.ds_next();
                    }
                    return;
                };
                self.ds_time(&name);
                let (rows, sum) = recs.unwrap_or((0, 0));
                let ok = match &want {
                    Ok(w) if w.instead => instead,
                    Ok(w) => !instead && rows == w.rows && sum == w.sum,
                    Err(_) => false,
                };
                self.check(
                    &format!("data_{name}_matches_the_engine"),
                    ok,
                    format!(
                        "{rows} rows, sum {sum}, explained instead {instead}; engine {:?}",
                        want.map(|w| (w.rows, w.sum, w.instead))
                    ),
                );
                self.ds_next();
            }
            Case::Find { pattern } => {
                if self.ds.step == 0 {
                    self.ds.opened = Some(Instant::now());
                    let h = heap.clone();
                    self.ds_expect(move || {
                        let p = Pattern::find(pattern).map_err(err)?;
                        find_want(&h, &p)
                    });
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::FindStrings, Arg::None, window, cx);
                    });
                    self.ds_step(1);
                    return;
                }
                let Some(view) = m
                    .read(cx)
                    .body_for::<FindView>(ViewKind::FindStrings, Arg::None)
                else {
                    let _ = self.timed_out(&format!("data_{name}_opens")) && {
                        self.ds_next();
                        true
                    };
                    return;
                };
                if self.ds.step == 1 {
                    view.update(cx, |v, cx| {
                        v.set_whole(false, cx);
                        v.search(pattern.to_owned(), cx);
                    });
                    self.ds_step(2);
                    return;
                }
                let got = view
                    .read(cx)
                    .found
                    .as_ref()
                    .and_then(|f| f.done())
                    .map(|f| (f.matches, f.strings, f.table.read(cx).count()));
                let (Some((matches, strings, rows)), Some(want)) = (got, self.ds_want()) else {
                    if self.timed_out(&format!("data_{name}")) {
                        self.ds_next();
                    }
                    return;
                };
                self.ds_time(&name);
                let ok = want.as_ref().is_ok_and(|w| {
                    w.rows == matches && w.sum == strings && rows == matches.min(FIND_MAX as u64)
                });
                self.check(
                    &format!("data_{name}_matches_the_engine"),
                    ok,
                    format!(
                        "{matches} matches of {strings} strings, {rows} rows; engine {:?}",
                        want.map(|w| (w.rows, w.sum))
                    ),
                );
                self.ds_next();
            }
            Case::BadPattern => {
                let Some(view) = m
                    .read(cx)
                    .body_for::<FindView>(ViewKind::FindStrings, Arg::None)
                else {
                    self.check(&format!("data_{name}"), false, "no search view".into());
                    self.ds_next();
                    return;
                };
                if self.ds.step == 0 {
                    view.update(cx, |v, cx| v.search("(unclosed".into(), cx));
                    self.ds_step(1);
                    return;
                }
                let v = view.read(cx);
                let ok = v.found.is_none() && v.note.is_some();
                self.check(
                    &format!("data_{name}_is_said"),
                    ok,
                    format!("message shown {}", v.note.is_some()),
                );
                self.ds_next();
            }
            Case::SameText => {
                let dup = m.read(cx).table_of(ViewKind::DuplicateStrings, cx);
                if self.ds.step == 0 {
                    let Some(t) = dup.filter(|t| t.count(cx) > 0) else {
                        self.check(&format!("data_{name}"), true, "no duplicates".into());
                        self.ds_next();
                        return;
                    };
                    let Some(example) = t.target(0, cx).map(|t| t.object) else {
                        self.check(&format!("data_{name}"), false, "no string on row 0".into());
                        self.ds_next();
                        return;
                    };
                    self.ds.opened = Some(Instant::now());
                    self.ds.same = Some(example);
                    let h = heap.clone();
                    self.ds_expect(move || {
                        // The strings whose first FIND_CHARS characters are the example's.
                        let text = h
                            .with(|q| {
                                verne_engine::brief(&q.objects, example, FIND_CHARS)
                                    .ok()?
                                    .string
                            })
                            .map_err(err)?
                            .ok_or("not a string")?;
                        let p = Pattern::whole(&crate::ui::views::strings::escape(&text.text))
                            .map_err(err)?;
                        find_want(&h, &p)
                    });
                    m.update(cx, |v, cx| {
                        v.set_tab(ViewKind::DuplicateStrings, window, cx);
                    });
                    t.act(ObjectAction::StringsWithText, 0, cx);
                    self.ds_step(1);
                    return;
                }
                let Some(id) = self.ds.same else { return };
                let got = m
                    .read(cx)
                    .body_for::<FindView>(ViewKind::FindStrings, Arg::Object(id))
                    .and_then(|v| {
                        let v = v.read(cx);
                        v.found.as_ref()?.done().map(|f| f.matches)
                    });
                let (Some(matches), Some(want)) = (got, self.ds_want()) else {
                    if self.timed_out(&format!("data_{name}")) {
                        self.ds_next();
                    }
                    return;
                };
                self.ds_time(&name);
                let ok = want.as_ref().is_ok_and(|w| w.rows == matches) && matches >= 2;
                self.check(
                    &format!("data_{name}_lists_the_strings"),
                    ok,
                    format!("{matches} strings; engine {:?}", want.map(|w| w.rows)),
                );
                self.ds_next();
            }
            Case::Props => {
                if self.ds.step == 0 {
                    self.ds.opened = Some(Instant::now());
                    let h = heap.clone();
                    self.ds_expect(move || props_want(&h));
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::SystemProperties, Arg::None, window, cx);
                    });
                    self.ds_step(1);
                    return;
                }
                let Some(view) = m
                    .read(cx)
                    .body_for::<PropsView>(ViewKind::SystemProperties, Arg::None)
                else {
                    let _ = self.timed_out(&format!("data_{name}"));
                    return;
                };
                let Some(want) = self.ds_want() else { return };
                let Some(t) = view.read(cx).table_entity().cloned() else {
                    if self.timed_out(&format!("data_{name}")) {
                        self.ds_next();
                    }
                    return;
                };
                let rows = t.read(cx).model.source().len() as u64;
                if self.ds.step == 1 {
                    self.ds_time(&name);
                    self.check(
                        &format!("data_{name}_lists_every_property"),
                        want.as_ref().is_ok_and(|w| w.rows == rows),
                        format!("{rows} rows; engine {:?}", want.as_ref().map(|w| w.rows)),
                    );
                    view.update(cx, |v, cx| v.refilter("java", cx));
                    self.ds_step(2);
                    return;
                }
                let ok = want.as_ref().is_ok_and(|w| w.sum == rows);
                self.check(
                    &format!("data_{name}_filter_keeps_the_matching_ones"),
                    ok,
                    format!("{rows} rows; engine {:?}", want.map(|w| w.sum)),
                );
                view.update(cx, |v, cx| v.refilter("", cx));
                self.ds_next();
            }
            Case::Contents => {
                if self.ds.step == 0 {
                    let Some(c) = map_class else {
                        self.check(&format!("data_{name}"), true, "no HashMap class".into());
                        self.ds_next();
                        return;
                    };
                    let Some((id, n)) = pick_map(&heap, c) else {
                        self.check(
                            &format!("data_{name}"),
                            true,
                            "no map of two entries".into(),
                        );
                        self.ds_next();
                        return;
                    };
                    self.ds.map = Some((c, Some((id, n))));
                    self.ds.opened = Some(Instant::now());
                    // The panel shows under a view that lists objects.
                    m.update(cx, |v, cx| {
                        v.open_view(ViewKind::Instances, Arg::Class(c), window, cx);
                        v.panel.update(cx, |p, cx| {
                            p.show(id, cx);
                            p.set_tab(PanelTab::Contents, cx);
                        });
                    });
                    self.ds_step(1);
                    return;
                }
                let Some((_, Some((id, n)))) = self.ds.map else {
                    return;
                };
                let panel = m.read(cx).panel.clone();
                let table = {
                    let p = panel.read(cx);
                    (p.subject == Some(id))
                        .then(|| p.contents.clone())
                        .flatten()
                };
                let Some(t) = table else {
                    if self.timed_out(&format!("data_{name}_shows")) {
                        self.ds_next();
                    }
                    return;
                };
                match self.ds.step {
                    1 => {
                        self.ds_time(&name);
                        let rows = t.count(cx);
                        let tab = panel.read(cx).tab;
                        self.check(
                            &format!("data_{name}_lists_the_members"),
                            rows == n && tab == PanelTab::Contents,
                            format!("{rows} rows, engine {n}, tab {tab:?}"),
                        );
                        t.set_fraction(1.0, cx);
                        self.ds_step(2);
                    }
                    2 if self.n < self.ds.since + 3 => {}
                    _ => {
                        let last = t.count(cx).saturating_sub(1);
                        let any = (0..t.count(cx).min(4)).any(|r| t.target(r, cx).is_some())
                            || t.target(last, cx).is_some();
                        self.check(
                            &format!("data_{name}_rows_name_their_objects"),
                            any,
                            String::new(),
                        );
                        self.ds_next();
                    }
                }
            }
        }
    }
}

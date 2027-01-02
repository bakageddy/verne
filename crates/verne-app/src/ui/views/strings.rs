//! The string views: duplicate strings, finding strings by a pattern, the waste in `char[]`s
//! (dumps before JDK 7u6), and the system properties with a filter.
//!
//! Owned lists and their bounds: the duplicates keep at most [`DUPLICATE_GROUPS`] groups (the
//! engine returns the ones wasting most); a search keeps the ids of its first [`FIND_MAX`]
//! matches (4 bytes each) and says how many more there are; the char array waste keeps at most
//! [`WASTE_ROWS`] arrays; the system properties keep every entry of the one `Properties` map
//! (hundreds in practice), their texts cut at the engine's limit.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    px,
};
use serde::{Deserialize, Serialize};
use verne_engine::{
    FIND_CHARS, Pattern, StringKind, StringsIn, char_array_waste, duplicate_strings, find_strings,
    system_properties,
};

use crate::adapter::Heap;
use crate::data::Src;
use crate::format::{bytes, group_digits, seconds};
use crate::objects::{
    ROW_STRING_CHARS, labelled, object_key, size_cells, size_columns, sort_objects, target_in,
};
use crate::open::query_threads;
use crate::platform;
use crate::records::{Name, Rec, Records, Val};
use crate::remote::FromSpec;
use crate::remote::asks::SearchText;
use crate::remote::proto::RowsKind;
use crate::ui::body::{AnyBody, AnyTable, Body, BodyEvent, DumpState, forward_objects};
use crate::ui::paged::{PagedModel, RowSource};
use crate::ui::registry::Arg;
use crate::ui::style::{Kind, TEXT_SM, pal};
use crate::ui::views::summary::{Built, SummaryKind, open_with};
use crate::ui::views::{Figure, Work, chip, toolbar};
use crate::ui::vtable::{
    Anchor, ColumnSpec, ObjectAction, Row, SortKey, TableEvent, Target, VTable,
};

/// Groups of duplicate strings listed, most waste first.
pub(crate) const DUPLICATE_GROUPS: usize = 10_000;
/// Characters of a duplicate's text kept for its row.
const DUPLICATE_CHARS: usize = 200;
/// Matches of a search whose ids are kept.
pub(crate) const FIND_MAX: usize = 100_000;
/// Arrays the char array waste lists.
const WASTE_ROWS: usize = 10_000;
/// Arrays of fewer unused characters are not listed (MAT's default).
const WASTE_MIN: u64 = 0;

/// Which strings a search reads, with the full stage or without.
fn status_words(full: bool) -> &'static str {
    if full {
        "reachable strings"
    } else {
        "strings (reachable or not, until the dominators are computed)"
    }
}

// ---- duplicate strings ----

pub(crate) fn open_duplicates(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_with(
        s,
        arg,
        "Finding strings with the same text",
        SummaryKind::DuplicateStrings,
        cx,
    )
}

/// Texts held by two strings or more, most waste first: one row per text, the strings that
/// hold it listed from a row's action.
pub(crate) fn build_duplicates(heap: &Arc<Heap>, _: Arg, _: usize) -> Result<Built, String> {
    let d = heap
        .with(|q| {
            duplicate_strings(
                &q.objects,
                StringsIn::Heap,
                2,
                DUPLICATE_GROUPS,
                DUPLICATE_CHARS,
                query_threads(),
            )
        })
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let recs = d
        .rows
        .iter()
        .map(|r| {
            let text = if r.complete {
                r.text.clone()
            } else {
                format!("{}\u{2026}", r.text)
            };
            Rec::new(
                Name::Text(text.into()),
                None,
                vec![
                    Val::Num(r.length),
                    Val::Num(r.strings),
                    Val::Num(r.value_arrays),
                    Val::Bytes(r.wasted_bytes),
                    Val::Share(r.wasted_bytes),
                ],
            )
            .target(Some(Target {
                object: r.example,
                class: heap.class_of(r.example),
            }))
        })
        .collect();
    let cols = vec![
        ColumnSpec::text("Text", 360.).flexible(),
        ColumnSpec::number("Length", 100.),
        ColumnSpec::number("Strings", 110.),
        ColumnSpec::number("Distinct arrays", 140.),
        ColumnSpec::number("Wasted bytes", 140.),
        ColumnSpec::share("% of the waste", 150.),
    ];
    let figures = vec![
        Figure::new("Strings read", group_digits(d.strings), ""),
        Figure::new(
            "Duplicated",
            group_digits(d.duplicated_strings),
            format!("in {} texts", group_digits(d.groups)),
        ),
        Figure::new(
            "Wasted",
            bytes(d.wasted_bytes),
            "one copy of each text would do",
        ),
        Figure::new(
            "Unreadable",
            group_digits(d.unreadable),
            "no characters in the dump",
        ),
    ];
    let shown = if d.groups > d.rows.len() as u64 {
        format!(
            "the {} wasting most of {} texts",
            group_digits(d.rows.len() as u64),
            group_digits(d.groups)
        )
    } else {
        format!("{} texts", group_digits(d.groups))
    };
    let status = format!(
        "Texts held by two {} or more: {shown}. Enter lists a text's strings",
        status_words(heap.has_full())
    );
    Ok(Built::new(
        // The engine's order: most waste first.
        Records::list(heap.clone(), cols, recs, d.wasted_bytes).by(4, true),
        status,
    )
    .figures(figures)
    .action(ObjectAction::StringsWithText))
}

// ---- waste in char arrays ----

pub(crate) fn open_char_waste(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_with(
        s,
        arg,
        "Reading the strings' character arrays",
        SummaryKind::CharWaste,
        cx,
    )
}

fn layout_words(k: StringKind) -> &'static str {
    match k {
        StringKind::Compact => {
            "a byte[] and a coder each (compact strings, JDK 9 and later): a string's array is its own, whole"
        }
        StringKind::Chars => "a whole char[] each (JDK 7u6 to 8): no string uses part of an array",
        StringKind::CharSlices => "a part of a char[] (JDK 6 to 7u5)",
    }
}

/// The `char[]`s strings of the oldest layout use only part of; an explanation instead when
/// the dump's strings cannot waste any.
pub(crate) fn build_char_waste(heap: &Arc<Heap>, _: Arg, _: usize) -> Result<Built, String> {
    let w = heap
        .with(|q| {
            char_array_waste(
                &q.objects,
                StringsIn::Heap,
                WASTE_MIN,
                WASTE_ROWS,
                query_threads(),
            )
        })
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let recs = w
        .rows
        .iter()
        .map(|r| {
            Rec::new(
                Name::Object(r.array),
                Some(Kind::Array),
                vec![
                    Val::Num(r.length),
                    Val::Num(r.unused_chars),
                    Val::Bytes(r.wasted_bytes),
                    Val::Num(r.strings),
                    Val::Share(r.wasted_bytes),
                ],
            )
            .target(Some(Target {
                object: r.array,
                class: heap.class_of(r.array),
            }))
        })
        .collect();
    let cols = vec![
        ColumnSpec::name("Character array", 360.),
        ColumnSpec::number("Length", 110.),
        ColumnSpec::number("Unused characters", 160.),
        ColumnSpec::number("Wasted bytes", 140.),
        ColumnSpec::number("Strings", 100.),
        ColumnSpec::share("% of the waste", 150.),
    ];
    let mut b = Built::new(
        // The engine's order: most unused characters first.
        Records::list(heap.clone(), cols, recs, w.wasted_bytes).by(2, true),
        format!(
            "Character arrays strings use only part of{}",
            if w.referrers_checked {
                ""
            } else {
                " (referrers other than strings are checked once the dominators are computed)"
            }
        ),
    );
    if w.applies {
        b = b.figures(vec![
            Figure::new("Arrays", group_digits(w.arrays), "used in part"),
            Figure::new("Unused characters", group_digits(w.unused_chars), ""),
            Figure::new("Wasted", bytes(w.wasted_bytes), ""),
        ]);
    } else {
        b.instead = Some((
            "No waste in character arrays in this dump".to_owned(),
            format!(
                "Strings here hold their text in {}. Only JDK 6 to 7u5 strings share a larger char[] and leave part of it unused.",
                layout_words(w.layout)
            ),
        ));
    }
    Ok(b)
}

// ---- a list of objects ----

/// What find strings searches for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FindSpec {
    /// The regular expression.
    pub pattern: String,
    /// The pattern matches the whole text (else: it is found in the text).
    pub whole: bool,
    /// `(column, descending)`, else by object id.
    pub sort: Option<(u32, bool)>,
}

impl FindSpec {
    /// The pattern as the search reads it, or why it cannot.
    pub(crate) fn compiled(&self) -> Result<Pattern, String> {
        if self.whole {
            Pattern::whole(&self.pattern)
        } else {
            Pattern::find(&self.pattern)
        }
        .map_err(|e| e.to_string())
    }
}

/// What a search found besides the strings it lists.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct FindInfo {
    /// Strings that match (more than are listed past [`FIND_MAX`]).
    pub matches: u64,
    /// Strings searched.
    pub strings: u64,
    pub seconds: f64,
    /// Why the search failed.
    pub error: Option<String>,
}

/// The strings a search found, formatted a page at a time as the instance list is.
pub(crate) struct IdList {
    heap: Arc<Heap>,
    pub ids: Vec<u32>,
    base: u64,
    sort: Option<(usize, bool)>,
    info: FindInfo,
}

impl IdList {
    /// The strings `spec` finds (the first [`FIND_MAX`]), by object id.
    fn find(heap: &Arc<Heap>, spec: &FindSpec) -> Self {
        let t = web_time::Instant::now();
        let found = spec.compiled().and_then(|pattern| {
            heap.with(|q| {
                find_strings(
                    &q.objects,
                    StringsIn::Heap,
                    &pattern,
                    0,
                    FIND_MAX,
                    0,
                    query_threads(),
                )
                .map(|f| (f.page.iter().map(|b| b.id).collect(), f.matches, f.strings))
                .map_err(|e| e.to_string())
            })
            .map_err(|e| e.to_string())?
        });
        let seconds = t.elapsed().as_secs_f64();
        let (ids, info) = match found {
            Ok((ids, matches, strings)) => (
                ids,
                FindInfo {
                    matches,
                    strings,
                    seconds,
                    error: None,
                },
            ),
            Err(e) => (
                Vec::new(),
                FindInfo {
                    seconds,
                    error: Some(e),
                    ..FindInfo::default()
                },
            ),
        };
        Self {
            heap: Arc::clone(heap),
            ids,
            base: heap.reachable_bytes(),
            sort: None,
            info,
        }
    }

    /// The same strings ordered by column `col`.
    pub(crate) fn sorted(&self, col: usize, descending: bool) -> Self {
        let mut ids = self.ids.clone();
        sort_objects(&self.heap, &mut ids, col, descending);
        Self {
            heap: Arc::clone(&self.heap),
            ids,
            base: self.base,
            sort: Some((col, descending)),
            info: self.info.clone(),
        }
    }
}

impl FromSpec for IdList {
    const KIND: RowsKind = RowsKind::FoundStrings;
    type Spec = FindSpec;
    type Info = FindInfo;

    fn build(heap: &Arc<Heap>, spec: &FindSpec) -> Self {
        let list = Self::find(heap, spec);
        match spec.sort {
            Some((col, desc)) => list.sorted(usize::try_from(col).unwrap_or(usize::MAX), desc),
            None => list,
        }
    }

    fn info(&self) -> FindInfo {
        self.info.clone()
    }
}

impl RowSource for IdList {
    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![ColumnSpec::name("String", 420.), s, r, p]
    }

    fn row_count(&self) -> u64 {
        self.ids.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        self.heap
            .with(|q| {
                rows.filter_map(|r| self.ids.get(usize::try_from(r).ok()?).copied())
                    .map(|id| {
                        let [a, b, c] = size_cells(q, id, self.base);
                        let (label, kind) = labelled(q, id, ROW_STRING_CHARS);
                        let cells: [SharedString; 4] = [label.into(), a, b, c];
                        Row::from(cells).with_kind(kind)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        self.ids.get(usize::try_from(row).ok()?).copied()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        self.ids.iter().position(|&id| id == key).map(|p| p as u64)
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = *self.ids.get(usize::try_from(row).ok()?)?;
        self.heap.with(|q| target_in(q, id)).ok()
    }

    /// Every column; the retained ones with the full stage.
    fn sortable(&self, col: usize) -> bool {
        col < 2 || (col < 4 && self.heap.has_full())
    }

    /// Listed by object id (no column's order) until a header is clicked.
    fn sort_order(&self) -> Option<(usize, bool)> {
        self.sort
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        object_key(&self.heap, *self.ids.get(usize::try_from(row).ok()?)?, col)
    }

    /// The view sorts: it lists the strings again, or sorts the copy it has.
    fn owner_sorts(&self) -> bool {
        true
    }
}

// ---- find strings ----

pub(crate) type FoundTable = VTable<PagedModel<IdList>>;

/// What a search found.
pub(crate) struct Found {
    pub table: Entity<FoundTable>,
    pub matches: u64,
    pub strings: u64,
    pub seconds: f64,
}

pub(crate) struct FindView {
    state: Entity<DumpState>,
    pub input: Entity<InputState>,
    /// The pattern matches the whole text (else: it is found in the text).
    pub whole: bool,
    /// The pattern searched for last.
    pub pattern: String,
    /// Said above the results: a bad pattern, or how a cut text is matched.
    pub note: Option<SharedString>,
    pub found: Option<Work<Found>>,
    /// A sort in flight (the table stays until it lands).
    pub pending: Option<SharedString>,
    generation: u64,
    /// Bumped by each sort: only the last one's rows replace the table's.
    sort_generation: u64,
    _subs: Vec<Subscription>,
    /// The table's: its object actions and its sorts.
    table_subs: Vec<Subscription>,
}

/// A regular expression matching `text` literally.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub(crate) fn open_find(
    state: &Entity<DumpState>,
    arg: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A regular expression found in the text (Enter searches)")
        });
        let subs = vec![cx.subscribe_in(
            &input,
            window,
            |this: &mut FindView, s, e: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = e {
                    let text = s.read(cx).value().to_string();
                    this.search(text, cx);
                }
            },
        )];
        let mut v = FindView {
            state,
            input,
            whole: false,
            pattern: String::new(),
            note: None,
            found: None,
            pending: None,
            generation: 0,
            sort_generation: 0,
            _subs: subs,
            table_subs: Vec::new(),
        };
        // Opened for one string: the strings with its text.
        if let Arg::Object(id) = arg {
            v.same_text_as(id, window, cx);
        }
        v
    }))
}

impl FindView {
    /// Searches for the strings with the text of string `id`: its first [`FIND_CHARS`]
    /// characters, matched whole (the engine matches that many characters of each string).
    fn same_text_as(&mut self, id: u32, window: &mut Window, cx: &mut Context<Self>) {
        let data = self.state.read(cx).data.clone();
        data.ask_then_in(SearchText { id }, self, window, cx, |this, text, window, cx| {
            let Some(s) = text.ok().flatten() else {
                this.note = Some("That object is not a string with a text to look for".into());
                cx.notify();
                return;
            };
            let pattern = escape(&s.text);
            this.whole = true;
            this.input
                .update(cx, |i, cx| i.set_value(pattern.clone(), window, cx));
            this.search(pattern, cx);
            if !s.complete {
                this.note = Some(
                    format!(
                        "The text is longer than {} characters: strings are matched on their first {}, so longer strings that start the same way are listed too.",
                        group_digits(FIND_CHARS as u64),
                        group_digits(FIND_CHARS as u64)
                    )
                    .into(),
                );
            }
        });
    }

    pub(crate) fn set_whole(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.whole != on {
            self.whole = on;
            if !self.pattern.is_empty() {
                let p = self.pattern.clone();
                self.search(p, cx);
            }
            cx.notify();
        }
    }

    /// Runs the search in the background (a pass over every string).
    pub(crate) fn search(&mut self, text: String, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.note = None;
        self.pattern.clone_from(&text);
        if text.is_empty() {
            self.found = None;
            cx.notify();
            return;
        }
        let spec = FindSpec {
            pattern: text,
            whole: self.whole,
            sort: None,
        };
        if let Err(e) = spec.compiled() {
            self.found = None;
            self.note = Some(format!("Not a regular expression this search reads: {e}").into());
            cx.notify();
            return;
        }
        self.found = Some(Work::running("Searching every string"));
        self.pending = None;
        cx.emit(BodyEvent::Changed);
        let work = self.state.read(cx).data.rows::<IdList>(spec, cx);
        cx.spawn(async move |this, cx| {
            let found = work.await.and_then(|src| {
                let info = src.info()?;
                match info.error.clone() {
                    Some(e) => Err(e),
                    None => Ok((info, src)),
                }
            });
            let _ = this.update(cx, |this: &mut Self, cx| {
                if this.generation != generation {
                    return;
                }
                this.found = Some(match found {
                    Err(e) => Work::Failed(e.into()),
                    Ok((info, src)) => Work::Done(this.found_table(&info, src, cx)),
                });
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The table of what a search found.
    fn found_table(&mut self, info: &FindInfo, src: Src<IdList>, cx: &mut Context<Self>) -> Found {
        let shown = src.row_count();
        let matches = info.matches;
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::over(src), cx);
            t.status = if matches > shown {
                format!(
                    "The first {} of {} matches, by object id",
                    group_digits(shown),
                    group_digits(matches)
                )
            } else {
                format!("{} matches, by object id", group_digits(matches))
            }
            .into();
            t
        });
        self.table_subs = vec![
            forward_objects(&table, cx),
            cx.subscribe(&table, |this, t, e: &TableEvent, cx| {
                if let TableEvent::Sort { col, descending } = *e {
                    let src = t.read(cx).model.src().clone();
                    this.sort(src, col, descending, cx);
                }
            }),
        ];
        Found {
            table,
            matches,
            strings: info.strings,
            seconds: info.seconds,
        }
    }

    /// Orders the strings found by a column: remote ones are listed again with the sort, the
    /// ones here are sorted as a copy.
    fn sort(&mut self, from: Src<IdList>, col: usize, descending: bool, cx: &mut Context<Self>) {
        self.sort_generation += 1;
        let (generation, sort_generation) = (self.generation, self.sort_generation);
        let work: Task<Result<Src<IdList>, String>> = match from {
            Src::Direct(list) => platform::background(cx, move || {
                Ok(Src::Direct(Arc::new(list.sorted(col, descending))))
            }),
            _ => self.state.read(cx).data.rows::<IdList>(
                FindSpec {
                    pattern: self.pattern.clone(),
                    whole: self.whole,
                    sort: Some((u32::try_from(col).unwrap_or(u32::MAX), descending)),
                },
                cx,
            ),
        };
        self.pending = Some("Sorting the strings".into());
        cx.emit(BodyEvent::Changed);
        cx.spawn(async move |this, cx| {
            let sorted = work.await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                if (this.generation, this.sort_generation) != (generation, sort_generation) {
                    return;
                }
                this.pending = None;
                if let Some(Work::Done(f)) = &this.found {
                    f.table.update(cx, |t, cx| match sorted {
                        Ok(src) => t.replace(Anchor::Top, src, cx),
                        Err(e) => {
                            t.status = format!("The strings cannot be sorted: {e}").into();
                            cx.notify();
                        }
                    });
                }
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn table_entity(&self) -> Option<&Entity<FoundTable>> {
        self.found.as_ref()?.done().map(|f| &f.table)
    }
}

impl EventEmitter<BodyEvent> for FindView {}

impl Body for FindView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table_entity()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.pending.clone().or_else(|| self.found.as_ref()?.busy())
    }

    fn set_heap(&mut self, _heap: Arc<Heap>, _: &mut Window, cx: &mut Context<Self>) {
        // Reachable strings only, with the full stage.
        if !self.pattern.is_empty() {
            let p = self.pattern.clone();
            self.search(p, cx);
        }
    }

    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.input.update(cx, |s, cx| s.focus(window, cx));
        true
    }
}

impl Render for FindView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let whole = self.whole;
        let summary: Option<SharedString> = match &self.found {
            Some(Work::Done(f)) => Some(
                format!(
                    "{} of {} {} match, in {}",
                    group_digits(f.matches),
                    group_digits(f.strings),
                    status_words(self.state.read(cx).info.has_full),
                    seconds(f.seconds)
                )
                .into(),
            ),
            _ => None,
        };
        let body = match &self.found {
            None => crate::ui::style::centred_state(
                crate::ui::style::StateTone::Empty,
                if self.note.is_some() {
                    "No search"
                } else {
                    "Find strings by their text"
                },
                Some(
                    "Type a regular expression and press Enter: strings whose text contains a match are listed (Whole text: the whole text must match)."
                        .into(),
                ),
                None,
                p,
            )
            .into_any_element(),
            Some(Work::Done(f)) => f.table.clone().into_any_element(),
            Some(w) => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        };
        v_flex()
            .size_full()
            .child(
                toolbar(cx)
                    .child(
                        div()
                            .w(px(420.))
                            .child(Input::new(&self.input).cleanable(true).small()),
                    )
                    .child(
                        chip("whole", "Whole text", whole, cx).on_click(
                            cx.listener(move |this, _, _, cx| this.set_whole(!whole, cx)),
                        ),
                    )
                    .children(summary.map(|s| {
                        div()
                            .text_size(px(TEXT_SM))
                            .text_color(p.text_muted)
                            .whitespace_nowrap()
                            .child(s)
                    })),
            )
            .children(self.note.clone().map(|n| {
                div()
                    .px(px(crate::ui::style::sp::L))
                    .py(px(crate::ui::style::sp::S))
                    .text_size(px(TEXT_SM))
                    .text_color(p.warning)
                    .child(n)
            }))
            .child(div().flex_1().min_h_0().child(body))
    }
}

// ---- system properties ----

/// One property, as shown.
#[derive(Debug, Clone)]
pub(crate) struct PropRow {
    pub key: SharedString,
    pub value: SharedString,
    /// The value's object, else the key's.
    pub object: Option<u32>,
}

/// Which system properties to list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PropsSpec {
    /// Text the key or the value contains (any case); empty for all.
    pub filter: String,
    /// `(column, descending)`: key or value.
    pub sort: (u32, bool),
}

/// What the properties' view shows besides the rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PropsInfo {
    /// Properties in all, filtered or not.
    pub all: u64,
    /// Where the properties were found, or why they could not be read.
    pub note: Result<String, String>,
}

/// The properties that pass the filter.
pub(crate) struct Props {
    heap: Arc<Heap>,
    rows: Arc<Vec<PropRow>>,
    /// Indexes into `rows`, in the order of `sort`.
    shown: Vec<u32>,
    /// `(column, descending)`: key or value, ties by index.
    sort: (usize, bool),
    /// Where the properties were found, or why they could not be read.
    note: Arc<Result<String, String>>,
}

impl Props {
    fn filtered(
        heap: Arc<Heap>,
        rows: Arc<Vec<PropRow>>,
        filter: &str,
        sort: (usize, bool),
        note: Arc<Result<String, String>>,
    ) -> Self {
        let needle = filter.to_lowercase();
        let shown = (0..u32::try_from(rows.len()).unwrap_or(u32::MAX))
            .filter(|&i| {
                needle.is_empty()
                    || rows.get(i as usize).is_some_and(|r| {
                        r.key.to_lowercase().contains(&needle)
                            || r.value.to_lowercase().contains(&needle)
                    })
            })
            .collect();
        let mut me = Self {
            heap,
            rows,
            shown,
            sort,
            note,
        };
        me.order();
        me
    }

    /// The same properties with another filter.
    pub(crate) fn refiltered(&self, filter: &str) -> Self {
        Self::filtered(
            Arc::clone(&self.heap),
            Arc::clone(&self.rows),
            filter,
            self.sort,
            Arc::clone(&self.note),
        )
    }

    /// The same properties ordered by column `col`.
    pub(crate) fn sorted(&self, col: usize, descending: bool) -> Self {
        let mut me = Self {
            heap: self.heap.clone(),
            rows: self.rows.clone(),
            shown: self.shown.clone(),
            sort: (col, descending),
            note: self.note.clone(),
        };
        me.order();
        me
    }

    fn text(&self, i: u32, col: usize) -> &str {
        self.rows
            .get(i as usize)
            .map_or("", |r| if col == 0 { &r.key } else { &r.value })
    }

    /// Sorts `shown` by `sort`.
    fn order(&mut self) {
        let (col, desc) = self.sort;
        let mut shown = std::mem::take(&mut self.shown);
        shown.sort_by(|&a, &b| {
            let o = self.text(a, col).cmp(self.text(b, col));
            (if desc { o.reverse() } else { o }).then(a.cmp(&b))
        });
        self.shown = shown;
    }

    pub(crate) fn len(&self) -> usize {
        self.shown.len()
    }

    fn row(&self, row: u64) -> Option<&PropRow> {
        let i = *self.shown.get(usize::try_from(row).ok()?)?;
        self.rows.get(i as usize)
    }
}

impl RowSource for Props {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::mono("Key", 320.),
            ColumnSpec::text("Value", 600.).flexible(),
        ]
    }

    fn row_count(&self) -> u64 {
        self.shown.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        rows.filter_map(|r| self.row(r))
            .map(|p| Row::from([p.key.clone(), p.value.clone()]))
            .collect()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        self.shown.get(usize::try_from(row).ok()?).copied()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        self.shown.iter().position(|&i| i == key).map(|p| p as u64)
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = self.row(row)?.object?;
        self.heap.with(|q| target_in(q, id)).ok()
    }

    fn sortable(&self, col: usize) -> bool {
        col < 2
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        let i = *self.shown.get(usize::try_from(row).ok()?)?;
        Some(SortKey::Text(self.text(i, col).to_owned()))
    }

    /// The view sorts: it sorts the copy it has, or lists the properties again.
    fn owner_sorts(&self) -> bool {
        true
    }
}

impl FromSpec for Props {
    const KIND: RowsKind = RowsKind::Properties;
    type Spec = PropsSpec;
    type Info = PropsInfo;

    fn build(heap: &Arc<Heap>, spec: &PropsSpec) -> Self {
        let (rows, note) = match read_props(heap) {
            Ok((rows, words)) => (rows, Ok(words)),
            Err(e) => (Vec::new(), Err(e)),
        };
        let (col, desc) = spec.sort;
        Self::filtered(
            Arc::clone(heap),
            Arc::new(rows),
            &spec.filter,
            (usize::try_from(col).unwrap_or(usize::MAX), desc),
            Arc::new(note),
        )
    }

    fn info(&self) -> PropsInfo {
        PropsInfo {
            all: self.rows.len() as u64,
            note: (*self.note).clone(),
        }
    }
}

pub(crate) type PropTable = VTable<PagedModel<Props>>;

pub(crate) struct PropsView {
    state: Entity<DumpState>,
    pub filter: Entity<InputState>,
    pub table: Work<Entity<PropTable>>,
    /// A listing with a new filter or sort in flight (the table stays until it lands).
    pub pending: Option<SharedString>,
    /// `(column, descending)` asked for last.
    sort: (usize, bool),
    generation: u64,
    _subs: Vec<Subscription>,
    /// The table's: its object actions and its sorts.
    table_subs: Vec<Subscription>,
}

pub(crate) fn open_props(
    state: &Entity<DumpState>,
    _: Arg,
    window: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    let state = state.clone();
    Rc::new(cx.new(|cx| {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter keys and values"));
        let subs = vec![
            cx.subscribe(&filter, |this: &mut PropsView, s, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    let text = s.read(cx).value().to_string();
                    this.refilter(&text, cx);
                }
            }),
        ];
        let mut v = PropsView {
            state,
            filter,
            table: Work::running("Reading the system properties"),
            pending: None,
            sort: (0, false),
            generation: 0,
            _subs: subs,
            table_subs: Vec::new(),
        };
        v.list(String::new(), cx);
        v
    }))
}

/// The properties with their texts (strings of other kinds and nulls say so).
fn read_props(heap: &Heap) -> Result<(Vec<PropRow>, String), String> {
    heap.with(|q| {
        let Some(p) = system_properties(&q.objects).map_err(|e| e.to_string())? else {
            return Ok((
                Vec::new(),
                "No java.lang.System with readable properties in this dump".to_owned(),
            ));
        };
        let text = |t: Option<String>, address: u64| match (t, address) {
            (Some(t), _) => t,
            (None, 0) => "null".to_owned(),
            (None, a) => format!("(not a string: {a:#x})"),
        };
        let rows = p
            .entries
            .into_iter()
            .map(|e| {
                let object = [e.value_address, e.key_address]
                    .into_iter()
                    .filter(|&a| a != 0)
                    .find_map(|a| q.objects.id_at(a));
                let mut value = text(e.value, e.value_address);
                if !e.complete {
                    value.push('\u{2026}');
                }
                PropRow {
                    key: text(e.key, e.key_address).into(),
                    value: value.into(),
                    object,
                }
            })
            .collect::<Vec<_>>();
        let words = format!(
            "{} properties of java.lang.System.{} (read as {})",
            group_digits(rows.len() as u64),
            p.field,
            p.layout
        );
        Ok((rows, words))
    })
    .map_err(|e| e.to_string())?
}

/// The footer of the properties that pass `filter`.
fn props_status(filter: &str, shown: u64, info: &PropsInfo) -> SharedString {
    if filter.is_empty() {
        info.note.clone().unwrap_or_else(|e| e).into()
    } else {
        format!(
            "{} of {} properties contain the text",
            group_digits(shown),
            group_digits(info.all)
        )
        .into()
    }
}

impl PropsView {
    /// Lists the properties that pass `filter`, in the order asked for last, in the
    /// background.
    fn list(&mut self, filter: String, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let (col, desc) = self.sort;
        let spec = PropsSpec {
            filter,
            sort: (u32::try_from(col).unwrap_or(u32::MAX), desc),
        };
        let work = self.state.read(cx).data.rows::<Props>(spec, cx);
        if self.table.done().is_some() {
            self.pending = Some("Listing the system properties".into());
            cx.emit(BodyEvent::Changed);
        }
        cx.spawn(async move |this, cx| {
            let list = work.await.and_then(|src| Ok((src.info()?, src)));
            let _ = this.update(cx, |this: &mut Self, cx| {
                if this.generation != generation {
                    return;
                }
                this.pending = None;
                this.arrived(list, cx);
                cx.emit(BodyEvent::Changed);
                cx.notify();
            });
        })
        .detach();
    }

    fn arrived(&mut self, list: Result<(PropsInfo, Src<Props>), String>, cx: &mut Context<Self>) {
        let list = list.and_then(|(info, src)| match &info.note {
            Ok(_) => Ok((info, src)),
            Err(e) => Err(e.clone()),
        });
        let (info, src) = match list {
            Ok(list) => list,
            Err(e) => {
                if let Work::Done(t) = &self.table {
                    t.update(cx, |t, cx| {
                        t.status = format!("The system properties cannot be listed: {e}").into();
                        cx.notify();
                    });
                } else {
                    self.table = Work::Failed(e.into());
                }
                return;
            }
        };
        let filter = self.filter.read(cx).value().to_string();
        let status = props_status(&filter, src.row_count(), &info);
        if let Work::Done(t) = &self.table {
            t.update(cx, |t, cx| {
                t.status = status;
                t.replace(Anchor::Top, src, cx);
            });
            return;
        }
        let table = cx.new(|cx| {
            let mut t = VTable::new(PagedModel::over(src), cx);
            t.status = status;
            t
        });
        self.table_subs = vec![
            forward_objects(&table, cx),
            cx.subscribe(&table, |this, t, e: &TableEvent, cx| {
                if let TableEvent::Sort { col, descending } = *e {
                    let src = t.read(cx).model.src().clone();
                    this.resort(&src, col, descending, cx);
                }
            }),
        ];
        self.table = Work::Done(table);
        // A filter typed while the properties were read.
        if !filter.is_empty() {
            self.refilter(&filter, cx);
        }
    }

    /// Filters the properties again: the ones here as they were read, remote ones listed
    /// again.
    pub(crate) fn refilter(&mut self, text: &str, cx: &mut Context<Self>) {
        let Work::Done(t) = &self.table else {
            return;
        };
        let Src::Direct(props) = t.read(cx).model.src().clone() else {
            self.list(text.to_owned(), cx);
            return;
        };
        let src = props.refiltered(text);
        let status = props_status(text, src.row_count(), &src.info());
        t.update(cx, |t, cx| {
            t.status = status;
            t.replace(Anchor::Top, Src::Direct(Arc::new(src)), cx);
        });
        cx.notify();
    }

    /// Orders the properties by a column: the ones here as a copy, remote ones listed again.
    fn resort(&mut self, from: &Src<Props>, col: usize, descending: bool, cx: &mut Context<Self>) {
        self.sort = (col, descending);
        let Src::Direct(props) = from else {
            let filter = self.filter.read(cx).value().to_string();
            self.list(filter, cx);
            return;
        };
        let sorted = Src::Direct(Arc::new(props.sorted(col, descending)));
        if let Work::Done(t) = &self.table {
            t.update(cx, |t, cx| t.replace(Anchor::Top, sorted, cx));
        }
        cx.notify();
    }

    pub(crate) fn table_entity(&self) -> Option<&Entity<PropTable>> {
        self.table.done()
    }
}

impl EventEmitter<BodyEvent> for PropsView {}

impl Body for PropsView {
    fn table(&self) -> Option<Rc<dyn AnyTable>> {
        self.table
            .done()
            .map(|t| Rc::new(t.clone()) as Rc<dyn AnyTable>)
    }

    fn busy(&self, _cx: &App) -> Option<SharedString> {
        self.pending.clone().or_else(|| self.table.busy())
    }

    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.filter.update(cx, |s, cx| s.focus(window, cx));
        true
    }
}

impl Render for PropsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.table {
            Work::Done(t) => t.clone().into_any_element(),
            w => w
                .state(cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
        };
        v_flex()
            .size_full()
            .child(
                toolbar(cx).child(
                    div()
                        .w(px(360.))
                        .child(Input::new(&self.filter).cleanable(true).small()),
                ),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::escape;

    #[test]
    fn escaped_texts_match_themselves_only() {
        for t in ["a.b", "x+y*(z)", "[^$]", "plain", "a|b\\c", ""] {
            let p = verne_engine::Pattern::whole(&escape(t)).expect("a pattern");
            assert!(p.is_match(t), "{t}");
            assert!(!p.is_match(&format!("{t}!")), "{t}");
        }
    }
}

//! Questions about the text of `java.lang.String`s (Eclipse MAT's "Java Basics" queries):
//! duplicate strings (MAT's `group_by_value` on strings), strings matching a regular
//! expression (`find_strings`) and the bytes that strings of the oldest layout leave unused in
//! the `char[]` they share (`waste_in_char_arrays`).
//!
//! All three read the texts in the two passes of [`crate::strings`].
//!
//! Duplicate strings group texts by a 64-bit hash of their characters and their length, not by
//! the characters themselves: two different texts of one length are merged only if their hashes
//! collide (the hash covers the length), about once in 10^6 dumps of six million distinct
//! strings. Memory: 16 bytes per string (hash, string, array) in one table made once the
//! strings are counted, sorted in place, then the groups.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64};

use serde::Serialize;

use crate::inspect::{ObjectBrief, brief};
use crate::objects::{JavaString, Objects, QueryError};
use crate::pattern::Pattern;
use crate::sets::ObjectSet;
use crate::strings::{
    StrText, StringKind, StringLayout, StringScope, Visit, for_each_string, for_each_string_until,
    string_text, write_string_text,
};

/// Which strings a query reads.
#[derive(Debug, Clone, Copy)]
pub enum StringsIn<'s> {
    /// Every string (the reachable ones with the full stage).
    Heap,
    /// The strings in a set (other members are left out).
    Set(&'s ObjectSet),
}

impl<'s> From<StringsIn<'s>> for StringScope<'s> {
    fn from(s: StringsIn<'s>) -> Self {
        match s {
            StringsIn::Heap => Self::Heap,
            StringsIn::Set(s) => Self::Set(s),
        }
    }
}

/// A text shared by several strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateRow {
    /// The text, cut at the characters asked for.
    pub text: String,
    /// Its length in UTF-16 units.
    pub length: u64,
    /// Whether `text` is all of it.
    pub complete: bool,
    /// Strings with this text.
    pub strings: u64,
    /// Their shallow sizes (the `String` objects, as MAT's Shallow Heap).
    pub shallow_bytes: u64,
    /// Distinct character arrays they use.
    pub value_arrays: u64,
    /// What a single copy would save: every string but one, and every distinct array but one.
    pub wasted_bytes: u64,
    /// One of the strings.
    pub example: u32,
}

/// Duplicate strings, largest waste first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateStrings {
    /// How the dump's strings hold their text.
    pub layout: StringKind,
    /// Strings read.
    pub strings: u64,
    /// Strings whose characters could not be read (no array, or not in the dump).
    pub unreadable: u64,
    /// Texts held by at least `min_count` strings.
    pub groups: u64,
    /// Their strings.
    pub duplicated_strings: u64,
    /// The waste of all those groups.
    pub wasted_bytes: u64,
    /// The first `limit` groups, most waste first.
    pub rows: Vec<DuplicateRow>,
}

fn layout_of(objects: &Objects<'_, '_>) -> Result<StringLayout, QueryError> {
    StringLayout::of(objects.view).ok_or_else(|| QueryError::NoClass("java.lang.String".into()))
}

/// Texts held by at least `min_count` strings (at least 2), with their counts and waste; the
/// `limit` groups wasting most, texts cut at `max_chars`.
pub fn duplicate_strings(
    objects: &Objects<'_, '_>,
    scope: StringsIn<'_>,
    min_count: u64,
    limit: usize,
    max_chars: usize,
    threads: usize,
) -> Result<DuplicateStrings, QueryError> {
    let layout = layout_of(objects)?;
    let never = AtomicBool::new(false);
    let mut d = duplicate_groups(objects, &layout, scope, min_count, threads, &never)?
        .ok_or(QueryError::NoDump)?;
    d.rows.truncate(limit);
    for g in &mut d.rows {
        if let Some((text, length, complete)) = string_text(objects, &layout, g.example, max_chars)?
        {
            g.text = text;
            g.length = length;
            g.complete = complete;
        }
    }
    Ok(d)
}

/// Every group of [`duplicate_strings`] without its text (`text` empty, `length` 0,
/// `complete` false: read them with [`StringReader`] from `example`, for the groups wanted),
/// most waste first; `Ok(None)` when `stop` was set before the pass ended (it is checked at
/// every record).
pub fn duplicate_string_groups(
    objects: &Objects<'_, '_>,
    scope: StringsIn<'_>,
    min_count: u64,
    threads: usize,
    stop: &AtomicBool,
) -> Result<Option<DuplicateStrings>, QueryError> {
    let layout = layout_of(objects)?;
    duplicate_groups(objects, &layout, scope, min_count, threads, stop)
}

#[allow(clippy::too_many_lines)] // the table, then the groups
fn duplicate_groups(
    objects: &Objects<'_, '_>,
    layout: &StringLayout,
    scope: StringsIn<'_>,
    min_count: u64,
    threads: usize,
    stop: &AtomicBool,
) -> Result<Option<DuplicateStrings>, QueryError> {
    let view = objects.view;
    // One slot per string, made once its count is known and filled in place by the workers:
    // the hash of its text, then its id plus one (0: no text) and its array.
    let table: std::sync::OnceLock<Vec<[AtomicU64; 2]>> = std::sync::OnceLock::new();
    let Some((_, counts)) = for_each_string_until(
        objects,
        layout,
        scope.into(),
        threads,
        stop,
        |n| {
            let _ = table.set(
                (0..n)
                    .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
                    .collect(),
            );
        },
        || (),
        |(), x| {
            if let Some([h, who]) = table.get().and_then(|t| t.get(x.index)) {
                h.store(x.text.hash(), Relaxed);
                who.store(
                    ((u64::from(x.string) + 1) << 32) | u64::from(x.array),
                    Relaxed,
                );
            }
        },
    )?
    else {
        return Ok(None);
    };
    // The same memory as plain pairs (an in-place collect), sorted by hash, then array.
    let mut all: Vec<(u64, u64)> = table
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .map(|[h, w]| (h.into_inner(), w.into_inner()))
        .collect();
    all.retain(|p| p.1 != 0);
    // Both halves hold 32-bit ids.
    #[allow(clippy::cast_possible_truncation)]
    let array_of = |w: u64| w as u32;
    #[allow(clippy::cast_possible_truncation)]
    let string_of = |w: u64| ((w >> 32) - 1) as u32;
    crate::par::sort_unstable_by_key(&mut all, |&(h, w)| (h, array_of(w), w));
    let shallow = |id: u32| view.shallow_of(id).unwrap_or(0);
    let min_count = min_count.max(2);
    let mut groups: Vec<DuplicateRow> = Vec::new();
    let (mut n_groups, mut n_strings, mut waste) = (0u64, 0u64, 0u64);
    for g in all.chunk_by(|a, b| a.0 == b.0) {
        let strings = g.len() as u64;
        if strings < min_count {
            continue;
        }
        let shallow_bytes: u64 = g.iter().map(|s| shallow(string_of(s.1))).sum();
        // Sorted by array within the group: distinct arrays are the changes.
        let mut arrays = 0u64;
        let mut array_bytes = 0u64;
        let mut first_array = 0u64;
        for (i, s) in g.iter().enumerate() {
            if i == 0 || g.get(i - 1).is_some_and(|p| array_of(p.1) != array_of(s.1)) {
                let b = shallow(array_of(s.1));
                if arrays == 0 {
                    first_array = b;
                }
                arrays += 1;
                array_bytes += b;
            }
        }
        let first = g.first().map_or(0, |s| shallow(string_of(s.1)));
        let wasted = (shallow_bytes - first) + (array_bytes - first_array);
        n_groups += 1;
        n_strings += strings;
        waste += wasted;
        groups.push(DuplicateRow {
            text: String::new(),
            length: 0,
            complete: false,
            strings,
            shallow_bytes,
            value_arrays: arrays,
            wasted_bytes: wasted,
            example: g.iter().map(|s| string_of(s.1)).min().unwrap_or(0),
        });
    }
    drop(all);
    groups.sort_unstable_by(|a, b| {
        b.wasted_bytes
            .cmp(&a.wasted_bytes)
            .then(b.strings.cmp(&a.strings))
            .then(a.example.cmp(&b.example))
    });
    Ok(Some(DuplicateStrings {
        layout: layout.kind(),
        strings: counts.strings,
        unreadable: counts.unreadable,
        groups: n_groups,
        duplicated_strings: n_strings,
        wasted_bytes: waste,
        rows: groups,
    }))
}

/// Reads the text of `java.lang.String`s one at a time, in every layout the passes know (the
/// JDK 6 slices of a shared `char[]` included, which [`Objects::string`] does not read).
#[derive(Debug, Clone, Copy)]
pub struct StringReader {
    layout: StringLayout,
}

impl StringReader {
    /// `None` when the dump has no `java.lang.String` of a known layout.
    pub fn new(objects: &Objects<'_, '_>) -> Option<Self> {
        StringLayout::of(objects.view).map(|layout| Self { layout })
    }

    /// `java.lang.String`'s class id.
    pub fn class(&self) -> u32 {
        self.layout.class
    }

    /// How the dump's strings hold their text.
    pub fn kind(&self) -> StringKind {
        self.layout.kind()
    }

    /// The text of string `id`, at most `max_chars` characters (`usize::MAX`: all of it);
    /// `None` if `id` is no string or its characters cannot be read.
    pub fn text(
        &self,
        objects: &Objects<'_, '_>,
        id: u32,
        max_chars: usize,
    ) -> Result<Option<JavaString>, QueryError> {
        Ok(
            string_text(objects, &self.layout, id, max_chars)?.map(|(text, length, complete)| {
                JavaString {
                    text,
                    length,
                    complete,
                }
            }),
        )
    }

    /// [`StringReader::text`] written to `out` with no buffer in between (nothing is written
    /// when it returns `None`): the string's length in UTF-16 units, and whether all of it was
    /// written.
    pub fn write_text(
        &self,
        objects: &Objects<'_, '_>,
        id: u32,
        max_chars: usize,
        out: &mut dyn std::fmt::Write,
    ) -> Result<Option<(u64, bool)>, QueryError> {
        write_string_text(objects, &self.layout, id, max_chars, out)
    }
}

/// What [`visit_strings`] read.
#[derive(Debug)]
pub struct VisitedStrings<W> {
    /// The workers' states.
    pub states: Vec<W>,
    /// Strings read, and those whose characters could not be (no array, or not in the dump),
    /// which are not visited.
    pub strings: u64,
    pub unreadable: u64,
}

/// Calls `visit(state, string)` for every `java.lang.String` of `scope` whose characters can
/// be read, with its text as the dump holds it ([`StrText`], borrowed: nothing is decoded
/// unless the visitor does), from the workers of the two passes over records (each with a
/// state from `init`; `threads` 0 is one per core). Strings arrive grouped by the array that
/// holds their characters, in no particular order otherwise. `Ok(None)` when `stop` was set
/// before the passes ended (it is checked at every record).
///
/// Memory: 12 bytes per string (16 with the oldest layout) while the passes run, and the
/// visitor's states.
pub fn visit_strings<W: Send>(
    objects: &Objects<'_, '_>,
    scope: StringsIn<'_>,
    threads: usize,
    stop: &AtomicBool,
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, Visit<'_>) + Sync,
) -> Result<Option<VisitedStrings<W>>, QueryError> {
    let layout = layout_of(objects)?;
    let r = for_each_string_until(
        objects,
        &layout,
        scope.into(),
        threads,
        stop,
        |_| {},
        init,
        visit,
    )?;
    Ok(r.map(|(states, c)| VisitedStrings {
        states,
        strings: c.strings,
        unreadable: c.unreadable,
    }))
}

/// Strings matching a pattern, a page of them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FoundStrings<'v> {
    /// Strings read.
    pub strings: u64,
    pub unreadable: u64,
    /// Strings that match.
    pub matches: u64,
    /// Matches skipped before the page.
    pub offset: u64,
    /// Matches `offset..offset + limit`, by ascending object id, each with its text cut at
    /// the characters asked for.
    pub page: Vec<ObjectBrief<'v>>,
}

/// Characters of a string that [`find_strings`] matches against (MAT matches its labels, cut
/// at 1,024 characters).
pub const FIND_CHARS: usize = 1024;

/// The strings whose text (its first [`FIND_CHARS`] characters) `pattern` matches, by object
/// id; the page `offset..offset + limit` described with texts cut at `max_chars`.
pub fn find_strings<'v>(
    objects: &Objects<'v, '_>,
    scope: StringsIn<'_>,
    pattern: &Pattern,
    offset: u64,
    limit: usize,
    max_chars: usize,
    threads: usize,
) -> Result<FoundStrings<'v>, QueryError> {
    let layout = layout_of(objects)?;
    // A pattern of plain characters is searched for as such.
    let literal = pattern.literal();
    let (parts, counts) = for_each_string(
        objects,
        &layout,
        scope.into(),
        threads,
        |_| {},
        || (Vec::new(), String::new()),
        |(out, buf): &mut (Vec<u32>, String), x| {
            let text: &str = match x.text {
                StrText::Latin1(b) if b.is_ascii() => {
                    let b = b.get(..FIND_CHARS).unwrap_or(b);
                    std::str::from_utf8(b).unwrap_or_default()
                }
                t => {
                    buf.clear();
                    t.push_to(buf, FIND_CHARS);
                    buf
                }
            };
            let hit = match literal {
                Some((lit, true)) => text == lit,
                Some((lit, false)) => text.contains(lit),
                None => pattern.is_match(text),
            };
            if hit {
                out.push(x.string);
            }
        },
    )?;
    let mut ids: Vec<u32> = parts.into_iter().flat_map(|p| p.0).collect();
    ids.sort_unstable();
    let page = ids
        .iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(limit)
        .map(|&id| brief(objects, id, max_chars))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FoundStrings {
        strings: counts.strings,
        unreadable: counts.unreadable,
        matches: ids.len() as u64,
        offset,
        page,
    })
}

/// A `char[]` that strings of the oldest layout use only part of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WastingArray {
    pub array: u32,
    /// Its length in characters.
    pub length: u64,
    /// Characters no string uses (the array less the union of its strings' slices).
    pub unused_chars: u64,
    /// `unused_chars` in bytes (two a character).
    pub wasted_bytes: u64,
    /// Strings that use it.
    pub strings: u64,
}

/// What `char[]`s strings leave unused (MAT's `waste_in_char_arrays`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CharArrayWaste {
    pub layout: StringKind,
    /// Whether strings of this layout can waste characters: only `char_slices` strings (JDK 6
    /// to 7u5) share arrays and use parts of them. Nothing else is filled in otherwise.
    pub applies: bool,
    /// Arrays of at least `min_waste` unused characters are listed.
    pub min_waste: u64,
    /// Whether every referrer of a listed array was checked to be a string, as MAT does (the
    /// full stage's incoming references); with the graph stage, referrers other than strings
    /// are not seen.
    pub referrers_checked: bool,
    /// Arrays listed.
    pub arrays: u64,
    pub unused_chars: u64,
    pub wasted_bytes: u64,
    /// The first `limit` arrays, most waste first.
    pub rows: Vec<WastingArray>,
}

/// The characters of an array of `length` that no slice `(_, offset, count)` covers; the
/// slices are sorted by offset.
fn unused_chars(length: u64, slices: &[(u32, u32, u32)]) -> u64 {
    let (mut used, mut end) = (0u64, 0u64);
    for &(_, o, c) in slices {
        let hi = (u64::from(o) + u64::from(c)).min(length);
        let lo = u64::from(o).min(length).max(end);
        if hi > lo {
            used += hi - lo;
            end = hi;
        }
    }
    length - used
}

/// The `char[]`s of at least `min_waste` characters that strings of the sliced layout leave
/// at least `min_waste` characters of unused, all of whose referrers are strings.
pub fn char_array_waste(
    objects: &Objects<'_, '_>,
    scope: StringsIn<'_>,
    min_waste: u64,
    limit: usize,
    threads: usize,
) -> Result<CharArrayWaste, QueryError> {
    let view = objects.view;
    let id_size = view.layout.id_size;
    let layout = layout_of(objects)?;
    let mut out = CharArrayWaste {
        layout: layout.kind(),
        applies: false,
        min_waste,
        referrers_checked: view.full.is_some(),
        arrays: 0,
        unused_chars: 0,
        wasted_bytes: 0,
        rows: Vec::new(),
    };
    let (value, Some((offset, count))) = layout.slice_fields() else {
        return Ok(out);
    };
    out.applies = true;
    let mut flags = vec![false; view.classes.len()];
    if let Some(f) = flags.get_mut(layout.class as usize) {
        *f = true;
    }
    let full = view.full.as_ref();
    let scope = StringScope::from(scope);
    // Each string's array and slice.
    let parts = objects.for_each_record(
        Some(&flags),
        threads,
        Vec::new,
        |v: &mut Vec<(u32, u32, u32)>, rec| {
            let wanted = match scope {
                StringScope::Heap => full.is_none_or(|f| f.is_reachable(rec.id)),
                StringScope::Set(s) => s.contains(rec.id),
            };
            if !wanted {
                return Ok(());
            }
            let Some(data) = crate::fields::instance_data(rec.bytes, id_size) else {
                return Ok(());
            };
            let int =
                |f| crate::strings::integer(f, data, id_size).and_then(|x| u32::try_from(x).ok());
            if let Some(a) = crate::strings::address(value, data, id_size)
                .and_then(|a| view.address_index.raw_id(a))
            {
                v.push((a, int(offset).unwrap_or(0), int(count).unwrap_or(0)));
            }
            Ok(())
        },
    )?;
    let mut slices: Vec<(u32, u32, u32)> = parts.into_iter().flatten().collect();
    crate::par::sort_unstable_by_key(&mut slices, |&x| x);
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    for g in slices.chunk_by(|a, b| a.0 == b.0) {
        let Some(&(array, _, _)) = g.first() else {
            continue;
        };
        let Some(range) = objects.array_range(array, 0, 0, &mut buf)? else {
            continue;
        };
        let length = range.length;
        if range.element != verne_hprof::BasicType::Char || length < min_waste {
            continue;
        }
        if let Some(f) = full
            && !f
                .inbound_of(array)
                .iter()
                .all(|&r| view.class_of(r) == Some(layout.class))
        {
            continue;
        }
        let unused = unused_chars(length, g);
        if unused < min_waste {
            continue;
        }
        rows.push(WastingArray {
            array,
            length,
            unused_chars: unused,
            wasted_bytes: 2 * unused,
            strings: g.len() as u64,
        });
    }
    out.arrays = rows.len() as u64;
    out.unused_chars = rows.iter().map(|r| r.unused_chars).sum();
    out.wasted_bytes = 2 * out.unused_chars;
    rows.sort_unstable_by(|a, b| {
        b.unused_chars
            .cmp(&a.unused_chars)
            .then(a.array.cmp(&b.array))
    });
    rows.truncate(limit);
    out.rows = rows;
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::{BasicType, Value};

    use super::{StringsIn, duplicate_strings, find_strings};
    use crate::objects::{DumpReader, Objects};
    use crate::pattern::Pattern;
    use crate::testheap::{C_STRING, TestHeap};

    fn compact(h: &mut TestHeap) {
        h.set_fields(
            C_STRING,
            &[("value", BasicType::Object), ("coder", BasicType::Byte)],
        );
    }

    #[test]
    fn duplicates_group_by_text_and_count_shared_arrays_once() {
        let mut h = TestHeap::new();
        compact(&mut h);
        let shared = h.byte_array(b"hello");
        for _ in 0..3 {
            h.typed_object(C_STRING, &[Value::Object(shared), Value::Byte(0)]);
        }
        for _ in 0..2 {
            let own = h.byte_array(b"hello");
            h.typed_object(C_STRING, &[Value::Object(own), Value::Byte(0)]);
        }
        let other = h.byte_array(b"other");
        h.typed_object(C_STRING, &[Value::Object(other), Value::Byte(0)]);
        let two = h.byte_array(b"pair");
        let two_b = h.byte_array(b"pair");
        h.typed_object(C_STRING, &[Value::Object(two), Value::Byte(0)]);
        h.typed_object(C_STRING, &[Value::Object(two_b), Value::Byte(0)]);
        h.typed_object(C_STRING, &[Value::Object(0), Value::Byte(0)]);
        let built = h.build();
        let v = built.graph_view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let d = duplicate_strings(&objects, StringsIn::Heap, 2, 10, 3, 2).unwrap();
        assert_eq!((d.strings, d.unreadable), (9, 1));
        assert_eq!((d.groups, d.duplicated_strings), (2, 7));
        let hello = &d.rows[0];
        assert_eq!(
            (hello.text.as_str(), hello.complete, hello.length),
            ("hel", false, 5)
        );
        assert_eq!((hello.strings, hello.value_arrays), (5, 3));
        let s = v.shallow_of(built.id(shared)).unwrap();
        let st = hello.shallow_bytes / 5;
        assert_eq!(hello.wasted_bytes, 4 * st + 2 * s);
        assert_eq!(d.wasted_bytes, hello.wasted_bytes + d.rows[1].wasted_bytes);
        let only = duplicate_strings(&objects, StringsIn::Heap, 3, 10, 10, 1).unwrap();
        assert_eq!(only.groups, 1);
    }

    #[test]
    fn visits_groups_and_readers_agree_with_the_queries() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[
                ("value", BasicType::Object),
                ("offset", BasicType::Int),
                ("count", BasicType::Int),
            ],
        );
        // JDK 6 slices of one shared array, and a string of its own.
        let shared = h.chars("hello world");
        let mut ids = Vec::new();
        for (o, c) in [(0, 5), (6, 5), (0, 5)] {
            ids.push(h.typed_object(
                C_STRING,
                &[Value::Object(shared), Value::Int(o), Value::Int(c)],
            ));
        }
        let own = h.chars("caf\u{e9}");
        ids.push(h.typed_object(
            C_STRING,
            &[Value::Object(own), Value::Int(0), Value::Int(4)],
        ));
        let built = h.build();
        let v = built.graph_view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let r = super::StringReader::new(&objects).unwrap();
        let texts: Vec<String> = ids
            .iter()
            .map(|&a| {
                r.text(&objects, built.id(a), usize::MAX)
                    .unwrap()
                    .unwrap()
                    .text
            })
            .collect();
        assert_eq!(texts, ["hello", "world", "hello", "caf\u{e9}"]);
        let cut = r.text(&objects, built.id(ids[1]), 2).unwrap().unwrap();
        assert_eq!(
            (cut.text.as_str(), cut.length, cut.complete),
            ("wo", 5, false)
        );
        let mut w = String::new();
        let (len, all) = r
            .write_text(&objects, built.id(ids[3]), 3, &mut w)
            .unwrap()
            .unwrap();
        assert_eq!((w.as_str(), len, all), ("caf", 4, false));
        assert!(r.text(&objects, built.id(shared), 10).unwrap().is_none());
        // Every string visited once, with its text.
        let never = AtomicBool::new(false);
        let got = super::visit_strings(
            &objects,
            StringsIn::Heap,
            2,
            &never,
            Vec::new,
            |out: &mut Vec<(u32, String)>, x| {
                let mut s = String::new();
                assert!(x.text.write_to(&mut s, usize::MAX).unwrap());
                out.push((x.string, s));
            },
        )
        .unwrap()
        .unwrap();
        let mut all: Vec<(u32, String)> = got.states.concat();
        all.sort();
        assert_eq!(all.len(), 4);
        assert_eq!((got.strings, got.unreadable), (4, 0));
        for (id, t) in &all {
            assert_eq!(&r.text(&objects, *id, usize::MAX).unwrap().unwrap().text, t);
        }
        // A stopped pass says so.
        let stop = AtomicBool::new(false);
        let r = super::visit_strings(
            &objects,
            StringsIn::Heap,
            1,
            &stop,
            || (),
            |(), _| {
                stop.store(true, Ordering::Relaxed);
            },
        )
        .unwrap();
        assert!(r.is_none());
        // The groups are duplicate_strings' rows, without their texts.
        let d = duplicate_strings(&objects, StringsIn::Heap, 2, 10, 100, 2).unwrap();
        let g = super::duplicate_string_groups(&objects, StringsIn::Heap, 2, 2, &never)
            .unwrap()
            .unwrap();
        assert_eq!((d.groups, d.wasted_bytes), (g.groups, g.wasted_bytes));
        assert_eq!(d.rows.len(), 1);
        assert_eq!(d.rows[0].text, "hello");
        assert_eq!(g.rows[0].example, d.rows[0].example);
        assert_eq!(g.rows[0].text, "");
    }

    #[test]
    fn char_arrays_wasted_by_slices() {
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[
                ("value", BasicType::Object),
                ("offset", BasicType::Int),
                ("count", BasicType::Int),
            ],
        );
        // 100 characters: two strings use 0..10 and 5..20, 80 are left.
        let big = h.chars(&"x".repeat(100));
        h.typed_object(
            C_STRING,
            &[Value::Object(big), Value::Int(0), Value::Int(10)],
        );
        h.typed_object(
            C_STRING,
            &[Value::Object(big), Value::Int(5), Value::Int(15)],
        );
        // Used whole: no waste.
        let whole = h.chars(&"y".repeat(60));
        h.typed_object(
            C_STRING,
            &[Value::Object(whole), Value::Int(0), Value::Int(60)],
        );
        // Short arrays are not looked at.
        let short = h.chars("zz");
        h.typed_object(
            C_STRING,
            &[Value::Object(short), Value::Int(0), Value::Int(1)],
        );
        let built = h.build();
        let v = built.graph_view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let w = super::char_array_waste(&objects, StringsIn::Heap, 50, 10, 2).unwrap();
        assert!(w.applies);
        assert!(!w.referrers_checked);
        assert_eq!((w.arrays, w.unused_chars, w.wasted_bytes), (1, 80, 160));
        assert_eq!(w.rows[0].array, built.id(big));
        assert_eq!(w.rows[0].strings, 2);
        let none = super::char_array_waste(&objects, StringsIn::Heap, 81, 10, 2).unwrap();
        assert_eq!(none.arrays, 0);
        // Compact strings cannot waste this way.
        let mut h = TestHeap::new();
        compact(&mut h);
        let built = h.build();
        let v = built.graph_view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let w = super::char_array_waste(&objects, StringsIn::Heap, 50, 10, 2).unwrap();
        assert!(!w.applies);
        assert_eq!(w.layout, crate::strings::StringKind::Compact);
    }

    #[test]
    fn find_matches_anywhere_and_pages_by_id() {
        let mut h = TestHeap::new();
        compact(&mut h);
        let mut ids = Vec::new();
        for t in ["alpha-1", "beta", "alpha-2", "gamma-alpha"] {
            let a = h.byte_array(t.as_bytes());
            ids.push(h.typed_object(C_STRING, &[Value::Object(a), Value::Byte(0)]));
        }
        let built = h.build();
        let v = built.graph_view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let p = Pattern::find("alpha").unwrap();
        let f = find_strings(&objects, StringsIn::Heap, &p, 1, 1, 100, 2).unwrap();
        assert_eq!((f.strings, f.matches), (4, 3));
        assert_eq!(f.page.len(), 1);
        assert_eq!(f.page[0].address, ids[2]);
        assert_eq!(f.page[0].string.as_ref().unwrap().text, "alpha-2");
        let w = Pattern::whole("alpha-.").unwrap();
        let f = find_strings(&objects, StringsIn::Heap, &w, 0, 10, 100, 1).unwrap();
        assert_eq!(f.matches, 2);
    }
}

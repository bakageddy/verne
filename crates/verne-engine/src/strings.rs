//! The text of every `java.lang.String`, in two passes over records instead of millions of
//! random reads: one over the strings, to learn which array holds each one's characters (and
//! its coder, or its offset and count on old JDKs), then one over those arrays, handing each
//! string's characters to the caller as they lie in the dump ([`StrText`]).
//!
//! Layouts, by which fields `java.lang.String` has:
//! - JDK 9 and later: `byte[] value` and `byte coder` (0 Latin-1, 1 UTF-16 in the JVM's
//!   byte order, little-endian on every platform `HotSpot` dumps from here).
//! - JDK 7u6 to 8: `char[] value`, the whole array (big-endian UTF-16, as HPROF writes arrays).
//! - JDK 6 to 7u5: `char[] value` with `int offset` and `int count`: the string is a slice of
//!   an array that other strings may share.
//!
//! Memory: 12 bytes per string visited (the array it reads, itself, and its coder or slice),
//! sorted by array, plus 8 bytes per string for the slices of the oldest layout; the visitor's
//! own state.
//!
//! A pass can be stopped from outside (a flag the caller sets, checked at every record): what
//! [`crate::visit_strings`] offers callers that stream the texts somewhere and may give up.

use std::sync::atomic::{AtomicBool, Ordering};

use verne_hprof::{BasicType, IdSize};
use verne_index::{HeapView as IndexView, IndexError};

use verne_hprof::Value;

use crate::fields::{ArrayRecord, FieldAt, array_record, inherited_field, instance_data};
use crate::objects::{Body, Objects, QueryError};
use crate::sets::ObjectSet;

/// How this dump's strings hold their text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StringLayout {
    /// `java.lang.String` (the bootstrap loader's; a dump has one).
    pub(crate) class: u32,
    value: FieldAt,
    coder: Option<FieldAt>,
    offset: Option<FieldAt>,
    count: Option<FieldAt>,
}

/// The string layouts [`StringLayout::of`] tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StringKind {
    /// `byte[] value` and `coder` (JDK 9 and later).
    Compact,
    /// `char[] value`, the whole array (JDK 7u6 to 8).
    Chars,
    /// `char[] value` with `offset` and `count` (JDK 6 to 7u5): strings can share a larger
    /// array, and waste what they do not use of it.
    CharSlices,
}

impl StringKind {
    /// The name in JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Chars => "chars",
            Self::CharSlices => "char_slices",
        }
    }
}

impl StringLayout {
    /// The layout of `java.lang.String` in this dump; `None` when the class or its `value`
    /// field is missing, or its fields match no known layout.
    pub(crate) fn of(view: &IndexView<'_>) -> Option<Self> {
        const S: &str = "java.lang.String";
        let class = view.classes.by_name(S).next()?;
        let own = |name| inherited_field(view, class, S, name);
        let value = own("value").filter(|f| f.ty == BasicType::Object)?;
        let int = |name| own(name).filter(|f| f.ty == BasicType::Int);
        let coder = own("coder").filter(|f| f.ty == BasicType::Byte);
        let (offset, count) = match (int("offset"), int("count")) {
            (Some(o), Some(c)) => (Some(o), Some(c)),
            _ => (None, None),
        };
        Some(Self {
            class,
            value,
            coder,
            offset,
            count,
        })
    }

    /// The fields a string's characters are read through: `value`, then `offset` and
    /// `count` for the sliced layout.
    pub(crate) fn slice_fields(&self) -> (FieldAt, Option<(FieldAt, FieldAt)>) {
        (self.value, self.offset.zip(self.count))
    }

    pub(crate) fn kind(&self) -> StringKind {
        if self.coder.is_some() {
            StringKind::Compact
        } else if self.offset.is_some() {
            StringKind::CharSlices
        } else {
            StringKind::Chars
        }
    }
}

/// A string's characters as the dump holds them (borrowed from its array's record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrText<'b> {
    /// One byte per character (JDK 9+ Latin-1 coder).
    Latin1(&'b [u8]),
    /// UTF-16, little-endian (JDK 9+ UTF-16 coder).
    Utf16Le(&'b [u8]),
    /// UTF-16, big-endian (`char[]`).
    Utf16Be(&'b [u8]),
}

impl StrText<'_> {
    /// Length in UTF-16 units.
    pub fn units(&self) -> u64 {
        match self {
            Self::Latin1(b) => b.len() as u64,
            Self::Utf16Le(b) | Self::Utf16Be(b) => b.len() as u64 / 2,
        }
    }

    /// The bytes as stored.
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Latin1(b) | Self::Utf16Le(b) | Self::Utf16Be(b) => b,
        }
    }

    /// Appends at most `max` characters of the text to `out` (lone surrogates become U+FFFD);
    /// returns whether all of it was appended.
    pub fn push_to(&self, out: &mut String, max: usize) -> bool {
        match *self {
            Self::Latin1(b) => {
                out.extend(b.iter().take(max).map(|&c| char::from(c)));
                b.len() <= max
            }
            Self::Utf16Le(b) => push_utf16(out, b, max, u16::from_le_bytes),
            Self::Utf16Be(b) => push_utf16(out, b, max, u16::from_be_bytes),
        }
    }

    /// [`StrText::push_to`] into any writer (an Arrow string builder, say), with no buffer in
    /// between: ASCII runs are written as they lie in the dump, other characters one at a
    /// time. Returns whether all of it was written, or the writer's error.
    pub fn write_to(
        &self,
        out: &mut dyn std::fmt::Write,
        max: usize,
    ) -> Result<bool, std::fmt::Error> {
        match *self {
            Self::Latin1(b) => {
                let cut = b.get(..max).unwrap_or(b);
                // ASCII runs as they are, the other Latin-1 characters one by one.
                let mut rest = cut;
                while !rest.is_empty() {
                    let n = rest
                        .iter()
                        .position(|c| !c.is_ascii())
                        .unwrap_or(rest.len());
                    let (ascii, tail) = rest.split_at(n);
                    out.write_str(std::str::from_utf8(ascii).unwrap_or_default())?;
                    if let Some((&c, tail)) = tail.split_first() {
                        out.write_char(char::from(c))?;
                        rest = tail;
                    } else {
                        rest = tail;
                    }
                }
                Ok(b.len() <= max)
            }
            Self::Utf16Le(b) => write_utf16(out, b, max, u16::from_le_bytes),
            Self::Utf16Be(b) => write_utf16(out, b, max, u16::from_be_bytes),
        }
    }

    /// A 64-bit hash of the characters, the same for equal texts in one dump (whose strings
    /// are all of one layout, and with compact strings Latin-1 whenever they can be).
    pub(crate) fn hash(&self) -> u64 {
        let tag = match self {
            Self::Latin1(_) => 1,
            Self::Utf16Le(_) => 2,
            Self::Utf16Be(_) => 3,
        };
        hash_bytes(self.bytes(), tag)
    }
}

/// A reference field's address.
pub(crate) fn address(f: FieldAt, data: &[u8], id_size: IdSize) -> Option<u64> {
    match f.value(data, id_size)? {
        Value::Object(a) => Some(a),
        _ => None,
    }
}

/// An `int` or `byte` field's value.
pub(crate) fn integer(f: FieldAt, data: &[u8], id_size: IdSize) -> Option<i64> {
    match f.value(data, id_size)? {
        Value::Int(v) => Some(i64::from(v)),
        Value::Byte(v) => Some(i64::from(v)),
        _ => None,
    }
}

fn write_utf16(
    out: &mut dyn std::fmt::Write,
    b: &[u8],
    max: usize,
    unit: fn([u8; 2]) -> u16,
) -> Result<bool, std::fmt::Error> {
    let (chunks, _) = b.as_chunks::<2>();
    for (n, r) in char::decode_utf16(chunks.iter().map(|&c| unit(c))).enumerate() {
        if n >= max {
            return Ok(false);
        }
        out.write_char(r.unwrap_or(char::REPLACEMENT_CHARACTER))?;
    }
    Ok(true)
}

fn push_utf16(out: &mut String, b: &[u8], max: usize, unit: fn([u8; 2]) -> u16) -> bool {
    let (chunks, _) = b.as_chunks::<2>();
    for (n, r) in char::decode_utf16(chunks.iter().map(|&c| unit(c))).enumerate() {
        if n >= max {
            return false;
        }
        out.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    true
}

/// A fast 64-bit hash (multiply-fold over 8-byte words, then a final avalanche).
pub(crate) fn hash_bytes(b: &[u8], seed: u64) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    const M: u64 = 0xA076_1D64_78BD_642F;
    let fold = |a: u64, b: u64| {
        let p = u128::from(a).wrapping_mul(u128::from(b));
        #[allow(clippy::cast_possible_truncation)] // the low and high halves
        let (lo, hi) = (p as u64, (p >> 64) as u64);
        lo ^ hi
    };
    // The seed and length are mixed in before the first word, so that no change of a word can
    // undo a change of either.
    let mut h = fold(seed.wrapping_add(K) ^ (b.len() as u64).wrapping_mul(M), K);
    let (words, rest) = b.as_chunks::<8>();
    for w in words {
        h = fold(h ^ u64::from_le_bytes(*w), M);
    }
    if !rest.is_empty() {
        let mut last = [0u8; 8];
        last.get_mut(..rest.len())
            .unwrap_or_default()
            .copy_from_slice(rest);
        h = fold(h ^ u64::from_le_bytes(last), M ^ K);
    }
    let h = fold(h, K);
    h ^ (h >> 29)
}

/// One string, as the first pass records it: the array with its characters, the string, and
/// its coder (1 for UTF-16) or, for the sliced layout, the index of its slice.
#[derive(Debug, Clone, Copy)]
struct StrRef {
    array: u32,
    string: u32,
    extra: u32,
}

/// Which strings a pass visits.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StringScope<'s> {
    /// Every string (reachable ones with the full stage, as the histogram counts).
    Heap,
    /// The strings in a set.
    Set(&'s ObjectSet),
}

/// Counts of a pass over the strings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PassCounts {
    /// Strings visited.
    pub(crate) strings: u64,
    /// Strings whose array is null, not in the dump or not a character array.
    pub(crate) unreadable: u64,
}

/// One string's text as a pass hands it over.
#[derive(Debug, Clone, Copy)]
pub struct Visit<'b> {
    /// The `java.lang.String`.
    pub string: u32,
    /// The array holding its characters.
    pub array: u32,
    /// Its place among the strings with an array (below the count given to `sized`): each
    /// string has its own, so callers can fill a table made for them in advance.
    pub index: usize,
    pub text: StrText<'b>,
}

/// What a pass that was stopped returns from its record visitor, to end the walk.
const STOPPED: verne_index::IndexError = verne_index::IndexError::Internal("stopped by the caller");

/// Calls `sized(n)` once the strings with an array are known (`n` of them), then
/// `visit(state, string)` for every string of `scope` whose text can be read,
/// from the pass's workers (each with a state from `init`); returns the states and the
/// counts. `layout` is [`StringLayout::of`] the same view.
pub(crate) fn for_each_string<W: Send>(
    objects: &Objects<'_, '_>,
    layout: &StringLayout,
    scope: StringScope<'_>,
    threads: usize,
    sized: impl FnOnce(usize),
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, Visit<'_>) + Sync,
) -> Result<(Vec<W>, PassCounts), QueryError> {
    let never = AtomicBool::new(false);
    for_each_string_until(objects, layout, scope, threads, &never, sized, init, visit)?
        .ok_or(QueryError::Index(STOPPED))
}

/// A pass that ended in an error because `stop` was set ended as asked.
fn stopped_err<T>(r: Result<T, QueryError>, stop: &AtomicBool) -> Result<Option<T>, QueryError> {
    match r {
        Err(_) if stop.load(Ordering::Relaxed) => Ok(None),
        Err(e) => Err(e),
        Ok(v) => Ok(Some(v)),
    }
}

/// [`for_each_string`] that stops soon after `stop` is set (checked at every record of both
/// passes): `Ok(None)` then.
#[allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::too_many_arguments
)] // the two passes
pub(crate) fn for_each_string_until<W: Send>(
    objects: &Objects<'_, '_>,
    layout: &StringLayout,
    scope: StringScope<'_>,
    threads: usize,
    stop: &AtomicBool,
    sized: impl FnOnce(usize),
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, Visit<'_>) + Sync,
) -> Result<Option<(Vec<W>, PassCounts)>, QueryError> {
    let stopped = || stop.load(Ordering::Relaxed);
    let view = objects.view;
    let id_size = view.layout.id_size;
    let mut flags = vec![false; view.classes.len()];
    if let Some(f) = flags.get_mut(layout.class as usize) {
        *f = true;
    }
    let full = view.full.as_ref();
    let wanted = |id: u32| match scope {
        StringScope::Heap => full.is_none_or(|f| f.is_reachable(id)),
        StringScope::Set(s) => s.contains(id),
    };
    let sliced = layout.kind() == StringKind::CharSlices;
    // Pass 1: each string's array.
    let parts = objects.for_each_record(
        Some(&flags),
        threads,
        || (Vec::<StrRef>::new(), Vec::<(u32, u32)>::new(), 0u64),
        |(refs, slices, missing), rec| {
            if stopped() {
                return Err(STOPPED);
            }
            if !wanted(rec.id) {
                return Ok(());
            }
            let Some(data) = instance_data(rec.bytes, id_size) else {
                return Ok(());
            };
            let array =
                address(layout.value, data, id_size).and_then(|a| view.address_index.raw_id(a));
            let Some(array) = array else {
                *missing += 1;
                return Ok(());
            };
            let extra = if sliced {
                let get = |f: Option<FieldAt>| {
                    f.and_then(|f| integer(f, data, id_size))
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0)
                };
                let i = u32::try_from(slices.len()).map_err(|_| IndexError::TooManyObjects)?;
                slices.push((get(layout.offset), get(layout.count)));
                i
            } else {
                layout
                    .coder
                    .and_then(|f| integer(f, data, id_size))
                    .map_or(0, |c| u32::from(c == 1))
            };
            refs.push(StrRef {
                array,
                string: rec.id,
                extra,
            });
            Ok(())
        },
    );
    let Some(parts) = stopped_err(parts, stop)? else {
        return Ok(None);
    };
    let mut counts = PassCounts::default();
    let total: usize = parts.iter().map(|p| p.0.len()).sum();
    let mut refs = Vec::with_capacity(total);
    let mut slices = Vec::new();
    for (r, s, missing) in parts {
        counts.unreadable += missing;
        counts.strings += missing;
        // Slice indexes are per worker: rebase them onto the joined list.
        let base = u32::try_from(slices.len()).map_err(|_| IndexError::TooManyObjects)?;
        refs.extend(r.into_iter().map(|mut x| {
            if sliced {
                x.extra += base;
            }
            x
        }));
        slices.extend(s);
    }
    counts.strings += refs.len() as u64;
    crate::par::sort_unstable_by_key(&mut refs, |r| (r.array, r.string));
    sized(refs.len());
    // Pass 2: the character arrays, each string's text from its array.
    let mut arrays = vec![false; view.classes.len()];
    for ty in [BasicType::Char, BasicType::Byte] {
        if let Some(c) = view.classes.primitive_array_class(ty)
            && let Some(f) = arrays.get_mut(c as usize)
        {
            *f = true;
        }
    }
    let refs = &refs;
    let slices = &slices;
    let parts = objects.for_each_record(
        Some(&arrays),
        threads,
        || (init(), 0usize, 0u64),
        |(state, cursor, seen), rec| {
            if stopped() {
                return Err(STOPPED);
            }
            let (lo, hi) = refs_of(refs, cursor, rec.id);
            if lo == hi {
                return Ok(());
            }
            let Some(ArrayRecord::Primitive { element, data, .. }) =
                array_record(rec.bytes, id_size)
            else {
                return Ok(());
            };
            for (index, r) in (lo..).zip(refs.get(lo..hi).unwrap_or_default()) {
                *seen += 1;
                let text = match (element, layout.kind()) {
                    (BasicType::Byte, StringKind::Compact) if r.extra == 1 => {
                        StrText::Utf16Le(even(data))
                    }
                    (BasicType::Byte, StringKind::Compact) => StrText::Latin1(data),
                    (BasicType::Char, StringKind::Chars) => StrText::Utf16Be(even(data)),
                    (BasicType::Char, StringKind::CharSlices) => {
                        let (o, c) = slices.get(r.extra as usize).copied().unwrap_or((0, 0));
                        let (o, c) = (o as usize * 2, c as usize * 2);
                        let end = o.saturating_add(c).min(data.len());
                        StrText::Utf16Be(data.get(o.min(end)..end).unwrap_or_default())
                    }
                    _ => continue,
                };
                visit(
                    state,
                    Visit {
                        string: r.string,
                        array: r.array,
                        index,
                        text,
                    },
                );
            }
            Ok(())
        },
    );
    let Some(parts) = stopped_err(parts, stop)? else {
        return Ok(None);
    };
    let seen: u64 = parts.iter().map(|p| p.2).sum();
    counts.unreadable += (refs.len() as u64).saturating_sub(seen);
    Ok(Some((parts.into_iter().map(|p| p.0).collect(), counts)))
}

/// The bytes of `data` up to an even length.
fn even(data: &[u8]) -> &[u8] {
    data.get(..data.len() & !1).unwrap_or_default()
}

/// The range of `refs` (sorted by array) whose array is `id`; `cursor` is where the last
/// search ended, since a worker's records come in ascending id order within a unit.
fn refs_of(refs: &[StrRef], cursor: &mut usize, id: u32) -> (usize, usize) {
    let at = |i: usize| refs.get(i).map_or(u32::MAX, |r| r.array);
    let mut lo = *cursor;
    if lo > refs.len() || (lo > 0 && at(lo - 1) >= id) {
        lo = refs.partition_point(|r| r.array < id);
    } else {
        // Gallop forward from the cursor, then search the last step.
        let mut step = 1usize;
        let mut hi = lo;
        while at(hi) < id {
            lo = hi + 1;
            hi = lo.saturating_add(step).min(refs.len());
            step *= 2;
            if hi == refs.len() {
                break;
            }
        }
        lo += refs
            .get(lo..hi.min(refs.len()))
            .unwrap_or_default()
            .partition_point(|r| r.array < id);
    }
    let mut hi = lo;
    while at(hi) == id {
        hi += 1;
    }
    *cursor = hi;
    (lo, hi)
}

/// The text of string `id`, at most `max_chars` characters, for every layout; `None` if it
/// is not a string or its characters cannot be read. Also returns its length in characters.
pub(crate) fn string_text(
    objects: &Objects<'_, '_>,
    layout: &StringLayout,
    id: u32,
    max_chars: usize,
) -> Result<Option<(String, u64, bool)>, QueryError> {
    let mut out = String::new();
    Ok(write_string_text(objects, layout, id, max_chars, &mut out)?
        .map(|(length, complete)| (out, length, complete)))
}

/// [`string_text`] written to `out` (nothing is written when it returns `None`): the
/// string's length in UTF-16 units and whether all of it was written.
pub(crate) fn write_string_text(
    objects: &Objects<'_, '_>,
    layout: &StringLayout,
    id: u32,
    max_chars: usize,
    out: &mut dyn std::fmt::Write,
) -> Result<Option<(u64, bool)>, QueryError> {
    let view = objects.view;
    let id_size = view.layout.id_size;
    if view.class_of(id) != Some(layout.class) {
        return Ok(None);
    }
    let mut buf = Vec::new();
    let o = objects.read(id, 0, &mut buf)?;
    let Body::Instance(fields) = &o.body else {
        return Ok(None);
    };
    let data = fields.data();
    let Some(array) = address(layout.value, data, id_size).and_then(|a| objects.id_at(a)) else {
        return Ok(None);
    };
    let int = |f: Option<FieldAt>| {
        f.and_then(|f| integer(f, data, id_size))
            .and_then(|v| u64::try_from(v).ok())
    };
    let utf16 = layout
        .coder
        .and_then(|f| integer(f, data, id_size))
        .is_some_and(|c| c == 1);
    let (offset, count) = (int(layout.offset), int(layout.count));
    // Enough elements for `max_chars` characters (surrogate pairs take two units).
    let units = (max_chars as u64).saturating_mul(2);
    let elements = match (offset, utf16) {
        (Some(o), _) => o.saturating_add(units),
        (None, true) => units.saturating_mul(2),
        (None, false) => units,
    };
    let mut abuf = Vec::new();
    let a = objects.read(array, elements, &mut abuf)?;
    let Body::PrimitiveArray {
        element,
        length,
        data,
    } = a.body
    else {
        return Ok(None);
    };
    let (text, total) = match (element, layout.kind()) {
        (BasicType::Byte, StringKind::Compact) if utf16 => {
            (StrText::Utf16Le(even(data)), length / 2)
        }
        (BasicType::Byte, StringKind::Compact) => (StrText::Latin1(data), length),
        (BasicType::Char, StringKind::Chars) => (StrText::Utf16Be(even(data)), length),
        (BasicType::Char, StringKind::CharSlices) => {
            let o = usize::try_from(offset.unwrap_or(0)).unwrap_or(usize::MAX);
            let c = count.unwrap_or(0);
            let bytes = data.get(o.saturating_mul(2)..).unwrap_or_default();
            let n = usize::try_from(c.saturating_mul(2))
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            // A count past the array's end is cut to it.
            let c = c.min(length.saturating_sub(o as u64));
            (StrText::Utf16Be(bytes.get(..n).unwrap_or_default()), c)
        }
        _ => return Ok(None),
    };
    // A writer that fails (an Arrow builder never does) cuts the text short.
    let all = text.write_to(out, max_chars).unwrap_or(false);
    Ok(Some((total, all && text.units() >= total)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::collections::BTreeMap;

    use verne_hprof::{BasicType, GcRootKind, Value};

    use super::{StringKind, StringLayout, StringScope, Visit, for_each_string, string_text};
    use crate::objects::{DumpReader, Objects};
    use crate::sets::ObjectSet;
    use crate::testheap::{C_STRING, TestHeap};

    /// Texts of every string of the heap, by address, through the two passes.
    fn texts(h: &TestHeap, want: StringKind) -> BTreeMap<u32, String> {
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let layout = StringLayout::of(&v).unwrap();
        assert_eq!(layout.kind(), want);
        let (parts, counts) = for_each_string(
            &objects,
            &layout,
            StringScope::Heap,
            2,
            |_| {},
            Vec::new,
            |out,
             Visit {
                 string: id,
                 text: t,
                 ..
             }| {
                let mut s = String::new();
                assert!(t.push_to(&mut s, usize::MAX));
                assert_eq!(t.units(), s.encode_utf16().count() as u64);
                out.push((id, s));
            },
        )
        .unwrap();
        let all: BTreeMap<u32, String> = parts.into_iter().flatten().collect();
        assert_eq!(counts.strings - counts.unreadable, all.len() as u64);
        for (&id, t) in &all {
            let (one, len, complete) = string_text(&objects, &layout, id, 1000).unwrap().unwrap();
            assert_eq!(&one, t);
            assert_eq!(len, t.encode_utf16().count() as u64);
            assert!(complete);
            if len > 2 {
                let (cut, _, complete) = string_text(&objects, &layout, id, 2).unwrap().unwrap();
                assert!(!complete);
                assert_eq!(cut.chars().count(), 2);
            }
        }
        // A set of one string.
        let (&first, _) = all.iter().next().unwrap();
        let set = ObjectSet::from_ids(v.objects, [first]).unwrap();
        let (parts, _) = for_each_string(
            &objects,
            &layout,
            StringScope::Set(&set),
            1,
            |_| {},
            Vec::new,
            |o, x| o.push(x.string),
        )
        .unwrap();
        assert_eq!(parts.concat(), [first]);
        all
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn compact_strings_latin1_and_utf16() {
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[("value", BasicType::Object), ("coder", BasicType::Byte)],
        );
        let a = h.byte_array(b"hello");
        let b = h.byte_array(&utf16le("gr\u{fc}\u{df}e \u{1F600}"));
        let s1 = h.typed_object(C_STRING, &[Value::Object(a), Value::Byte(0)]);
        // Two strings sharing one array (string deduplication).
        let s2 = h.typed_object(C_STRING, &[Value::Object(a), Value::Byte(0)]);
        let s3 = h.typed_object(C_STRING, &[Value::Object(b), Value::Byte(1)]);
        // Null value and a value that is not in the dump.
        let s4 = h.typed_object(C_STRING, &[Value::Object(0), Value::Byte(0)]);
        let s5 = h.typed_object(C_STRING, &[Value::Object(0xdead_0000), Value::Byte(0)]);
        for s in [s1, s2, s3, s4, s5] {
            h.root(GcRootKind::JniGlobal, s);
        }
        let t = texts(&h, StringKind::Compact);
        let got: Vec<&str> = t.values().map(String::as_str).collect();
        assert_eq!(got, ["hello", "hello", "gr\u{fc}\u{df}e \u{1F600}"]);
    }

    #[test]
    fn jdk8_char_arrays_whole_and_sliced() {
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[("value", BasicType::Object), ("hash", BasicType::Int)],
        );
        let a = h.chars("caf\u{e9}");
        let s = h.typed_object(C_STRING, &[Value::Object(a), Value::Int(0)]);
        h.root(GcRootKind::JniGlobal, s);
        let t = texts(&h, StringKind::Chars);
        assert_eq!(t.values().collect::<Vec<_>>(), ["caf\u{e9}"]);

        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[
                ("value", BasicType::Object),
                ("offset", BasicType::Int),
                ("count", BasicType::Int),
                ("hash", BasicType::Int),
            ],
        );
        let shared = h.chars("abcdefgh");
        let mk = |h: &mut TestHeap, o: i32, c: i32| {
            let s = h.typed_object(
                C_STRING,
                &[
                    Value::Object(shared),
                    Value::Int(o),
                    Value::Int(c),
                    Value::Int(0),
                ],
            );
            h.root(GcRootKind::JniGlobal, s);
        };
        mk(&mut h, 0, 8);
        mk(&mut h, 2, 3);
        mk(&mut h, 7, 1);
        // Past the end: cut to the array.
        mk(&mut h, 6, 10);
        let t = texts(&h, StringKind::CharSlices);
        assert_eq!(
            t.values().collect::<Vec<_>>(),
            ["abcdefgh", "cde", "h", "gh"]
        );
    }

    #[test]
    fn hashes_tell_texts_apart() {
        use super::{StrText, hash_bytes};
        // A tag and a word that differ in the same bits, once made two texts collide.
        assert_ne!(hash_bytes(&[0x41, 0x42], 1), hash_bytes(&[0x42, 0x42], 2));
        assert_ne!(hash_bytes(b"A", 1), hash_bytes(&[0x41, 0], 2));
        let a = StrText::Latin1(b"abcdefgh12345");
        let b = StrText::Latin1(b"abcdefgh12346");
        assert_ne!(a.hash(), b.hash());
        assert_eq!(a.hash(), StrText::Latin1(b"abcdefgh12345").hash());
        assert_ne!(hash_bytes(b"", 1), hash_bytes(b"\0", 1));
        assert_ne!(
            StrText::Latin1(b"ab").hash(),
            StrText::Utf16Be(b"ab").hash()
        );
    }
}

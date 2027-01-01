//! The members of one collection, for the object panel's Contents tab: map entries as key and
//! value, list and set elements, read a page at a time through the engine's checkpointed
//! [`ContentCursor`] (a page near one read before starts from the nearest checkpoint).
//!
//! Holds the cursor only: its walk state plus one checkpoint per
//! [`verne_engine::CONTENT_CHECKPOINT`] members reached (about 0.5 to 0.75 MB per million
//! members reached), and the dump's layouts.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use gpui_kit::SharedString;
use verne_engine::{CollectionKind, ContentCursor, NotACollection, Query, RawMember};

use crate::adapter::Heap;
use crate::format::group_digits;
use crate::objects::{ROW_STRING_CHARS, labelled, target_in};
use crate::ui::paged::RowSource;
use crate::ui::vtable::{ColumnSpec, Row, Target};

/// One collection's members.
pub(crate) struct Contents {
    heap: Arc<Heap>,
    cursor: Mutex<ContentCursor>,
    kind: CollectionKind,
    rows: u64,
    /// What the tab says above the rows.
    pub summary: SharedString,
}

impl Contents {
    /// The contents of `id`, or `None` when it is no collection verne reads (the tab is not
    /// offered then). Reads the collection's header and, for sizes that are counted, walks it
    /// once.
    pub(crate) fn open(heap: Arc<Heap>, id: u32) -> Option<Self> {
        let cursor = heap
            .with(|q| ContentCursor::new(&q.objects, id))
            .ok()?
            .ok()?;
        let cursor = match cursor {
            Ok(c) => c,
            Err(NotACollection::Unknown | NotACollection::NoContent(_)) => return None,
            Err(NotACollection::UnknownLayout(_)) => return None,
        };
        let kind = cursor.kind();
        let rows = cursor
            .counted()
            .or_else(|| cursor.size().and_then(|s| u64::try_from(s).ok()))
            .unwrap_or(0);
        let summary = summary(&cursor, rows);
        Some(Self {
            heap,
            cursor: Mutex::new(cursor),
            kind,
            rows,
            summary: summary.into(),
        })
    }

    /// Members `rows` of the collection (fewer when it ends before).
    fn members(&self, q: &Query<'_, '_>, rows: Range<u64>) -> Vec<RawMember> {
        let Ok(mut c) = self.cursor.lock() else {
            return Vec::new();
        };
        let want = usize::try_from(rows.end.saturating_sub(rows.start)).unwrap_or(usize::MAX);
        let mut out = Vec::with_capacity(want.min(1024));
        let _ = c.visit(&q.objects, rows.start, &mut |_, m| {
            if out.len() >= want {
                return false;
            }
            out.push(m);
            out.len() < want
        });
        out.truncate(want);
        out
    }
}

fn summary(c: &ContentCursor, rows: u64) -> String {
    let what = match c.kind() {
        CollectionKind::Map => "entries",
        CollectionKind::List | CollectionKind::Set => "elements",
    };
    let mut s = format!("{}: {} {what}", c.layout(), group_digits(rows));
    if let Some(cap) = c.capacity() {
        s.push_str(&format!(", capacity {}", group_digits(cap.unsigned_abs())));
    }
    if let Some(f) = c.fill_ratio() {
        s.push_str(&format!(", fill {:.1}%", f * 100.0));
    }
    if let Some(r) = c.collision_ratio() {
        s.push_str(&format!(", collisions {:.1}%", r * 100.0));
    }
    s
}

/// The label of the object at `address` (`null` for 0).
fn label_at(q: &Query<'_, '_>, address: u64) -> (String, Option<u32>) {
    if address == 0 {
        return ("null".to_owned(), None);
    }
    match q.objects.id_at(address) {
        Some(id) => (labelled(q, id, ROW_STRING_CHARS).0, Some(id)),
        None => (format!("{address:#x} (not in the dump)"), None),
    }
}

impl RowSource for Contents {
    fn columns(&self) -> Vec<ColumnSpec> {
        match self.kind {
            CollectionKind::Map => vec![
                ColumnSpec::number("#", 70.),
                ColumnSpec::name("Key", 320.),
                ColumnSpec::name("Value", 320.),
            ],
            CollectionKind::List | CollectionKind::Set => vec![
                ColumnSpec::number("#", 70.),
                ColumnSpec::name("Element", 520.),
            ],
        }
    }

    fn row_count(&self) -> u64 {
        self.rows
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        let start = rows.start;
        self.heap
            .with(|q| {
                self.members(q, rows)
                    .into_iter()
                    .zip(start..)
                    .map(|(m, i)| {
                        let n: SharedString = group_digits(i).into();
                        let (value, _) = label_at(q, m.value);
                        match (self.kind, m.key) {
                            (CollectionKind::Map, key) => {
                                let (key, _) = label_at(q, key.unwrap_or(0));
                                Row::from([n, key.into(), value.into()])
                            }
                            _ => Row::from([n, value.into()]),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        (row < self.rows).then(|| u32::try_from(row).ok()).flatten()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        (u64::from(key) < self.rows).then_some(u64::from(key))
    }

    /// The value (else the key) of the member.
    fn target(&self, row: u64) -> Option<Target> {
        self.heap
            .with(|q| {
                let m = *self.members(q, row..row + 1).first()?;
                [m.value, m.key.unwrap_or(0)]
                    .into_iter()
                    .filter(|&a| a != 0)
                    .find_map(|a| q.objects.id_at(a))
                    .map(|id| target_in(q, id))
            })
            .ok()
            .flatten()
    }
}

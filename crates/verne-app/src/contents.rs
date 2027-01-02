//! The members of one collection, for the object panel's Contents tab: map entries as key and
//! value, list and set elements, read a page at a time through the engine's checkpointed
//! [`ContentCursor`] (a page near one read before starts from the nearest checkpoint).
//!
//! Holds the cursor only: its walk state plus one checkpoint per
//! [`verne_engine::CONTENT_CHECKPOINT`] members reached (about 0.5 to 0.75 MB per million
//! members reached), and the dump's layouts.

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use verne_engine::{CollectionKind, ContentCursor, Query, RawMember};

use crate::adapter::Heap;
use crate::format::group_digits;
use crate::objects::{ROW_STRING_CHARS, labelled, target_in};
use crate::remote::FromSpec;
use crate::remote::proto::RowsKind;
use crate::ui::paged::RowSource;
use crate::ui::vtable::{ColumnSpec, Row, SortKey, Target};

/// Collections with at most this many members sort by key, value or element (each is read
/// once to sort, and the sorted members are held: 32 bytes each). Longer ones sort by
/// position only.
pub(crate) const SORT_MAX: u64 = 1_000_000;

/// The order of the members shown.
enum Order {
    /// By position, first to last or last to first (read through the cursor either way).
    Position { descending: bool },
    /// Sorted by a column: `(position, member)` in display order.
    Members(Vec<(u64, RawMember)>),
}

/// One collection's members (none for an object that is not a collection).
pub(crate) struct Contents {
    heap: Arc<Heap>,
    /// `None` for an object that is not a collection.
    cursor: Option<Mutex<ContentCursor>>,
    kind: CollectionKind,
    rows: u64,
    /// What the tab says above the rows.
    pub summary: SharedString,
    /// `(column, descending)` of [`Self::order`].
    sort: (usize, bool),
    order: Order,
}

/// What a member's key or value sorts by: null first, then objects by class rank and
/// address, then addresses not in the dump.
fn address_key(q: &Query<'_, '_>, ranks: &[u32], address: u64) -> (u8, u32, u64) {
    if address == 0 {
        return (0, 0, 0);
    }
    match q.objects.id_at(address) {
        Some(id) => {
            let (r, a) = Heap::name_key(q.index, ranks, id);
            (1, r, a)
        }
        None => (2, u32::MAX, address),
    }
}

fn sort_key_of(k: (u8, u32, u64)) -> SortKey {
    match k {
        (0, ..) => SortKey::Missing,
        (_, r, a) => SortKey::Name(r, a),
    }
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
        // Not a collection, or one verne cannot read (`NotACollection` says which).
        let cursor: ContentCursor = cursor.ok()?;
        let kind = cursor.kind();
        let rows = cursor
            .counted()
            .or_else(|| cursor.size().and_then(|s| u64::try_from(s).ok()))
            .unwrap_or(0);
        let summary = summary(&cursor, rows);
        Some(Self {
            heap,
            cursor: Some(Mutex::new(cursor)),
            kind,
            rows,
            summary: summary.into(),
            sort: (0, false),
            order: Order::Position { descending: false },
        })
    }

    /// No members: what an object that is not a collection builds.
    fn empty(heap: Arc<Heap>) -> Self {
        Self {
            heap,
            cursor: None,
            kind: CollectionKind::List,
            rows: 0,
            summary: SharedString::default(),
            sort: (0, false),
            order: Order::Position { descending: false },
        }
    }

    /// Whether column `col` holds a member's key (else its value or element).
    fn is_key_col(&self, col: usize) -> bool {
        self.kind == CollectionKind::Map && col == 1
    }

    /// The members shown on rows `rows`, with their positions.
    fn shown(&self, q: &Query<'_, '_>, rows: Range<u64>) -> Vec<(u64, RawMember)> {
        let end = rows.end.min(self.rows);
        let start = rows.start.min(end);
        match &self.order {
            Order::Position { descending: false } => {
                (start..).zip(self.members(q, start..end)).collect()
            }
            // Rows `start..end` from the end: positions `rows - end .. rows - start`, read
            // forward and turned around.
            Order::Position { descending: true } => {
                let from = self.rows - end;
                let mut v: Vec<(u64, RawMember)> = (from..)
                    .zip(self.members(q, from..self.rows - start))
                    .collect();
                v.reverse();
                v
            }
            Order::Members(m) => {
                let s = usize::try_from(start).unwrap_or(usize::MAX).min(m.len());
                let e = usize::try_from(end).unwrap_or(usize::MAX).min(m.len());
                m.get(s..e).unwrap_or_default().to_vec()
            }
        }
    }

    /// Members `rows` of the collection (fewer when it ends before).
    fn members(&self, q: &Query<'_, '_>, rows: Range<u64>) -> Vec<RawMember> {
        let Some(Ok(mut c)) = self.cursor.as_ref().map(Mutex::lock) else {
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

/// Whether the object is a collection verne reads, and what the Contents tab says above
/// its members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContentsInfo {
    pub collection: bool,
    pub summary: String,
}

impl FromSpec for Contents {
    const KIND: RowsKind = RowsKind::Contents;
    /// The object.
    type Spec = u32;
    type Info = ContentsInfo;

    fn build(heap: &Arc<Heap>, id: &u32) -> Self {
        Self::open(Arc::clone(heap), *id).unwrap_or_else(|| Self::empty(Arc::clone(heap)))
    }

    fn info(&self) -> ContentsInfo {
        ContentsInfo {
            collection: self.cursor.is_some(),
            summary: self.summary.to_string(),
        }
    }
}

fn summary(c: &ContentCursor, rows: u64) -> String {
    let what = match c.kind() {
        CollectionKind::Map => "entries",
        CollectionKind::List | CollectionKind::Set => "elements",
    };
    let mut s = format!("{}: {} {what}", c.layout(), group_digits(rows));
    if let Some(cap) = c.capacity() {
        let _ = write!(s, ", capacity {}", group_digits(cap.unsigned_abs()));
    }
    if let Some(f) = c.fill_ratio() {
        let _ = write!(s, ", fill {:.1}%", f * 100.0);
    }
    if let Some(r) = c.collision_ratio() {
        let _ = write!(s, ", collisions {:.1}%", r * 100.0);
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
        self.heap
            .with(|q| {
                self.shown(q, rows)
                    .into_iter()
                    .map(|(i, m)| {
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

    /// The member's position.
    fn row_key(&self, row: u64) -> Option<u32> {
        if row >= self.rows {
            return None;
        }
        let pos = match &self.order {
            Order::Position { descending: false } => row,
            Order::Position { descending: true } => self.rows - 1 - row,
            Order::Members(m) => m.get(usize::try_from(row).ok()?)?.0,
        };
        u32::try_from(pos).ok()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        let pos = u64::from(key);
        if pos >= self.rows {
            return None;
        }
        match &self.order {
            Order::Position { descending: false } => Some(pos),
            Order::Position { descending: true } => Some(self.rows - 1 - pos),
            Order::Members(m) => m.iter().position(|x| x.0 == pos).map(|p| p as u64),
        }
    }

    /// The position sorts either way; the key, value or element for collections of at most
    /// [`SORT_MAX`] members.
    fn sortable(&self, col: usize) -> bool {
        let cols = if self.kind == CollectionKind::Map {
            3
        } else {
            2
        };
        col == 0 || (col < cols && self.rows <= SORT_MAX)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        self.heap
            .with(|q| {
                let (pos, m) = *self.shown(q, row..row + 1).first()?;
                if col == 0 {
                    return Some(SortKey::Num(i128::from(pos)));
                }
                let a = if self.is_key_col(col) {
                    m.key.unwrap_or(0)
                } else {
                    m.value
                };
                Some(sort_key_of(address_key(q, self.heap.class_ranks(), a)))
            })
            .ok()
            .flatten()
    }

    /// By position: no read. By key, value or element: every member read once (the cursor
    /// walks the collection), then sorted by class rank and address, ties by position.
    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        let cursor = self.cursor.as_ref()?.lock().ok()?.clone();
        let order = if col == 0 {
            Order::Position { descending }
        } else {
            let key_col = self.is_key_col(col);
            let heap = &self.heap;
            let ranks = heap.class_ranks();
            let v = heap
                .with(|q| {
                    let mut all: Vec<(u64, RawMember)> =
                        (0..).zip(self.members(q, 0..self.rows)).collect();
                    let mut keys: Vec<((u8, u32, u64), u32)> = all
                        .iter()
                        .zip(0u32..)
                        .map(|((_, m), i)| {
                            let a = if key_col { m.key.unwrap_or(0) } else { m.value };
                            (address_key(q, ranks, a), i)
                        })
                        .collect();
                    crate::sources::sort_by_key_par(&mut keys, descending, |&(k, i)| {
                        // Ties by position, first first either way.
                        (k, if descending { u32::MAX - i } else { i })
                    });
                    let sorted: Vec<(u64, RawMember)> = keys
                        .iter()
                        .filter_map(|&(_, i)| all.get(i as usize).copied())
                        .collect();
                    all.clear();
                    sorted
                })
                .ok()?;
            Order::Members(v)
        };
        Some(Self {
            heap: self.heap.clone(),
            cursor: Some(Mutex::new(cursor)),
            kind: self.kind,
            rows: self.rows,
            summary: self.summary.clone(),
            sort: (col, descending),
            order,
        })
    }

    /// The value (else the key) of the member.
    fn target(&self, row: u64) -> Option<Target> {
        self.heap
            .with(|q| {
                let (_, m) = *self.shown(q, row..row + 1).first()?;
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

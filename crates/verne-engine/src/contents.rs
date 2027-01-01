//! One collection's contents, a page at a time (Eclipse MAT's `hash_entries`,
//! `extract_list_values` and `hash_set_values`): a map's entries, a list's or a set's
//! elements, each a brief of the object, in the order the collection stores them. An object
//! array is read as a list of its non-null slots.
//!
//! The members are walked one object at a time from the collection by a [`ContentCursor`],
//! which remembers where the walk was every [`CONTENT_CHECKPOINT`] members: a page costs the
//! members on it and at most that many before it, once the cursor has been past it.

use serde::Serialize;

use crate::colls::{ArrayStats, Counting, Facts, Member, Miss, ReadHeap, Walk, array_facts, facts};
use crate::inspect::{ObjectBrief, brief};
use crate::labels::Labeler;
use crate::layouts::{CollectionKind, Layout, Layouts};
use crate::objects::{Body, Objects, QueryError};

/// A member: an object or null (`address` 0).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContentItem<'v> {
    pub address: u64,
    /// The object at `address` (`None` for null and for addresses that are no object).
    pub object: Option<ObjectBrief<'v>>,
    /// What the object holds, in a few words ([`crate::Labeler`]), when its class has a rule.
    pub label: Option<String>,
}

/// An entry of a map, or an element (`key` is `None`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContentEntry<'v> {
    pub key: Option<ContentItem<'v>>,
    pub value: ContentItem<'v>,
}

/// One page of a collection.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CollectionContents<'v> {
    /// The collection.
    pub collection: ObjectBrief<'v>,
    /// The class whose layout it is read with (itself or an ancestor; `Object[]` for arrays).
    pub layout: &'static str,
    pub kind: CollectionKind,
    /// MAT's numbers for it (see `collection-fill` and `map-collisions`).
    pub size: Option<i64>,
    pub capacity: Option<i64>,
    pub fill_ratio: Option<f64>,
    pub collision_ratio: Option<f64>,
    /// Members skipped before the page.
    pub offset: u64,
    pub members: Vec<ContentEntry<'v>>,
    /// Whether members follow the page.
    pub more: bool,
}

/// Why [`collection_contents`] has no contents for an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotACollection {
    /// No known collection class is its class or an ancestor.
    Unknown,
    /// A known class whose fields match no layout of this dump's JDK.
    UnknownLayout(&'static str),
    /// A known class with nothing to read (MAT's catch-alls, such as `java.util.AbstractList`).
    NoContent(&'static str),
}

/// Members `offset..offset + limit` of collection `id`, each object described with strings
/// cut at `string_chars`. `Ok(Err(_))` when `id` is no collection verne can read. A
/// [`ContentCursor`] used once.
pub fn collection_contents<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<Result<CollectionContents<'v>, NotACollection>, QueryError> {
    objects
        .view
        .address_of(id)
        .ok_or(QueryError::NoObject(id))?;
    let collection = brief(objects, id, string_chars)?;
    Ok(match ContentCursor::new(objects, id)? {
        Ok(mut cursor) => Ok(cursor.page_of(objects, collection, offset, limit, string_chars)?),
        Err(not) => Err(not),
    })
}

/// Members between two remembered positions of a [`ContentCursor`].
pub const CONTENT_CHECKPOINT: u64 = 256;

/// One member as addresses (0 for null): an element (`key` is `None`) or a map's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawMember {
    pub key: Option<u64>,
    pub value: u64,
}

impl From<Member> for RawMember {
    fn from(m: Member) -> Self {
        match m {
            Member::Element(value) => Self { key: None, value },
            Member::Entry { key, value } => Self {
                key: Some(key),
                value,
            },
        }
    }
}

/// Pages through the members of one collection in the order [`collection_contents`] gives
/// them. While it walks it remembers the walk's position before every
/// [`CONTENT_CHECKPOINT`]th member (an array index; a hash table's bucket and chain node; a
/// list's node; a tree's in-order stack; a skip list's node; for a segmented map the segment
/// and the position in it; for a view the position in the collection it reads), so a page
/// is read from the last position at or before it, or from the furthest point reached.
/// Backing arrays are read from the index needed on, a piece at a time.
///
/// Holds no borrow (each call takes the objects), so it can be kept between pages. Memory:
/// the layouts of the dump's classes, and one position (about a hundred bytes, plus the stack
/// of a tree) per [`CONTENT_CHECKPOINT`] members passed ([`ContentCursor::checkpoint_bytes`]).
#[derive(Debug, Clone)]
pub struct ContentCursor {
    id: u32,
    layout: &'static str,
    kind: CollectionKind,
    facts: Option<Facts>,
    layouts: Layouts,
    walk: Walked,
}

/// The positions a [`ContentCursor`] remembers.
#[derive(Debug, Clone)]
struct Walked {
    every: u64,
    /// Positions before members `0, every, 2 every, ...`, up to the furthest point reached.
    marks: Vec<Walk>,
    /// The position before member `front_at`, the furthest reached.
    front: Walk,
    front_at: u64,
    /// The member count, once the walk has reached the end.
    counted: Option<u64>,
}

impl Walked {
    fn new(start: Walk, every: u64) -> Self {
        Self {
            every: every.max(1),
            marks: vec![start.clone()],
            front: start,
            front_at: 0,
            counted: None,
        }
    }

    /// Calls `f(number, member)` for members `offset..end` until it returns `false`.
    fn run(
        &mut self,
        heap: &mut ReadHeap<'_, '_, '_>,
        offset: u64,
        end: u64,
        f: &mut dyn FnMut(u64, Member) -> bool,
    ) -> Result<(), QueryError> {
        if self.counted.is_some_and(|c| offset >= c) || offset >= end {
            return Ok(());
        }
        let every = self.every;
        let mark = if offset < self.front_at {
            usize::try_from(offset / every)
                .ok()
                .and_then(|k| Some((self.marks.get(k)?.clone(), k as u64 * every)))
        } else {
            None
        };
        let from_front = mark.is_none();
        let (mut w, mut at) = match mark {
            Some(m) => m,
            None => (
                std::mem::replace(&mut self.front, Walk::Empty),
                self.front_at,
            ),
        };
        let mut result = Ok(());
        while at < end {
            if at % every == 0 && at / every == self.marks.len() as u64 {
                self.marks.push(w.clone());
            }
            match w.next(heap) {
                Err(e) => {
                    result = Err(e);
                    break;
                }
                Ok(None) => {
                    self.counted = Some(at);
                    break;
                }
                Ok(Some(m)) => {
                    at += 1;
                    if at > offset && !f(at - 1, m) {
                        break;
                    }
                }
            }
        }
        if result.is_err() {
            // The walk stopped inside a member: back to the last position remembered.
            if from_front {
                let k = self.marks.len().saturating_sub(1);
                self.front = self.marks.get(k).cloned().unwrap_or(Walk::Empty);
                self.front_at = k as u64 * every;
            }
        } else if from_front || at > self.front_at {
            self.front = w;
            self.front_at = at;
        }
        result
    }

    /// Whether member `n` exists. Walks up to it, and one member past it without moving the
    /// furthest point there.
    fn has(&mut self, heap: &mut ReadHeap<'_, '_, '_>, n: u64) -> Result<bool, QueryError> {
        if n > self.front_at {
            self.run(heap, self.front_at, n, &mut |_, _| true)?;
        }
        if let Some(c) = self.counted {
            return Ok(n < c);
        }
        if n < self.front_at {
            return Ok(true);
        }
        let mut w = self.front.clone();
        let next = w.next(heap)?;
        if next.is_none() {
            self.counted = Some(self.front_at);
        }
        Ok(next.is_some())
    }

    fn bytes(&self) -> usize {
        self.marks.capacity() * std::mem::size_of::<Walk>()
            + self.marks.iter().map(Walk::heap_bytes).sum::<usize>()
            + self.front.heap_bytes()
    }
}

impl ContentCursor {
    /// A cursor over the members of collection `id` (or of object array `id`: its non-null
    /// slots); `Ok(Err(_))` when `id` is no collection verne can read. Reads the collection's
    /// numbers; a collection whose size is its members counted (a queue without a size
    /// field, a skip list) is walked to the end here, remembering the positions.
    pub fn new(
        objects: &Objects<'_, '_>,
        id: u32,
    ) -> Result<Result<Self, NotACollection>, QueryError> {
        Self::with_interval(objects, id, CONTENT_CHECKPOINT)
    }

    fn with_interval(
        objects: &Objects<'_, '_>,
        id: u32,
        every: u64,
    ) -> Result<Result<Self, NotACollection>, QueryError> {
        let view = objects.view;
        let address = view.address_of(id).ok_or(QueryError::NoObject(id))?;
        let class = view.class_of(id).ok_or(QueryError::NoObject(id))?;
        let layouts = Layouts::resolve(view);
        let mut heap = ReadHeap::new(objects, &layouts);
        let (layout, kind, facts, walk) = match layouts.of(class).copied() {
            Some(l @ Layout::Known { name, kind, .. }) => {
                let start = Walk::start(&mut heap, address, 0)?;
                let reads = |a: u64| a == address || start.reads(a);
                let mut walk = Walked::new(start.clone(), every);
                // The facts count the members of this collection, or of one it reads through
                // (whose members map one to one to this one's): walk this one to the end.
                let mut count = |h: &mut ReadHeap<'_, '_, '_>, a: u64| {
                    if !reads(a) {
                        return Ok(None);
                    }
                    walk.run(h, walk.front_at, u64::MAX, &mut |_, _| true)?;
                    Ok(walk.counted)
                };
                let mut counting = Counting {
                    heap: &mut heap,
                    count: &mut count,
                };
                let f = match facts(&mut counting, address, &l) {
                    Ok(None) => return Ok(Err(NotACollection::NoContent(name))),
                    Ok(Some(f)) => Some(f),
                    Err(Miss::Query(e)) => return Err(e),
                    Err(Miss::NeedsRead) => None,
                };
                (name, kind, f, walk)
            }
            Some(Layout::Unknown { name, .. }) => {
                return Ok(Err(NotACollection::UnknownLayout(name)));
            }
            None => {
                let mut buf = Vec::new();
                let Ok(o) = objects.read(id, u64::MAX, &mut buf) else {
                    return Ok(Err(NotACollection::Unknown));
                };
                let Body::ObjectArray { length, elements } = o.body else {
                    return Ok(Err(NotACollection::Unknown));
                };
                let stats = ArrayStats::of(length, elements.as_bytes(), view.layout.id_size);
                (
                    "java.lang.Object[]",
                    CollectionKind::List,
                    Some(array_facts(stats)),
                    Walked::new(Walk::array(&mut heap, address)?, every),
                )
            }
        };
        drop(heap);
        Ok(Ok(Self {
            id,
            layout,
            kind,
            facts,
            layouts,
            walk,
        }))
    }

    /// The collection.
    pub fn object(&self) -> u32 {
        self.id
    }

    /// The class whose layout it is read with (itself or an ancestor; `Object[]` for arrays).
    pub fn layout(&self) -> &'static str {
        self.layout
    }

    pub fn kind(&self) -> CollectionKind {
        self.kind
    }

    /// Its size as MAT reads it (mostly the size field, which can differ from the members
    /// walked; see [`ContentCursor::counted`]).
    pub fn size(&self) -> Option<i64> {
        self.facts.and_then(|f| f.size)
    }

    pub fn capacity(&self) -> Option<i64> {
        self.facts.and_then(|f| f.capacity)
    }

    pub fn fill_ratio(&self) -> Option<f64> {
        self.facts.and_then(|f| f.fill)
    }

    /// Maps only.
    pub fn collision_ratio(&self) -> Option<f64> {
        self.facts.filter(|f| f.map).and_then(|f| f.collision)
    }

    /// The members, once a walk has reached the end.
    pub fn counted(&self) -> Option<u64> {
        self.walk.counted
    }

    /// Members walked so far (the furthest point reached).
    pub fn reached(&self) -> u64 {
        self.walk.front_at
    }

    /// Calls `f(number, member)` for each member from number `offset` on, until `f` returns
    /// `false`.
    pub fn visit(
        &mut self,
        objects: &Objects<'_, '_>,
        offset: u64,
        f: &mut dyn FnMut(u64, RawMember) -> bool,
    ) -> Result<(), QueryError> {
        let mut heap = ReadHeap::new(objects, &self.layouts);
        self.walk
            .run(&mut heap, offset, u64::MAX, &mut |n, m| f(n, m.into()))
    }

    /// Members `offset..offset + limit`, as [`collection_contents`] gives them.
    pub fn page<'v>(
        &mut self,
        objects: &Objects<'v, '_>,
        offset: u64,
        limit: usize,
        string_chars: usize,
    ) -> Result<CollectionContents<'v>, QueryError> {
        let collection = brief(objects, self.id, string_chars)?;
        self.page_of(objects, collection, offset, limit, string_chars)
    }

    /// Bytes held by the remembered positions.
    pub fn checkpoint_bytes(&self) -> usize {
        self.walk.bytes()
    }

    fn page_of<'v>(
        &mut self,
        objects: &Objects<'v, '_>,
        collection: ObjectBrief<'v>,
        offset: u64,
        limit: usize,
        string_chars: usize,
    ) -> Result<CollectionContents<'v>, QueryError> {
        let end = offset.saturating_add(limit as u64);
        let mut picked = Vec::with_capacity(limit.min(1024));
        let mut heap = ReadHeap::new(objects, &self.layouts);
        self.walk.run(&mut heap, offset, end, &mut |_, m| {
            picked.push(m);
            true
        })?;
        let more = self.walk.has(&mut heap, end)?;
        drop(heap);
        let mut labels = Labeler::new(objects);
        let mut item = |a: u64| -> Result<ContentItem<'v>, QueryError> {
            let (object, label) = match objects.id_at(a) {
                Some(i) if a != 0 => (Some(brief(objects, i, string_chars)?), labels.label(i)?),
                _ => (None, None),
            };
            Ok(ContentItem {
                address: a,
                object,
                label,
            })
        };
        let members = picked
            .into_iter()
            .map(|m| {
                Ok(match m {
                    Member::Element(e) => ContentEntry {
                        key: None,
                        value: item(e)?,
                    },
                    Member::Entry { key, value } => ContentEntry {
                        key: Some(item(key)?),
                        value: item(value)?,
                    },
                })
            })
            .collect::<Result<Vec<_>, QueryError>>()?;
        Ok(CollectionContents {
            collection,
            layout: self.layout,
            kind: self.kind,
            size: self.size(),
            capacity: self.capacity(),
            fill_ratio: self.fill_ratio(),
            collision_ratio: self.collision_ratio(),
            offset,
            members,
            more,
        })
    }
}

/// What a collection was read as: its layout's class name, its kind, and its numbers (when
/// they could be told without reading more).
type ReadAs = (&'static str, CollectionKind, Option<Facts>);

/// Reads collection `id` with its layout (an object array as a list of its non-null slots),
/// handing each member to `take` until it returns `false`; then what it was read as.
fn walk(
    objects: &Objects<'_, '_>,
    id: u32,
    take: &mut dyn FnMut(Member) -> bool,
) -> Result<Result<ReadAs, NotACollection>, QueryError> {
    let view = objects.view;
    let layouts = Layouts::resolve(view);
    let address = view.address_of(id).ok_or(QueryError::NoObject(id))?;
    let class = view.class_of(id).ok_or(QueryError::NoObject(id))?;
    let mut heap = ReadHeap::new(objects, &layouts);
    Ok(Ok(match layouts.of(class).copied() {
        Some(l @ Layout::Known { name, kind, .. }) => {
            let f = match facts(&mut heap, address, &l) {
                Ok(None) => return Ok(Err(NotACollection::NoContent(name))),
                Ok(Some(f)) => Some(f),
                Err(crate::colls::Miss::Query(e)) => return Err(e),
                Err(crate::colls::Miss::NeedsRead) => None,
            };
            heap.members(address, take)?;
            (name, kind, f)
        }
        Some(Layout::Unknown { name, .. }) => {
            return Ok(Err(NotACollection::UnknownLayout(name)));
        }
        None => {
            let mut buf = Vec::new();
            let Ok(o) = objects.read(id, u64::MAX, &mut buf) else {
                return Ok(Err(NotACollection::Unknown));
            };
            let Body::ObjectArray { length, elements } = o.body else {
                return Ok(Err(NotACollection::Unknown));
            };
            let stats = ArrayStats::of(length, elements.as_bytes(), view.layout.id_size);
            for e in &elements {
                if e != 0 && !take(Member::Element(e)) {
                    break;
                }
            }
            (
                "java.lang.Object[]",
                CollectionKind::List,
                Some(array_facts(stats)),
            )
        }
    }))
}

/// Calls `f(key, value)` for the members of collection `id` in the order
/// [`collection_contents`] lists them, as addresses (0 for null; `key` is `None` for lists
/// and sets), until `f` returns `false`. Nothing is described or labelled, and nothing is
/// kept: the walk reads one member's objects at a time. `Ok(Err(_))` when `id` is no
/// collection verne can read; else what it was read as.
pub fn collection_members(
    objects: &Objects<'_, '_>,
    id: u32,
    f: &mut dyn FnMut(Option<u64>, u64) -> bool,
) -> Result<Result<(&'static str, CollectionKind), NotACollection>, QueryError> {
    let mut take = |m: Member| match m {
        Member::Element(e) => f(None, e),
        Member::Entry { key, value } => f(Some(key), value),
    };
    Ok(walk(objects, id, &mut take)?.map(|(layout, kind, _)| (layout, kind)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::{BasicType, Value};

    use super::{NotACollection, collection_contents};
    use crate::layouts::CollectionKind;
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    #[allow(clippy::too_many_lines)] // the heap, then each collection
    fn pages_of_lists_maps_and_arrays() {
        let mut h = TestHeap::new();
        let items: Vec<u64> = (0..5).map(|_| h.object(C_OBJECT, &[])).collect();
        let al = h.typed_class(
            "java.util.ArrayList",
            C_OBJECT,
            &[("size", BasicType::Int), ("elementData", BasicType::Object)],
        );
        let back = h.array(&[items[0], items[1], items[2], 0]);
        let list = h.typed_object(al, &[Value::Int(3), Value::Object(back)]);
        let node = h.typed_class(
            "java.util.HashMap$Node",
            C_OBJECT,
            &[
                ("hash", BasicType::Int),
                ("key", BasicType::Object),
                ("value", BasicType::Object),
                ("next", BasicType::Object),
            ],
        );
        let hm = h.typed_class(
            "java.util.HashMap",
            C_OBJECT,
            &[("table", BasicType::Object), ("size", BasicType::Int)],
        );
        let n = h.typed_object(
            node,
            &[
                Value::Int(0),
                Value::Object(0),
                Value::Object(items[4]),
                Value::Object(0),
            ],
        );
        let table = h.array(&[0, n]);
        let map = h.typed_object(hm, &[Value::Object(table), Value::Int(1)]);
        let plain = h.object(C_OBJECT, &[]);
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let c = collection_contents(&objects, built.id(list), 1, 1, 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            (c.layout, c.kind, c.size, c.capacity),
            (
                "java.util.ArrayList",
                CollectionKind::List,
                Some(3),
                Some(4)
            )
        );
        assert_eq!(c.members.len(), 1);
        assert_eq!(c.members[0].value.address, items[1]);
        assert!(c.members[0].key.is_none());
        assert!(c.more);
        let tail = collection_contents(&objects, built.id(list), 2, 5, 0)
            .unwrap()
            .unwrap();
        assert!(!tail.more);
        assert_eq!(tail.members.len(), 1);
        let m = collection_contents(&objects, built.id(map), 0, 10, 0)
            .unwrap()
            .unwrap();
        assert_eq!(m.kind, CollectionKind::Map);
        assert_eq!(m.collision_ratio, Some(0.0));
        let e = &m.members[0];
        assert_eq!(e.key.as_ref().unwrap().address, 0);
        assert!(e.key.as_ref().unwrap().object.is_none());
        assert_eq!(e.value.object.as_ref().unwrap().address, items[4]);
        let a = collection_contents(&objects, built.id(back), 0, 10, 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            (a.layout, a.size, a.members.len()),
            ("java.lang.Object[]", Some(3), 3)
        );
        assert_eq!(
            collection_contents(&objects, built.id(plain), 0, 10, 0).unwrap(),
            Err(NotACollection::Unknown)
        );
        // The bare walk: the same members, as addresses, and it stops when asked.
        let mut got = Vec::new();
        let read = super::collection_members(&objects, built.id(map), &mut |k, v| {
            got.push((k, v));
            true
        })
        .unwrap()
        .unwrap();
        assert_eq!(read, ("java.util.HashMap", CollectionKind::Map));
        assert_eq!(got, [(Some(0), items[4])]);
        let mut n = 0;
        super::collection_members(&objects, built.id(list), &mut |k, _| {
            assert!(k.is_none());
            n += 1;
            n < 2
        })
        .unwrap()
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            super::collection_members(&objects, built.id(plain), &mut |_, _| true).unwrap(),
            Err(NotACollection::Unknown)
        );
    }

    #[test]
    fn linked_lists_keep_null_elements_and_queues_skip_them() {
        let mut h = TestHeap::new();
        let items: Vec<u64> = (0..3).map(|_| h.object(C_OBJECT, &[])).collect();
        let node = h.typed_class(
            "java.util.LinkedList$Node",
            C_OBJECT,
            &[
                ("item", BasicType::Object),
                ("next", BasicType::Object),
                ("prev", BasicType::Object),
            ],
        );
        let ll = h.typed_class(
            "java.util.LinkedList",
            C_OBJECT,
            &[
                ("size", BasicType::Int),
                ("first", BasicType::Object),
                ("last", BasicType::Object),
            ],
        );
        // a, null, b, null, c: built from the end.
        let mut next = 0;
        for item in [items[2], 0, items[1], 0, items[0]] {
            next = h.typed_object(
                node,
                &[Value::Object(item), Value::Object(next), Value::Object(0)],
            );
        }
        let list = h.typed_object(ll, &[Value::Int(5), Value::Object(next), Value::Object(0)]);
        let qnode = h.typed_class(
            "java.util.concurrent.ConcurrentLinkedQueue$Node",
            C_OBJECT,
            &[("item", BasicType::Object), ("next", BasicType::Object)],
        );
        let clq = h.typed_class(
            "java.util.concurrent.ConcurrentLinkedQueue",
            C_OBJECT,
            &[("head", BasicType::Object), ("tail", BasicType::Object)],
        );
        // The head, then a, a removed node (null item), b.
        let mut next = 0;
        for item in [items[1], 0, items[0], 0] {
            next = h.typed_object(qnode, &[Value::Object(item), Value::Object(next)]);
        }
        let queue = h.typed_object(clq, &[Value::Object(next), Value::Object(0)]);
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let c = collection_contents(&objects, built.id(list), 0, 10, 0)
            .unwrap()
            .unwrap();
        let got: Vec<u64> = c.members.iter().map(|m| m.value.address).collect();
        assert_eq!(c.size, Some(5));
        assert_eq!(got, [items[0], 0, items[1], 0, items[2]]);
        let q = collection_contents(&objects, built.id(queue), 0, 10, 0)
            .unwrap()
            .unwrap();
        let got: Vec<u64> = q.members.iter().map(|m| m.value.address).collect();
        assert_eq!((q.size, got), (Some(2), vec![items[0], items[1]]));
    }
}

/// The cursor against the walk from the first member ([`ReadHeap::members`]) for every shape.
#[cfg(test)]
mod cursor_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::print_stdout,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::too_many_lines
    )]

    use verne_hprof::{BasicType, Value};

    use super::{ContentCursor, RawMember, collection_contents};
    use crate::colls::{Member, ReadHeap};
    use crate::layouts::{Layout, Layouts};
    use crate::objects::{Body, DumpReader, Objects};
    use crate::testheap::{C_OBJECT, Rng, TestHeap};

    const I: BasicType = BasicType::Int;
    const O: BasicType = BasicType::Object;

    fn obj(a: u64) -> Value {
        Value::Object(a)
    }

    /// Every member of collection `id` walked from the first (an object array: its non-null
    /// slots).
    fn full(objects: &Objects<'_, '_>, layouts: &Layouts, id: u32) -> Vec<RawMember> {
        let view = objects.view;
        let address = view.address_of(id).unwrap();
        let class = view.class_of(id).unwrap();
        let mut out = Vec::new();
        if let Some(Layout::Known { .. }) = layouts.of(class) {
            let mut heap = ReadHeap::new(objects, layouts);
            heap.members(address, &mut |m: Member| {
                out.push(RawMember::from(m));
                true
            })
            .unwrap();
        } else {
            let mut buf = Vec::new();
            let o = objects.read(id, u64::MAX, &mut buf).unwrap();
            let Body::ObjectArray { elements, .. } = o.body else {
                panic!("no collection");
            };
            out.extend(
                elements
                    .into_iter()
                    .filter(|&e| e != 0)
                    .map(|value| RawMember { key: None, value }),
            );
        }
        out
    }

    fn raw(c: &super::CollectionContents<'_>) -> Vec<RawMember> {
        c.members
            .iter()
            .map(|e| RawMember {
                key: e.key.as_ref().map(|k| k.address),
                value: e.value.address,
            })
            .collect()
    }

    fn slice(all: &[RawMember], offset: u64, limit: u64) -> &[RawMember] {
        let n = all.len() as u64;
        &all[offset.min(n) as usize..offset.saturating_add(limit).min(n) as usize]
    }

    /// Pages and visits of collection `id` at many offsets through cursors remembering a
    /// position every `every` members, against the members walked from the first. Returns the
    /// member count.
    fn check(objects: &Objects<'_, '_>, layouts: &Layouts, id: u32, every: u64, seed: u64) -> u64 {
        let want = full(objects, layouts, id);
        let n = want.len() as u64;
        let mut rng = Rng(seed | 1);
        // One cursor through scattered pages: far forward past every checkpoint first, then
        // back, then around.
        let mut c = ContentCursor::with_interval(objects, id, every)
            .unwrap()
            .unwrap();
        let mut plan = vec![
            (n * 3 / 4, 5),
            (0, 3),
            (n / 2, 2 * every),
            (n.saturating_sub(1), 4),
            (n + 3, 2),
            (n / 3, 0),
            (n, 0),
        ];
        for _ in 0..24 {
            let off = rng.next() % (n + 2);
            let lim = rng.next() % (3 * every + 2);
            plan.push((off, lim));
        }
        // Sequential pages, as a table scrolled down.
        plan.extend((0..8).map(|k| (k * (every + 1), every + 1)));
        for (off, lim) in plan {
            let p = c.page(objects, off, lim as usize, 0).unwrap();
            assert_eq!(raw(&p), slice(&want, off, lim), "page {off}+{lim} of {n}");
            assert_eq!(
                p.more,
                off.saturating_add(lim) < n,
                "more at {off}+{lim} of {n}"
            );
            let mut got = Vec::new();
            c.visit(objects, off, &mut |i, m| {
                assert_eq!(i, off + got.len() as u64);
                got.push(m);
                (got.len() as u64) < lim
            })
            .unwrap();
            // The member that answers `false` is the last one given.
            assert_eq!(got, slice(&want, off, lim.max(1)));
            assert!(c.reached() <= n);
        }
        // A fresh cursor read through in one visit counts the members.
        let mut c = ContentCursor::with_interval(objects, id, every)
            .unwrap()
            .unwrap();
        let mut got = Vec::new();
        c.visit(objects, 0, &mut |_, m| {
            got.push(m);
            true
        })
        .unwrap();
        assert_eq!(got, want);
        assert_eq!((c.counted(), c.reached()), (Some(n), n));
        // Then any page from the checkpoints.
        for _ in 0..8 {
            let off = rng.next() % (n + 1);
            let p = c.page(objects, off, 7, 0).unwrap();
            assert_eq!(raw(&p), slice(&want, off, 7));
        }
        // The one-off query agrees.
        let off = n / 2;
        let one = collection_contents(objects, id, off, 9, 0)
            .unwrap()
            .unwrap();
        let again = c.page(objects, off, 9, 0).unwrap();
        assert_eq!(one, again);
        n
    }

    /// Checks every collection in `at` with several intervals; returns their member counts.
    fn check_all(h: &TestHeap, at: &[u64]) -> Vec<u64> {
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let layouts = Layouts::resolve(&v);
        at.iter()
            .enumerate()
            .map(|(i, &a)| {
                let id = built.id(a);
                let n = check(&objects, &layouts, id, 1, i as u64 + 1);
                for every in [3, 64, 256] {
                    assert_eq!(check(&objects, &layouts, id, every, i as u64 + every), n);
                }
                n
            })
            .collect()
    }

    fn objects_n(h: &mut TestHeap, n: usize) -> Vec<u64> {
        (0..n).map(|_| h.object(C_OBJECT, &[])).collect()
    }

    /// Nulls at every seventh place.
    fn holes(items: &[u64]) -> Vec<u64> {
        items
            .iter()
            .enumerate()
            .map(|(i, &x)| if i % 7 == 3 { 0 } else { x })
            .collect()
    }

    #[test]
    fn cursor_is_send() {
        fn send<T: Send + 'static>() {}
        send::<ContentCursor>();
    }

    #[test]
    fn array_shapes_page_as_walked() {
        let mut h = TestHeap::new();
        let items = objects_n(&mut h, 3000);
        let abs = h.typed_class("java.util.AbstractList", C_OBJECT, &[]);
        let al = h.typed_class(
            "java.util.ArrayList",
            abs,
            &[("size", I), ("elementData", O)],
        );
        let mut slots = holes(&items);
        slots.extend([0; 500]);
        let back = h.array(&slots);
        let list = h.typed_object(al, &[Value::Int(3000), obj(back)]);
        let asl = h.typed_class("java.util.Arrays$ArrayList", abs, &[("a", O)]);
        let as_list = h.typed_object(asl, &[obj(back)]);
        let cow = h.typed_class(
            "java.util.concurrent.CopyOnWriteArrayList",
            C_OBJECT,
            &[("array", O)],
        );
        let cow_list = h.typed_object(cow, &[obj(back)]);
        let sub = h.typed_class(
            "java.util.ArrayList$SubList",
            abs,
            &[("size", I), ("root", O), ("offset", I)],
        );
        let sub_list = h.typed_object(sub, &[Value::Int(1500), obj(list), Value::Int(500)]);
        // ArrayDeque: 2500 elements from slot 3000 of 4096, wrapping.
        let dq = h.typed_class(
            "java.util.ArrayDeque",
            C_OBJECT,
            &[("elements", O), ("head", I), ("tail", I)],
        );
        let mut ring = vec![0u64; 4096];
        for (k, &x) in items[..2500].iter().enumerate() {
            ring[(3000 + k) % 4096] = x;
        }
        let ring = h.array(&ring);
        let deque = h.typed_object(dq, &[obj(ring), Value::Int(3000), Value::Int(1404)]);
        let setn = h.typed_class(
            "java.util.ImmutableCollections$SetN",
            C_OBJECT,
            &[("elements", O), ("size", I)],
        );
        let set_n = h.typed_object(setn, &[obj(back), Value::Int(2572)]);
        // IdentityHashMap: keys and values in pairs of slots, 2500 of 4096 pairs used.
        let ihm = h.typed_class(
            "java.util.IdentityHashMap",
            C_OBJECT,
            &[("table", O), ("size", I)],
        );
        let mut random = Rng(7);
        let mut pairs = vec![0u64; 8192];
        for (k, &x) in items[..2500].iter().enumerate() {
            let mut p = random.below(4096) as usize;
            while pairs[2 * p] != 0 {
                p = (p + 1) % 4096;
            }
            pairs[2 * p] = x;
            pairs[2 * p + 1] = if k % 5 == 0 { 0 } else { items[k + 1] };
        }
        let table = h.array(&pairs);
        let identity = h.typed_object(ihm, &[obj(table), Value::Int(2500)]);
        let immutable_map = h.typed_class(
            "java.util.ImmutableCollections$MapN",
            C_OBJECT,
            &[("table", O), ("size", I)],
        );
        let map_n = h.typed_object(immutable_map, &[obj(table), Value::Int(2500)]);
        // EnumMap and RegularEnumSet over 70 constants.
        let em = h.typed_class(
            "java.util.EnumMap",
            C_OBJECT,
            &[("keyUniverse", O), ("vals", O), ("size", I)],
        );
        let universe = h.array(&items[..70]);
        let vals = h.array(&holes(&items[100..170]));
        let enum_map = h.typed_object(em, &[obj(universe), obj(vals), Value::Int(60)]);
        let es = h.typed_class(
            "java.util.RegularEnumSet",
            C_OBJECT,
            &[("elements", BasicType::Long), ("universe", O)],
        );
        let enum_set = h.typed_object(es, &[Value::Long(0x5a5a_0f0f_3c3c_9999), obj(universe)]);
        let plain = h.array(&holes(&items));
        let empty = h.array(&[]);
        let r = check_all(
            &h,
            &[
                list, as_list, cow_list, sub_list, deque, set_n, identity, map_n, enum_map,
                enum_set, plain, empty,
            ],
        );
        assert_eq!(
            r,
            [
                3000, 2571, 2571, 1500, 2500, 2571, 2500, 2500, 60, 32, 2571, 0
            ]
        );
    }

    /// `n` nodes of `node` (fields: `hash`, key, value, `next`) in `buckets` chains; every
    /// `tree`th used bucket (if any) a `ConcurrentHashMap$TreeBin` leading to its chain.
    fn table(
        h: &mut TestHeap,
        rng: &mut Rng,
        node: u64,
        bin: Option<u64>,
        keys: &[u64],
        buckets: usize,
    ) -> u64 {
        let mut chains = vec![Vec::new(); buckets];
        for (k, &key) in keys.iter().enumerate() {
            chains[rng.below(buckets as u32) as usize].push((key, keys[(k + 1) % keys.len()]));
        }
        let mut heads = Vec::new();
        for (b, chain) in chains.iter().enumerate() {
            let mut next = 0;
            for &(k, v) in chain.iter().rev() {
                next = h.typed_object(node, &[Value::Int(0), obj(k), obj(v), obj(next)]);
            }
            if let Some(bin) = bin
                && next != 0
                && b % 5 == 0
            {
                // Its own field first, then those of the node class.
                next = h.typed_object(bin, &[obj(next), Value::Int(-2), obj(0), obj(0), obj(0)]);
            }
            heads.push(next);
        }
        h.array(&heads)
    }

    #[test]
    fn hash_shapes_and_views_page_as_walked() {
        let mut h = TestHeap::new();
        let mut rng = Rng(11);
        let keys = objects_n(&mut h, 3000);
        let am = h.typed_class("java.util.AbstractMap", C_OBJECT, &[]);
        let node = h.typed_class(
            "java.util.HashMap$Node",
            C_OBJECT,
            &[("hash", I), ("key", O), ("value", O), ("next", O)],
        );
        let hm = h.typed_class("java.util.HashMap", am, &[("table", O), ("size", I)]);
        let t = table(&mut h, &mut rng, node, None, &keys, 1024);
        let map = h.typed_object(hm, &[obj(t), Value::Int(3000)]);
        let empty_table = h.array(&[0; 16]);
        let empty = h.typed_object(hm, &[obj(empty_table), Value::Int(0)]);
        let aset = h.typed_class("java.util.AbstractSet", C_OBJECT, &[]);
        let hs = h.typed_class("java.util.HashSet", aset, &[("map", O)]);
        let set = h.typed_object(hs, &[obj(map)]);
        let ks = h.typed_class("java.util.HashMap$KeySet", aset, &[("this$0", O)]);
        let key_set = h.typed_object(ks, &[obj(map)]);
        let vs = h.typed_class("java.util.HashMap$Values", C_OBJECT, &[("this$0", O)]);
        let values = h.typed_object(vs, &[obj(map)]);
        let um = h.typed_class(
            "java.util.Collections$UnmodifiableMap",
            C_OBJECT,
            &[("m", O)],
        );
        let unmodifiable = h.typed_object(um, &[obj(map)]);
        // A view of a view.
        let us = h.typed_class(
            "java.util.Collections$UnmodifiableSet",
            C_OBJECT,
            &[("c", O)],
        );
        let wrapped = h.typed_object(us, &[obj(key_set)]);
        // ConcurrentHashMap with tree bins.
        let cnode = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$Node",
            C_OBJECT,
            &[("hash", I), ("key", O), ("val", O), ("next", O)],
        );
        let bin = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$TreeBin",
            cnode,
            &[("first", O)],
        );
        let chm = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap",
            am,
            &[
                ("table", O),
                ("baseCount", BasicType::Long),
                ("counterCells", O),
            ],
        );
        let ct = table(&mut h, &mut rng, cnode, Some(bin), &keys[..2000], 256);
        let cmap = h.typed_object(chm, &[obj(ct), Value::Long(2000), obj(0)]);
        let kv = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$KeySetView",
            aset,
            &[("map", O)],
        );
        let ckeys = h.typed_object(kv, &[obj(cmap)]);
        let r = check_all(
            &h,
            &[
                map,
                empty,
                set,
                key_set,
                values,
                unmodifiable,
                wrapped,
                cmap,
                ckeys,
            ],
        );
        assert_eq!(r, [3000, 0, 3000, 3000, 3000, 3000, 3000, 2000, 2000]);
    }

    #[test]
    fn segmented_maps_page_as_walked() {
        let mut h = TestHeap::new();
        let mut rng = Rng(5);
        let keys = objects_n(&mut h, 2400);
        let entry = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$HashEntry",
            C_OBJECT,
            &[("hash", I), ("key", O), ("value", O), ("next", O)],
        );
        let seg = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$Segment",
            C_OBJECT,
            &[("count", I), ("table", O)],
        );
        let chm = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap",
            C_OBJECT,
            &[("segments", O), ("segmentMask", I)],
        );
        let mut segs = Vec::new();
        for (s, part) in keys.chunks(200).enumerate() {
            if s % 4 == 1 {
                segs.push(0);
            }
            let t = table(&mut h, &mut rng, entry, None, part, 64);
            segs.push(h.typed_object(seg, &[Value::Int(200), obj(t)]));
        }
        let segments = h.array(&segs);
        let map = h.typed_object(chm, &[obj(segments), Value::Int(15)]);
        assert_eq!(check_all(&h, &[map]), [2400]);
    }

    /// A balanced tree of `TreeMap$Entry` over `keys`; its root.
    fn tree(h: &mut TestHeap, entry: u64, keys: &[u64]) -> u64 {
        if keys.is_empty() {
            return 0;
        }
        let mid = keys.len() / 2;
        let left = tree(h, entry, &keys[..mid]);
        let right = tree(h, entry, &keys[mid + 1..]);
        h.typed_object(
            entry,
            &[
                obj(keys[mid]),
                obj(keys[mid]),
                obj(left),
                obj(right),
                obj(0),
            ],
        )
    }

    #[test]
    fn linked_tree_and_skip_shapes_page_as_walked() {
        let mut h = TestHeap::new();
        let items = objects_n(&mut h, 3000);
        // LinkedList (first and last), null elements kept.
        let lnode = h.typed_class(
            "java.util.LinkedList$Node",
            C_OBJECT,
            &[("item", O), ("next", O), ("prev", O)],
        );
        let ll = h.typed_class(
            "java.util.LinkedList",
            C_OBJECT,
            &[("size", I), ("first", O), ("last", O)],
        );
        let mut next = 0;
        for &x in holes(&items).iter().rev() {
            next = h.typed_object(lnode, &[obj(x), obj(next), obj(0)]);
        }
        let list = h.typed_object(ll, &[Value::Int(3000), obj(next), obj(0)]);
        // ConcurrentLinkedQueue: no size field (counted), a null head, null items skipped.
        let qnode = h.typed_class(
            "java.util.concurrent.ConcurrentLinkedQueue$Node",
            C_OBJECT,
            &[("item", O), ("next", O)],
        );
        let clq = h.typed_class(
            "java.util.concurrent.ConcurrentLinkedQueue",
            C_OBJECT,
            &[("head", O), ("tail", O)],
        );
        let mut next = 0;
        for &x in holes(&items[..2000]).iter().rev() {
            next = h.typed_object(qnode, &[obj(x), obj(next)]);
        }
        let head = h.typed_object(qnode, &[obj(0), obj(next)]);
        let queue = h.typed_object(clq, &[obj(head), obj(0)]);
        // LinkedBlockingQueue: `count.value`, the head skipped.
        let ai = h.typed_class(
            "java.util.concurrent.atomic.AtomicInteger",
            C_OBJECT,
            &[("value", I)],
        );
        let count = h.typed_object(ai, &[Value::Int(1500)]);
        let bnode = h.typed_class(
            "java.util.concurrent.LinkedBlockingQueue$Node",
            C_OBJECT,
            &[("item", O), ("next", O)],
        );
        let lbq = h.typed_class(
            "java.util.concurrent.LinkedBlockingQueue",
            C_OBJECT,
            &[("count", O), ("head", O), ("last", O)],
        );
        let mut next = 0;
        for &x in items[..1500].iter().rev() {
            next = h.typed_object(bnode, &[obj(x), obj(next)]);
        }
        let head = h.typed_object(bnode, &[obj(0), obj(next)]);
        let blocking = h.typed_object(lbq, &[obj(count), obj(head), obj(0)]);
        // TreeMap and a TreeSet over it.
        let te = h.typed_class(
            "java.util.TreeMap$Entry",
            C_OBJECT,
            &[
                ("key", O),
                ("value", O),
                ("left", O),
                ("right", O),
                ("parent", O),
            ],
        );
        let tm = h.typed_class("java.util.TreeMap", C_OBJECT, &[("root", O), ("size", I)]);
        let root = tree(&mut h, te, &items);
        let tmap = h.typed_object(tm, &[obj(root), Value::Int(3000)]);
        let ts = h.typed_class("java.util.TreeSet", C_OBJECT, &[("m", O)]);
        let tset = h.typed_object(ts, &[obj(tmap)]);
        // ConcurrentSkipListMap (counted) and a set over it.
        let snode = h.typed_class(
            "java.util.concurrent.ConcurrentSkipListMap$Node",
            C_OBJECT,
            &[("key", O), ("val", O), ("next", O)],
        );
        let hi = h.typed_class(
            "java.util.concurrent.ConcurrentSkipListMap$HeadIndex",
            C_OBJECT,
            &[("node", O)],
        );
        let sl = h.typed_class(
            "java.util.concurrent.ConcurrentSkipListMap",
            C_OBJECT,
            &[("head", O)],
        );
        let mut next = 0;
        for &x in items[..2200].iter().rev() {
            next = h.typed_object(snode, &[obj(x), obj(x), obj(next)]);
        }
        let base = h.typed_object(snode, &[obj(0), obj(0), obj(next)]);
        let hidx = h.typed_object(hi, &[obj(base)]);
        let skip = h.typed_object(sl, &[obj(hidx)]);
        let sls = h.typed_class(
            "java.util.concurrent.ConcurrentSkipListSet",
            C_OBJECT,
            &[("m", O)],
        );
        let skip_set = h.typed_object(sls, &[obj(skip)]);
        // A wrapper of a list.
        let sc = h.typed_class(
            "java.util.Collections$SynchronizedCollection",
            C_OBJECT,
            &[("c", O), ("mutex", O)],
        );
        let sync = h.typed_object(sc, &[obj(list), obj(0)]);
        let r = check_all(
            &h,
            &[list, queue, blocking, tmap, tset, skip, skip_set, sync],
        );
        assert_eq!(r, [3000, 1714, 1500, 3000, 3000, 2200, 2200, 3000]);
        // Counted sizes are known from the start.
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        for (a, n) in [(queue, 1714i64), (skip, 2200), (skip_set, 2200)] {
            let c = ContentCursor::new(&objects, built.id(a)).unwrap().unwrap();
            assert_eq!((c.size(), c.counted()), (Some(n), Some(n.cast_unsigned())));
            assert!(c.checkpoint_bytes() > 0);
        }
    }

    #[test]
    fn small_shapes_page_as_walked() {
        let mut h = TestHeap::new();
        let items = objects_n(&mut h, 4);
        let sl = h.typed_class(
            "java.util.Collections$SingletonList",
            C_OBJECT,
            &[("element", O)],
        );
        let single = h.typed_object(sl, &[obj(items[0])]);
        let sm = h.typed_class(
            "java.util.Collections$SingletonMap",
            C_OBJECT,
            &[("k", O), ("v", O)],
        );
        let single_map = h.typed_object(sm, &[obj(items[0]), obj(items[1])]);
        let cl = h.typed_class(
            "java.util.Collections$CopiesList",
            C_OBJECT,
            &[("n", I), ("element", O)],
        );
        let copies = h.typed_object(cl, &[Value::Int(1000), obj(items[2])]);
        let l12 = h.typed_class(
            "java.util.ImmutableCollections$List12",
            C_OBJECT,
            &[("e0", O), ("e1", O)],
        );
        let one = h.typed_object(l12, &[obj(items[0]), obj(0)]);
        let two = h.typed_object(l12, &[obj(items[0]), obj(items[3])]);
        let s2 = h.typed_class(
            "java.util.ImmutableCollections$Set2",
            C_OBJECT,
            &[("e0", O), ("e1", O)],
        );
        let set2 = h.typed_object(s2, &[obj(0), obj(items[3])]);
        let el = h.typed_class("java.util.Collections$EmptyList", C_OBJECT, &[]);
        let empty = h.typed_object(el, &[]);
        let r = check_all(&h, &[single, single_map, copies, one, two, set2, empty]);
        assert_eq!(r, [1, 1, 1000, 1, 2, 1, 0]);
    }

    /// Every collection of the collections fixtures: the cursor against the walk from the
    /// first member.
    /// `VERNE_FIXTURES=... cargo test -p verne-engine --release -- --ignored cursor_matches_the_walk_on_the_fixtures`
    #[test]
    #[ignore = "needs the generated fixtures"]
    fn cursor_matches_the_walk_on_the_fixtures() {
        use verne_index::{IndexOptions, build_index, scan};
        use verne_store::FileSource;
        let dir = std::env::var_os("VERNE_FIXTURES").map_or_else(
            || std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures"),
            std::path::PathBuf::from,
        );
        let mut seen = 0;
        for variant in ["g1", "nocoops"] {
            let path = dir.join(format!("collections-{variant}.hprof"));
            if !path.exists() {
                println!("no {}", path.display());
                continue;
            }
            let src = FileSource::open(&path).unwrap();
            let s = scan(&src).unwrap();
            let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {}).unwrap();
            let view = hi.view(&s.strings).unwrap();
            let reader = DumpReader::new(&view, &src);
            let objects = Objects::new(&view, &reader);
            let layouts = Layouts::resolve(&view);
            let (mut collections, mut members, mut biggest) = (0u64, 0u64, 0u64);
            for id in view.address_index.class_count()..view.objects {
                let Some(class) = view.class_of(id) else {
                    continue;
                };
                let Some(Layout::Known { .. }) = layouts.of(class) else {
                    continue;
                };
                let Ok(Ok(_)) = ContentCursor::new(&objects, id) else {
                    continue;
                };
                let n = check(&objects, &layouts, id, 16, u64::from(id));
                collections += 1;
                members += n;
                biggest = biggest.max(n);
            }
            println!("{variant}: {collections} collections, {members} members, largest {biggest}");
            assert!(collections > 100);
            seen += 1;
        }
        assert!(seen > 0, "no fixtures in {}", dir.display());
    }

    /// Timings on a map of a million entries (release build):
    /// `cargo test -p verne-engine --release -- --ignored --nocapture cursor_timings`
    #[test]
    #[ignore = "a timing, a large heap"]
    fn cursor_timings() {
        use std::time::Instant;
        let n = 1_000_000usize;
        let mut h = TestHeap::new();
        let mut rng = Rng(3);
        let t0 = Instant::now();
        let keys = objects_n(&mut h, n);
        let node = h.typed_class(
            "java.util.HashMap$Node",
            C_OBJECT,
            &[("hash", I), ("key", O), ("value", O), ("next", O)],
        );
        let hm = h.typed_class("java.util.HashMap", C_OBJECT, &[("table", O), ("size", I)]);
        let t = table(&mut h, &mut rng, node, None, &keys, 1 << 20);
        let map = h.typed_object(hm, &[obj(t), Value::Int(i32::try_from(n).unwrap())]);
        let te = h.typed_class(
            "java.util.TreeMap$Entry",
            C_OBJECT,
            &[
                ("key", O),
                ("value", O),
                ("left", O),
                ("right", O),
                ("parent", O),
            ],
        );
        let tm = h.typed_class("java.util.TreeMap", C_OBJECT, &[("root", O), ("size", I)]);
        let root = tree(&mut h, te, &keys);
        let tmap = h.typed_object(tm, &[obj(root), Value::Int(i32::try_from(n).unwrap())]);
        let built = h.build();
        println!("heap built in {:?}", t0.elapsed());
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        for (name, a) in [("HashMap", map), ("TreeMap", tmap)] {
            let id = built.id(a);
            let t = Instant::now();
            let mut c = ContentCursor::new(&objects, id).unwrap().unwrap();
            let p = c.page(&objects, 0, 100, 80).unwrap();
            let first = t.elapsed();
            assert_eq!(p.members.len(), 100);
            let t = Instant::now();
            let p = c.page(&objects, 800_000, 100, 80).unwrap();
            let jump = t.elapsed();
            assert_eq!(p.members.len(), 100);
            let t = Instant::now();
            let p = c.page(&objects, 800_100, 100, 80).unwrap();
            let next = t.elapsed();
            assert_eq!(p.members.len(), 100);
            let t = Instant::now();
            let p = c.page(&objects, 400_050, 100, 80).unwrap();
            let back = t.elapsed();
            assert_eq!(p.members.len(), 100);
            let t = Instant::now();
            c.visit(&objects, 0, &mut |_, _| true).unwrap();
            let all = t.elapsed();
            let t = Instant::now();
            let old = collection_contents(&objects, id, 800_000, 100, 80)
                .unwrap()
                .unwrap();
            let one_off = t.elapsed();
            assert_eq!(old.members.len(), 100);
            println!(
                "{name}: first page {first:?}; page at 800000 after a jump {jump:?}; the next \
                 {next:?}; back at 400050 {back:?}; the rest walked in {all:?}; counted {:?}; \
                 one-off page at 800000 {one_off:?}; checkpoints {} bytes",
                c.counted(),
                c.checkpoint_bytes()
            );
        }
    }
}

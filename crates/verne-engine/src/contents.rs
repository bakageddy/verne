//! One collection's contents, a page at a time (Eclipse MAT's `hash_entries`,
//! `extract_list_values` and `hash_set_values`): a map's entries, a list's or a set's
//! elements, each a brief of the object, in the order the collection stores them. An object
//! array is read as a list of its non-null slots.
//!
//! The members are walked one object at a time from the collection, so a page costs the
//! members before it and on it, not the collection's size.

use serde::Serialize;

use crate::colls::{ArrayStats, Facts, Member, ReadHeap, array_facts, facts};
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
/// cut at `string_chars`. `Ok(Err(_))` when `id` is no collection verne can read.
pub fn collection_contents<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<Result<CollectionContents<'v>, NotACollection>, QueryError> {
    let collection = brief(objects, id, string_chars)?;
    let mut members = Vec::new();
    let mut seen = 0u64;
    let want = offset.saturating_add(limit as u64);
    let mut take = |m: Member| {
        if seen >= offset && seen < want {
            members.push(m);
        }
        seen += 1;
        // One more than the page, to tell whether more follow.
        seen <= want
    };
    let (layout, kind, f) = match walk(objects, id, &mut take)? {
        Ok(w) => w,
        Err(e) => return Ok(Err(e)),
    };
    let more = seen > want;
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
    let members = members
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
    Ok(Ok(CollectionContents {
        collection,
        layout,
        kind,
        size: f.and_then(|f| f.size),
        capacity: f.and_then(|f| f.capacity),
        fill_ratio: f.and_then(|f| f.fill),
        collision_ratio: f.filter(|f| f.map).and_then(|f| f.collision),
        offset,
        members,
        more,
    }))
}

/// What a collection was read as: its layout's class name, its kind, and its numbers (when
/// they could be told without reading more).
type Walked = (&'static str, CollectionKind, Option<Facts>);

/// Reads collection `id` with its layout (an object array as a list of its non-null slots),
/// handing each member to `take` until it returns `false`; then what it was read as.
fn walk(
    objects: &Objects<'_, '_>,
    id: u32,
    take: &mut dyn FnMut(Member) -> bool,
) -> Result<Result<Walked, NotACollection>, QueryError> {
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

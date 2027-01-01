//! The array queries of Eclipse MAT's "Java Collections" category: arrays grouped by size,
//! the fill ratio of object arrays, and primitive arrays with one value throughout. One
//! parallel pass over the array records of the scope, reading a record's header (and, for the
//! fill and constant queries, its elements) where the mapped dump lends it.
//!
//! Memory: one map per worker keyed by the groups (lengths, buckets or values), not by array.

use std::collections::HashMap;

use serde::Serialize;
use verne_hprof::{BasicType, Value};

use crate::collquery::{CollectionScope, RatioRow, Ratios, add_ratio, ratio_bucket, ratio_rows};
use crate::colls::{ArrayStats, array_facts};
use crate::fields::{ArrayRecord, array_record};
use crate::inspect::PrimitiveJson;
use crate::objects::{Objects, QueryError};

/// What a pass over the arrays counted besides its groups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ArrayCounts {
    /// Arrays read.
    pub arrays: u64,
    /// Primitive arrays the dump has no elements for (written without their data).
    pub without_data: u64,
}

/// Calls `visit(state, id, shallow, record)` for every array of `scope` whose class `want`
/// selects, from workers with a state each.
fn for_each_array<W: Send>(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    want: impl Fn(&verne_index::ClassInfo) -> bool,
    threads: usize,
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, u32, u64, ArrayRecord<'_>) + Sync,
) -> Result<Vec<W>, QueryError> {
    let view = objects.view;
    let id_size = view.layout.id_size;
    let flags: Vec<bool> = (0..u32::try_from(view.classes.len()).unwrap_or(u32::MAX))
        .map(|c| view.classes.get(c).is_some_and(|c| c.is_array && want(c)))
        .collect();
    let full = view.full.as_ref();
    objects.for_each_record(Some(&flags), threads, init, |state, rec| {
        let mine = match scope {
            CollectionScope::Heap => full.is_none_or(|f| f.is_reachable(rec.id)),
            CollectionScope::Set(s) => s.contains(rec.id),
        };
        if mine && let Some(a) = array_record(rec.bytes, id_size) {
            visit(state, rec.id, view.shallow_of(rec.id).unwrap_or(0), a);
        }
        Ok(())
    })
}

fn is_primitive(c: &verne_index::ClassInfo) -> bool {
    BasicType::PRIMITIVES
        .iter()
        .any(|&t| verne_index::primitive_array_name(t) == c.name)
}

/// One group of [`arrays_by_size`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArraySizeRow {
    /// Elements.
    pub length: u64,
    /// The shallow size of one such array (arrays of one length differ by element type).
    pub instance_bytes: u64,
    pub objects: u64,
    pub shallow_bytes: u64,
}

/// Arrays grouped by length and size (MAT's `arrays_grouped_by_size`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArraysBySize {
    #[serde(flatten)]
    pub counts: ArrayCounts,
    /// Most shallow bytes first, then shorter first.
    pub rows: Vec<ArraySizeRow>,
}

/// Arrays, object and primitive, grouped by (length, shallow size of one).
pub fn arrays_by_size(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    threads: usize,
) -> Result<ArraysBySize, QueryError> {
    let parts = for_each_array(
        objects,
        scope,
        |_| true,
        threads,
        HashMap::<(u64, u64), u64>::new,
        |m, _, shallow, a| {
            let length = match a {
                ArrayRecord::Objects { length, .. } | ArrayRecord::Primitive { length, .. } => {
                    length
                }
            };
            *m.entry((u64::from(length), shallow)).or_default() += 1;
        },
    )?;
    let mut all: HashMap<(u64, u64), u64> = HashMap::new();
    for m in parts {
        for (k, n) in m {
            *all.entry(k).or_default() += n;
        }
    }
    let mut rows: Vec<ArraySizeRow> = all
        .into_iter()
        .map(|((length, instance_bytes), objects)| ArraySizeRow {
            length,
            instance_bytes,
            objects,
            shallow_bytes: objects * instance_bytes,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.shallow_bytes
            .cmp(&a.shallow_bytes)
            .then(a.length.cmp(&b.length))
            .then(a.instance_bytes.cmp(&b.instance_bytes))
    });
    Ok(ArraysBySize {
        counts: ArrayCounts {
            arrays: rows.iter().map(|r| r.objects).sum(),
            without_data: 0,
        },
        rows,
    })
}

/// How full object arrays are (MAT's `array_fill_ratio`): non-null slots against length
/// (1 for an empty array), in `segments` buckets from 0 to 1, with the empty slots' bytes.
pub fn array_fill_ratio(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    segments: u32,
    threads: usize,
) -> Result<Ratios, QueryError> {
    let view = objects.view;
    let id_size = view.layout.id_size;
    let refs = u64::from(view.layout.ref_size);
    let parts = for_each_array(
        objects,
        scope,
        |c| !is_primitive(c),
        threads,
        || (std::collections::BTreeMap::<u64, RatioRow>::new(), 0u64),
        |(m, n), _, shallow, a| {
            if let ArrayRecord::Objects { length, data } = a {
                let f = array_facts(ArrayStats::of(u64::from(length), data, id_size));
                let fill = f.fill.unwrap_or(1.0);
                let wasted = crate::collquery::wasted(&f, refs);
                add_ratio(m, ratio_bucket(fill, 1.0, segments), shallow, Some(wasted));
                *n += 1;
            }
        },
    )?;
    let arrays: u64 = parts.iter().map(|p| p.1).sum();
    let rows = ratio_rows(parts.into_iter().map(|p| p.0).collect());
    Ok(Ratios {
        counts: crate::CollectionCounts {
            collections: arrays,
            ..crate::CollectionCounts::default()
        },
        bucketed: arrays,
        segments,
        upper_bound: 1.0,
        rows,
    })
}

/// One group of [`constant_arrays`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ConstantRow {
    /// The element type (`int`, `byte`, ...).
    pub element: &'static str,
    pub length: u64,
    /// The one value of every element.
    #[serde(serialize_with = "primitive_json")]
    pub value: Value,
    pub objects: u64,
    pub shallow_bytes: u64,
}

fn primitive_json<S: serde::Serializer>(v: &Value, s: S) -> Result<S::Ok, S::Error> {
    PrimitiveJson(*v).serialize(s)
}

/// Primitive arrays of more than one element, all equal (MAT's
/// `primitive_arrays_with_a_constant_value`, whose 1.17 version compares the elements with an
/// object id instead of the first element and so finds none).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConstantArrays {
    #[serde(flatten)]
    pub counts: ArrayCounts,
    /// Primitive arrays of more than one element (the ones looked at).
    pub candidates: u64,
    /// Groups by element type, length and value; most shallow bytes first.
    pub rows: Vec<ConstantRow>,
}

/// Key of a constant array: element type, length, the value's bytes.
type ConstKey = (BasicType, u64, u64);

/// Primitive arrays whose elements all have one value, grouped by type, length and value.
pub fn constant_arrays(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    threads: usize,
) -> Result<ConstantArrays, QueryError> {
    let id_size = objects.view.layout.id_size;
    let parts = for_each_array(
        objects,
        scope,
        is_primitive,
        threads,
        || (HashMap::<ConstKey, (u64, u64)>::new(), [0u64; 3]),
        |(m, n), _, shallow, a| {
            let ArrayRecord::Primitive {
                element,
                length,
                data,
            } = a
            else {
                return;
            };
            n[0] += 1;
            if length <= 1 {
                return;
            }
            n[1] += 1;
            let size = usize::from(element.size(id_size));
            let Some(first) = data.get(..size) else {
                n[2] += 1;
                return;
            };
            let total = size.saturating_mul(usize::try_from(length).unwrap_or(usize::MAX));
            let Some(all) = data.get(..total) else {
                n[2] += 1;
                return;
            };
            if all.chunks_exact(size).all(|c| c == first) {
                let bits = first.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
                let e = m.entry((element, u64::from(length), bits)).or_default();
                e.0 += 1;
                e.1 += shallow;
            }
        },
    )?;
    let mut counts = ArrayCounts::default();
    let mut candidates = 0;
    let mut all: HashMap<ConstKey, (u64, u64)> = HashMap::new();
    for (m, n) in parts {
        counts.arrays += n[0];
        candidates += n[1];
        counts.without_data += n[2];
        for (k, (a, b)) in m {
            let e = all.entry(k).or_default();
            e.0 += a;
            e.1 += b;
        }
    }
    // Ties broken by the value's bits too: the map's order differs from run to run.
    let mut groups: Vec<(ConstKey, (u64, u64))> = all.into_iter().collect();
    groups.sort_by(|((ta, la, va), (_, sa)), ((tb, lb, vb), (_, sb))| {
        sb.cmp(sa)
            .then(ta.name().cmp(tb.name()))
            .then(la.cmp(lb))
            .then(va.cmp(vb))
    });
    let rows: Vec<ConstantRow> = groups
        .into_iter()
        .map(
            |((ty, length, bits), (objects, shallow_bytes))| ConstantRow {
                element: ty.name(),
                length,
                value: crate::inspect::static_value(ty, bits),
                objects,
                shallow_bytes,
            },
        )
        .collect();
    Ok(ConstantArrays {
        counts,
        candidates,
        rows,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::float_cmp)]

    use verne_hprof::{BasicType, GcRootKind, Value};

    use super::{array_fill_ratio, arrays_by_size, constant_arrays};
    use crate::collquery::CollectionScope;
    use crate::objects::{DumpReader, Objects};
    use crate::sets::ObjectSet;
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn arrays_by_size_fill_and_constants() {
        let mut h = TestHeap::new();
        let o = h.object(C_OBJECT, &[]);
        let a = h.array(&[o, 0, 0, 0, 0]);
        let b = h.array(&[o, o, o, o, o]);
        let c = h.array(&[]);
        let sevens: Vec<u8> = [0u8, 0, 0, 7].repeat(4);
        let ints = h.primitive(BasicType::Int, 4, &sevens);
        let longs = h.primitive(BasicType::Long, 2, &[0xff; 16]);
        let one = h.primitive(BasicType::Int, 1, &[0, 0, 0, 7]);
        let mixed = h.primitive(BasicType::Short, 3, &[0, 1, 0, 1, 0, 2]);
        let zeros = h.primitive(BasicType::Byte, 8, &[0; 8]);
        for x in [a, b, c, ints, longs, one, mixed, zeros] {
            h.root(GcRootKind::JniGlobal, x);
        }
        // Unreachable: counted with the graph stage only.
        let lost = h.primitive(BasicType::Byte, 8, &[0; 8]);
        let built = h.build();
        let _ = lost;
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let s = arrays_by_size(&objects, CollectionScope::Heap, 2).unwrap();
        assert_eq!(s.counts.arrays, 8);
        assert!(s.rows.iter().any(|r| r.length == 5 && r.objects == 2));
        let f = array_fill_ratio(&objects, CollectionScope::Heap, 5, 2).unwrap();
        let rows: Vec<(f64, u64)> = f.rows.iter().map(|r| (r.upper, r.objects)).collect();
        // 1 of 5 is 0.2, above MAT's bound 0.19999999999999996.
        assert_eq!(rows, [(0.399_999_999_999_999_9, 1), (1.0, 2)]);
        // 4 of 5 slots empty.
        assert_eq!(
            f.rows[0].wasted_bytes,
            Some(4 * u64::from(v.layout.ref_size))
        );
        let k = constant_arrays(&objects, CollectionScope::Heap, 2).unwrap();
        assert_eq!(k.candidates, 4);
        let got: Vec<(&str, u64, Value, u64)> = k
            .rows
            .iter()
            .map(|r| (r.element, r.length, r.value, r.objects))
            .collect();
        assert!(got.contains(&("int", 4, Value::Int(7), 1)), "{got:?}");
        assert!(got.contains(&("long", 2, Value::Long(-1), 1)), "{got:?}");
        assert!(got.contains(&("byte", 8, Value::Byte(0), 1)), "{got:?}");
        assert_eq!(got.len(), 3);
        let g = built.graph_view();
        let reader = DumpReader::new(&g, &built.src);
        let objects = Objects::new(&g, &reader);
        let k = constant_arrays(&objects, CollectionScope::Heap, 1).unwrap();
        assert!(k.rows.iter().any(|r| r.element == "byte" && r.objects == 2));
        let set = ObjectSet::from_ids(v.objects, [built.id(mixed)]).unwrap();
        let k = constant_arrays(&objects, CollectionScope::Set(&set), 1).unwrap();
        assert_eq!((k.candidates, k.rows.len()), (1, 0));
    }
}

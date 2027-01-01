//! The whole-heap collection queries (Eclipse MAT's "Java Collections" category): collections
//! grouped by size, collection fill ratio and map collision ratio, over the heap or a set.
//!
//! Two passes over records, not a random read per collection:
//! 1. Over the instances of every class with a layout: the few fields each one's rules read
//!    (size, array, inner collection), kept per collection.
//! 2. Over the object arrays those fields refer to: each one's length and occupied slots.
//!
//! Then each collection's [`Facts`] by MAT's rules, split across workers, from what the passes
//! kept; the few that need more (a linked queue's counter object, a JDK 7 map's segments, a
//! list with no size field) are read one object at a time afterwards.
//!
//! Over the heap: the collections reachable from the GC roots with the full stage (as MAT,
//! which drops unreachable objects), all of them with the graph stage. Over a set: its members
//! that have a layout, and its object arrays (MAT reads any `Object[]` as a collection of its
//! non-null slots).
//!
//! Memory: 40 bytes per collection in the dump (its id, class and up to four field values),
//! 36 per object array they refer to, and the buckets.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use verne_hprof::{BasicType, Value};

use crate::colls::{ArrayStats, Facts, Heap, Miss, ReadHeap, array_facts, facts};
use crate::fields::{ArrayRecord, FieldAt, array_record, instance_data};
use crate::layouts::{CollectionKind, Layout, Layouts};
use crate::objects::{Objects, QueryError};
use crate::sets::ObjectSet;

/// Which collections a query reads.
#[derive(Debug, Clone, Copy)]
pub enum CollectionScope<'s> {
    /// Every collection (reachable ones with the full stage).
    Heap,
    /// The members of a set.
    Set(&'s ObjectSet),
}

/// Counts every collection query reports besides its rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CollectionCounts {
    /// Objects read with a layout (or, in a set, as an object array).
    pub collections: u64,
    /// Objects of a known collection class whose fields match no layout of this JDK.
    pub unknown_layout: u64,
    /// Objects MAT skips: no content (the `AbstractList` catch-alls and similar), or a view
    /// of nothing known.
    pub skipped: u64,
}

/// What the passes kept.
struct Kept {
    /// `(id, class)` of every collection with a readable layout, ascending id.
    recs: Vec<(u32, u32)>,
    /// Their field values (raw bits), parallel to `recs`.
    vals: Vec<[u64; 4]>,
    /// Object arrays the fields refer to, ascending id.
    arrays: Vec<(u32, ArrayStats)>,
    /// Ids of unknown-layout collections in the scope.
    unknown: u64,
}

fn bits(v: Value) -> u64 {
    #[allow(clippy::cast_sign_loss)] // raw bits, rebuilt by `value_of`
    match v {
        Value::Object(a) => a,
        Value::Boolean(b) => u64::from(b),
        Value::Char(c) => u64::from(c),
        Value::Byte(b) => b as u64,
        Value::Short(s) => s as u64,
        Value::Int(i) => i as u64,
        Value::Long(l) => l as u64,
        Value::Float(f) => u64::from(f.to_bits()),
        Value::Double(d) => d.to_bits(),
    }
}

fn value_of(ty: BasicType, b: u64) -> Value {
    crate::inspect::static_value(ty, b)
}

/// What the record visitors of a stopped pass return, to end the walk.
const STOPPED: verne_index::IndexError = verne_index::IndexError::Internal("stopped by the caller");

/// The two passes. The object arrays of the scope are visited in the second (as MAT, which
/// reads any `Object[]` it is given as a collection of its non-null slots); their states are
/// returned with what the passes kept. Both end early (an error) once `stop` is set.
#[allow(clippy::too_many_lines)] // the two passes
fn keep<W: Send>(
    objects: &Objects<'_, '_>,
    layouts: &Layouts,
    scope: CollectionScope<'_>,
    threads: usize,
    stop: &AtomicBool,
    init: &(impl Fn() -> W + Sync),
    visit: &(impl Fn(&mut W, u32, &Facts) + Sync),
) -> Result<(Kept, Vec<W>, u64), QueryError> {
    let view = objects.view;
    let id_size = view.layout.id_size;
    let flags = layouts.flags();
    let full = view.full.as_ref();
    let in_scope = |id: u32| match scope {
        CollectionScope::Heap => full.is_none_or(|f| f.is_reachable(id)),
        CollectionScope::Set(s) => s.contains(id),
    };
    let parts = objects.for_each_record(
        Some(&flags),
        threads,
        || (Vec::new(), Vec::new(), 0u64),
        |(recs, vals, unknown), rec| {
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED);
            }
            let Some(layout) = layouts.of(rec.class) else {
                return Ok(());
            };
            let Layout::Known { shape, .. } = layout else {
                *unknown += u64::from(in_scope(rec.id));
                return Ok(());
            };
            let Some(data) = instance_data(rec.bytes, id_size) else {
                return Ok(());
            };
            let (fields, _) = shape.fields();
            let mut v = [0u64; 4];
            for (slot, f) in v.iter_mut().zip(fields) {
                if let Some(f) = f {
                    *slot = f.value(data, id_size).map_or(0, bits);
                }
            }
            recs.push((rec.id, rec.class));
            vals.push(v);
            Ok(())
        },
    )?;
    let n: usize = parts.iter().map(|p| p.0.len()).sum();
    let mut joined: Vec<((u32, u32), [u64; 4])> = Vec::with_capacity(n);
    let mut unknown = 0;
    for (r, v, u) in parts {
        joined.extend(r.into_iter().zip(v));
        unknown += u;
    }
    crate::par::sort_unstable_by_key(&mut joined, |x| x.0.0);
    let (recs, vals): (Vec<_>, Vec<_>) = joined.into_iter().unzip();
    // The arrays to measure, and their classes.
    let mut wanted: Vec<u32> = Vec::new();
    for (&(_, class), v) in recs.iter().zip(&vals) {
        if let Some(Layout::Known { shape, .. }) = layouts.of(class) {
            let (_, is_array) = shape.fields();
            for (i, &a) in is_array.iter().enumerate() {
                if a && let Some(id) = v.get(i).and_then(|&x| view.address_index.raw_id(x)) {
                    wanted.push(id);
                }
            }
        }
    }
    crate::par::sort_unstable_by_key(&mut wanted, |&x| x);
    wanted.dedup();
    // Pass 2 reads the classes of the arrays wanted and every object array class: the
    // scope's arrays are collections too.
    let mut array_classes = vec![false; view.classes.len()];
    for (c, flag) in array_classes.iter_mut().enumerate() {
        *flag = view
            .classes
            .get(u32::try_from(c).unwrap_or(u32::MAX))
            .is_some_and(|c| c.is_array && !is_primitive_array(&c.name));
    }
    let wanted = &wanted;
    let parts = objects.for_each_record(
        Some(&array_classes),
        threads,
        || (Vec::new(), init(), 0u64),
        |(out, state, seen): &mut (Vec<(u32, ArrayStats)>, W, u64), rec| {
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED);
            }
            let want = wanted.binary_search(&rec.id).is_ok();
            let mine = in_scope(rec.id);
            if !want && !mine {
                return Ok(());
            }
            if let Some(ArrayRecord::Objects { length, data }) = array_record(rec.bytes, id_size) {
                let stats = ArrayStats::of(u64::from(length), data, id_size);
                if want {
                    out.push((rec.id, stats));
                }
                if mine {
                    *seen += 1;
                    visit(state, rec.id, &array_facts(stats));
                }
            }
            Ok(())
        },
    )?;
    let mut states = Vec::with_capacity(parts.len());
    let mut seen = 0;
    let mut arrays = Vec::new();
    for (a, w, n) in parts {
        arrays.extend(a);
        states.push(w);
        seen += n;
    }
    crate::par::sort_unstable_by_key(&mut arrays, |x| x.0);
    Ok((
        Kept {
            recs,
            vals,
            arrays,
            unknown,
        },
        states,
        seen,
    ))
}

fn is_primitive_array(name: &str) -> bool {
    BasicType::PRIMITIVES
        .iter()
        .any(|&t| verne_index::primitive_array_name(t) == name)
}

/// A [`Heap`] over what the passes kept.
struct PassHeap<'k, 'v> {
    kept: &'k Kept,
    layouts: &'k Layouts,
    view: &'k verne_index::HeapView<'v>,
}

impl PassHeap<'_, '_> {
    fn rec(&self, address: u64) -> Option<usize> {
        let id = self.view.address_index.raw_id(address)?;
        self.kept.recs.binary_search_by_key(&id, |r| r.0).ok()
    }
}

impl Heap for PassHeap<'_, '_> {
    fn layouts(&self) -> &Layouts {
        self.layouts
    }

    fn class_at(&self, address: u64) -> Option<u32> {
        self.view
            .address_index
            .raw_id(address)
            .and_then(|id| self.view.class_of(id))
    }

    fn value(&mut self, address: u64, f: FieldAt) -> Result<Option<Value>, Miss> {
        let i = self.rec(address).ok_or(Miss::NeedsRead)?;
        let (_, class) = *self.kept.recs.get(i).ok_or(Miss::NeedsRead)?;
        let Some(Layout::Known { shape, .. }) = self.layouts.of(class) else {
            return Err(Miss::NeedsRead);
        };
        let (fields, _) = shape.fields();
        let slot = fields
            .iter()
            .position(|x| *x == Some(f))
            .ok_or(Miss::NeedsRead)?;
        let raw = self
            .kept
            .vals
            .get(i)
            .and_then(|v| v.get(slot))
            .copied()
            .unwrap_or(0);
        Ok(Some(value_of(f.ty, raw)))
    }

    fn named(&mut self, _: u64, _: &'static str) -> Result<Option<Value>, Miss> {
        Err(Miss::NeedsRead)
    }

    fn array(&mut self, address: u64) -> Result<Option<ArrayStats>, Miss> {
        if address == 0 {
            return Ok(None);
        }
        let Some(id) = self.view.address_index.raw_id(address) else {
            return Ok(None);
        };
        match self.kept.arrays.binary_search_by_key(&id, |a| a.0) {
            Ok(i) => Ok(self.kept.arrays.get(i).map(|a| a.1)),
            Err(_) => Ok(None),
        }
    }

    fn elements(&mut self, _: u64) -> Result<Vec<u64>, Miss> {
        Err(Miss::NeedsRead)
    }

    fn count(&mut self, _: u64) -> Result<u64, Miss> {
        Err(Miss::NeedsRead)
    }
}

/// Collections per task of the facts step.
const CHUNK: usize = 1 << 14;

/// Calls `visit(state, id, facts)` for every collection of `scope`, from workers with a state
/// each from `init`; returns the states and the counts.
fn for_each_facts<W: Send>(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    threads: usize,
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, u32, &Facts) + Sync,
) -> Result<(Vec<W>, CollectionCounts), QueryError> {
    let layouts = Layouts::resolve(objects.view);
    let never = AtomicBool::new(false);
    for_each_facts_until(objects, &layouts, scope, threads, &never, init, visit)?
        .ok_or(QueryError::Index(STOPPED))
}

/// [`for_each_facts`] with the layouts resolved, ending soon after `stop` is set (`Ok(None)`).
#[allow(clippy::too_many_lines)] // the passes, the facts, what they left
fn for_each_facts_until<W: Send>(
    objects: &Objects<'_, '_>,
    layouts: &Layouts,
    scope: CollectionScope<'_>,
    threads: usize,
    stop: &AtomicBool,
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, u32, &Facts) + Sync,
) -> Result<Option<(Vec<W>, CollectionCounts)>, QueryError> {
    let view = objects.view;
    let stopped = || stop.load(Ordering::Relaxed);
    let (kept, array_states, arrays_seen) =
        match keep(objects, layouts, scope, threads, stop, &init, &visit) {
            Err(_) if stopped() => return Ok(None),
            r => r?,
        };
    let full = view.full.as_ref();
    let in_scope = |id: u32| match scope {
        CollectionScope::Heap => full.is_none_or(|f| f.is_reachable(id)),
        CollectionScope::Set(s) => s.contains(id),
    };
    let chunks = kept.recs.len().div_ceil(CHUNK);
    let parts = crate::par::map_tasks(chunks, |t| {
        let mut heap = PassHeap {
            kept: &kept,
            layouts,
            view,
        };
        let mut state = init();
        let (mut seen, mut skipped) = (0u64, 0u64);
        let mut later = Vec::new();
        let lo = t * CHUNK;
        let hi = (lo + CHUNK).min(kept.recs.len());
        if stopped() {
            return Ok((state, seen, skipped, later));
        }
        for &(id, class) in kept.recs.get(lo..hi).unwrap_or_default() {
            if !in_scope(id) {
                continue;
            }
            let Some(layout) = layouts.of(class) else {
                continue;
            };
            let address = view.address_of(id).unwrap_or(0);
            match facts(&mut heap, address, layout) {
                Ok(Some(f)) => {
                    seen += 1;
                    visit(&mut state, id, &f);
                }
                Ok(None) => skipped += 1,
                Err(Miss::NeedsRead) => later.push(id),
                Err(Miss::Query(e)) => return Err(e),
            }
        }
        Ok((state, seen, skipped, later))
    });
    let mut states = array_states;
    let mut counts = CollectionCounts {
        collections: arrays_seen,
        unknown_layout: kept.unknown,
        ..CollectionCounts::default()
    };
    let mut later = Vec::new();
    for p in parts {
        let (s, seen, skipped, l) = p?;
        states.push(s);
        counts.collections += seen;
        counts.skipped += skipped;
        later.extend(l);
    }
    // What the passes could not answer, and a set's plain object arrays.
    if stopped() {
        return Ok(None);
    }
    let mut state = init();
    let mut heap = ReadHeap::new(objects, layouts);
    for id in later {
        if stopped() {
            return Ok(None);
        }
        let Some(layout) = view.class_of(id).and_then(|c| layouts.of(c)).copied() else {
            continue;
        };
        let address = view.address_of(id).unwrap_or(0);
        match facts(&mut heap, address, &layout) {
            Ok(Some(f)) => {
                counts.collections += 1;
                visit(&mut state, id, &f);
            }
            Ok(None) | Err(Miss::NeedsRead) => counts.skipped += 1,
            Err(Miss::Query(e)) => return Err(e),
        }
    }
    states.push(state);
    Ok(Some((states, counts)))
}

/// One collection as [`visit_collections`] hands it over: MAT's numbers for it, as the
/// collection queries count them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CollectionRow {
    pub id: u32,
    /// Its class.
    pub class: u32,
    /// The class whose layout it is read with (itself or an ancestor; `java.lang.Object[]`
    /// for object arrays).
    pub layout: &'static str,
    pub kind: CollectionKind,
    /// Elements or entries (`None`: cannot be told): what `collections_by_size` groups by.
    pub size: Option<i64>,
    /// Slots of its backing array.
    pub capacity: Option<i64>,
    /// What `collection_fill_ratio` buckets.
    pub fill_ratio: Option<f64>,
    /// Maps only (as MAT reads them, key sets included): what `map_collision_ratio` buckets,
    /// 0 when it cannot be told (as that query counts it); `None` for other collections.
    pub collision_ratio: Option<f64>,
}

/// Calls `visit(state, row)` for every collection of `scope` (the objects the collection
/// queries count: those with a layout, and object arrays), from the workers of the passes
/// (each with a state from `init`; `threads` 0 is one per core), in no particular order.
/// Returns the states and the counts; `Ok(None)` when `stop` was set before the passes
/// ended (it is checked at every record).
///
/// Memory: what the passes keep (see the module documentation: 40 bytes per collection of
/// the dump, 36 per object array they refer to), and the visitor's states.
pub fn visit_collections<W: Send>(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    threads: usize,
    stop: &AtomicBool,
    init: impl Fn() -> W + Sync,
    visit: impl Fn(&mut W, &CollectionRow) + Sync,
) -> Result<Option<(Vec<W>, CollectionCounts)>, QueryError> {
    let view = objects.view;
    let layouts = Layouts::resolve(view);
    let layouts = &layouts;
    for_each_facts_until(objects, layouts, scope, threads, stop, init, |w, id, f| {
        let class = view.class_of(id).unwrap_or(u32::MAX);
        let (layout, kind) = match layouts.of(class) {
            Some(l) => (l.name(), l.kind()),
            None => ("java.lang.Object[]", CollectionKind::List),
        };
        visit(
            w,
            &CollectionRow {
                id,
                class,
                layout,
                kind,
                size: f.size,
                capacity: f.capacity,
                fill_ratio: f.fill,
                collision_ratio: f.map.then(|| f.collision.unwrap_or(0.0)),
            },
        );
    })
}

/// One size of [`collections_by_size`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SizeRow {
    /// Elements or entries.
    pub size: i64,
    pub objects: u64,
    pub shallow_bytes: u64,
}

/// Collections grouped by size (MAT's `collections_grouped_by_size`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollectionsBySize {
    #[serde(flatten)]
    pub counts: CollectionCounts,
    /// The empty collections (size 0).
    pub empty_objects: u64,
    pub empty_shallow_bytes: u64,
    /// One row per size, most shallow bytes first (then smaller size first).
    pub rows: Vec<SizeRow>,
}

/// Collections grouped by their number of elements or entries.
pub fn collections_by_size(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    threads: usize,
) -> Result<CollectionsBySize, QueryError> {
    let view = objects.view;
    let (states, counts) = for_each_facts(
        objects,
        scope,
        threads,
        BTreeMap::<i64, [u64; 2]>::new,
        |m, id, f| {
            if let Some(s) = f.size {
                let e = m.entry(s).or_default();
                e[0] += 1;
                e[1] += view.shallow_of(id).unwrap_or(0);
            }
        },
    )?;
    let mut all: BTreeMap<i64, [u64; 2]> = BTreeMap::new();
    for m in states {
        for (k, v) in m {
            let e = all.entry(k).or_default();
            e[0] += v[0];
            e[1] += v[1];
        }
    }
    let empty = all.get(&0).copied().unwrap_or_default();
    let mut rows: Vec<SizeRow> = all
        .into_iter()
        .map(|(size, [objects, shallow_bytes])| SizeRow {
            size,
            objects,
            shallow_bytes,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.shallow_bytes
            .cmp(&a.shallow_bytes)
            .then(a.size.cmp(&b.size))
    });
    Ok(CollectionsBySize {
        counts,
        empty_objects: empty[0],
        empty_shallow_bytes: empty[1],
        rows,
    })
}

/// The key of MAT's linear distribution for `v`: 0 for `v <= 0`, `f64::MAX` above `upper`,
/// else the smallest `upper - k * (1 / segments)` at least `v` (computed as MAT does, so the
/// keys are MAT's doubles: `0.3999999999999999`, not `0.4`).
pub fn ratio_bucket(v: f64, upper: f64, segments: u32) -> f64 {
    if v <= 0.0 {
        return 0.0;
    }
    if v > upper {
        return f64::MAX;
    }
    let step = 1.0 / f64::from(segments.max(1));
    let g = |k: f64| upper - k * step;
    // The largest k with g(k) >= v, found near its real value, then checked both ways.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let mut k = ((upper - v) / step).floor().max(0.0) as u64;
    #[allow(clippy::cast_precision_loss)]
    {
        while k > 0 && g(k as f64) < v {
            k -= 1;
        }
        while g((k + 1) as f64) >= v {
            k += 1;
        }
        g(k as f64)
    }
}

/// One bucket of a ratio query.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct RatioRow {
    /// The bucket's upper bound: ratios at most this and above the next smaller bound (0 is
    /// its own bucket; `f64::MAX` holds ratios above the distribution's upper bound).
    pub upper: f64,
    pub objects: u64,
    pub shallow_bytes: u64,
    /// Fill ratio queries only: the unused part of the capacity, in reference-sized slots
    /// (MAT's "Wasted Heap").
    pub wasted_bytes: Option<u64>,
}

/// A ratio query's result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ratios {
    #[serde(flatten)]
    pub counts: CollectionCounts,
    /// Collections bucketed (those with a ratio).
    pub bucketed: u64,
    pub segments: u32,
    /// The distribution's upper bound (MAT: 5 for the collection fill ratio, else 1).
    pub upper_bound: f64,
    /// Buckets with objects, ascending bound.
    pub rows: Vec<RatioRow>,
}

pub(crate) fn ratio_rows(states: Vec<BTreeMap<u64, RatioRow>>) -> Vec<RatioRow> {
    let mut all: BTreeMap<u64, RatioRow> = BTreeMap::new();
    for m in states {
        for (k, r) in m {
            let e = all.entry(k).or_insert(RatioRow {
                upper: r.upper,
                objects: 0,
                shallow_bytes: 0,
                wasted_bytes: r.wasted_bytes.map(|_| 0),
            });
            e.objects += r.objects;
            e.shallow_bytes += r.shallow_bytes;
            if let (Some(a), Some(b)) = (e.wasted_bytes.as_mut(), r.wasted_bytes) {
                *a += b;
            }
        }
    }
    let mut rows: Vec<RatioRow> = all.into_values().collect();
    rows.sort_by(|a, b| a.upper.total_cmp(&b.upper));
    rows
}

/// Reference size as MAT counts wasted slots: 4 with compressed references, else the
/// identifier size.
fn ref_size(objects: &Objects<'_, '_>) -> u64 {
    u64::from(objects.view.layout.ref_size)
}

pub(crate) fn add_ratio(
    m: &mut BTreeMap<u64, RatioRow>,
    key: f64,
    shallow: u64,
    wasted: Option<u64>,
) {
    let e = m.entry(key.to_bits()).or_insert(RatioRow {
        upper: key,
        objects: 0,
        shallow_bytes: 0,
        wasted_bytes: wasted.map(|_| 0),
    });
    e.objects += 1;
    e.shallow_bytes += shallow;
    if let (Some(a), Some(b)) = (e.wasted_bytes.as_mut(), wasted) {
        *a += b;
    }
}

/// MAT's wasted bytes of a collection: its capacity in references times the unused share.
pub(crate) fn wasted(f: &Facts, refs: u64) -> u64 {
    let (Some(c), Some(fill)) = (f.capacity, f.fill) else {
        return 0;
    };
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let w = ((c as f64 * refs as f64) * (1.0 - fill)) as i64;
    u64::try_from(w).unwrap_or(0)
}

/// How full collections are (MAT's `collection_fill_ratio`): size against capacity, in
/// `segments` buckets per unit up to 5 (MAT's upper bound).
pub fn collection_fill_ratio(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    segments: u32,
    threads: usize,
) -> Result<Ratios, QueryError> {
    fill_query(objects, scope, segments, 5.0, threads)
}

fn fill_query(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    segments: u32,
    upper: f64,
    threads: usize,
) -> Result<Ratios, QueryError> {
    let view = objects.view;
    let refs = ref_size(objects);
    let (states, counts) = for_each_facts(objects, scope, threads, BTreeMap::new, |m, id, f| {
        if let Some(fill) = f.fill {
            let key = ratio_bucket(fill, upper, segments);
            add_ratio(
                m,
                key,
                view.shallow_of(id).unwrap_or(0),
                Some(wasted(f, refs)),
            );
        }
    })?;
    let rows = ratio_rows(states);
    Ok(Ratios {
        counts,
        bucketed: rows.iter().map(|r| r.objects).sum(),
        segments,
        upper_bound: upper,
        rows,
    })
}

/// How many entries of maps share a bucket (MAT's `map_collision_ratio`), in `segments`
/// buckets from 0 to 1. Maps only (as MAT reads them: sets over maps included).
pub fn map_collision_ratio(
    objects: &Objects<'_, '_>,
    scope: CollectionScope<'_>,
    segments: u32,
    threads: usize,
) -> Result<Ratios, QueryError> {
    let view = objects.view;
    let (states, counts) = for_each_facts(objects, scope, threads, BTreeMap::new, |m, id, f| {
        if f.map {
            let key = ratio_bucket(f.collision.unwrap_or(0.0), 1.0, segments);
            add_ratio(m, key, view.shallow_of(id).unwrap_or(0), None);
        }
    })?;
    let rows = ratio_rows(states);
    Ok(Ratios {
        counts,
        bucketed: rows.iter().map(|r| r.objects).sum(),
        segments,
        upper_bound: 1.0,
        rows,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::float_cmp)]

    use verne_hprof::{BasicType, GcRootKind, Value};

    use super::{
        CollectionScope, collection_fill_ratio, collections_by_size, map_collision_ratio,
        ratio_bucket,
    };
    use crate::objects::{DumpReader, Objects};
    use crate::sets::ObjectSet;
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn buckets_are_mats_doubles() {
        let b = |v| ratio_bucket(v, 1.0, 5);
        assert_eq!(b(0.0), 0.0);
        assert_eq!(b(-1.0), 0.0);
        assert_eq!(b(0.000_1), 0.199_999_999_999_999_96);
        assert_eq!(b(0.2), 0.399_999_999_999_999_9);
        assert_eq!(b(0.4), 0.6);
        assert_eq!(b(0.6), 0.6);
        assert_eq!(b(0.8), 0.8);
        assert_eq!(b(1.0), 1.0);
        assert_eq!(b(1.01), f64::MAX);
        // Fill ratios go up to 5.
        let f = |v| ratio_bucket(v, 5.0, 5);
        assert_eq!(f(0.8), 1.0);
        assert_eq!(f(0.6), 0.799_999_999_999_999_8);
        assert_eq!(f(5.0), 5.0);
        assert_eq!(f(2.0), 2.0);
        assert_eq!(ratio_bucket(0.5, 1.0, 2), 0.5);
        assert_eq!(ratio_bucket(0.51, 1.0, 2), 1.0);
    }

    #[test]
    fn concurrent_maps_add_their_counter_cells() {
        let mut h = TestHeap::new();
        let node = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$Node",
            C_OBJECT,
            &[
                ("hash", BasicType::Int),
                ("key", BasicType::Object),
                ("val", BasicType::Object),
                ("next", BasicType::Object),
            ],
        );
        let chm = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap",
            C_OBJECT,
            &[
                ("baseCount", BasicType::Long),
                ("table", BasicType::Object),
                ("counterCells", BasicType::Object),
            ],
        );
        let cell = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$CounterCell",
            C_OBJECT,
            &[("value", BasicType::Long)],
        );
        let key_set = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$KeySetView",
            C_OBJECT,
            &[("map", BasicType::Object)],
        );
        let cells = |h: &mut TestHeap, values: &[i64]| {
            let c: Vec<u64> = values
                .iter()
                .map(|&v| h.typed_object(cell, &[Value::Long(v)]))
                .collect();
            let mut slots = c;
            slots.push(0);
            h.array(&slots)
        };
        // 192 entries: baseCount 184, cells 3 and 5.
        let mut slots = Vec::new();
        for _ in 0..192 {
            let k = h.object(C_OBJECT, &[]);
            slots.push(h.typed_object(
                node,
                &[
                    Value::Int(0),
                    Value::Object(k),
                    Value::Object(k),
                    Value::Object(0),
                ],
            ));
        }
        slots.resize(256, 0);
        let table = h.array(&slots);
        let adding = cells(&mut h, &[3, 5]);
        let full = h.typed_object(
            chm,
            &[
                Value::Long(184),
                Value::Object(table),
                Value::Object(adding),
            ],
        );
        let keys = h.typed_object(key_set, &[Value::Object(full)]);
        // Emptied under contention: baseCount 95, cells -40 and -55, an empty table.
        let empty_table = h.array(&[0; 64]);
        let cancelling = cells(&mut h, &[-40, -55]);
        let empty = h.typed_object(
            chm,
            &[
                Value::Long(95),
                Value::Object(empty_table),
                Value::Object(cancelling),
            ],
        );
        for r in [keys, empty] {
            h.root(GcRootKind::StickyClass, r);
        }
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let by_size = collections_by_size(&objects, CollectionScope::Heap, 2).unwrap();
        let sizes: Vec<(i64, u64)> = by_size.rows.iter().map(|r| (r.size, r.objects)).collect();
        // The full map, its key set and its table (object arrays are read as collections
        // too); the empty map and its table; the two cell arrays.
        assert_eq!(sizes, [(192, 3), (0, 2), (2, 2)]);
        assert!(!sizes.iter().any(|r| r.0 == 184 || r.0 == 95), "{sizes:?}");
        let collisions = map_collision_ratio(&objects, CollectionScope::Heap, 10, 2).unwrap();
        assert!(
            !collisions.rows.iter().any(|r| r.upper == 1.0),
            "{:?}",
            collisions.rows
        );
        for (map, size, members) in [(full, 192, 192), (keys, 192, 192), (empty, 0, 0)] {
            let c = crate::contents::collection_contents(&objects, built.id(map), 0, 1000, 0)
                .unwrap()
                .unwrap();
            assert_eq!((c.size, c.members.len()), (Some(size), members));
            // The emptied map collides nowhere (not 1.0 over its 95 missing entries).
            assert!(c.collision_ratio.is_some_and(|r| r < 1.0));
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // the heap, then each query
    fn passes_agree_with_reading_each_collection() {
        let mut h = TestHeap::new();
        let items: Vec<u64> = (0..6).map(|_| h.object(C_OBJECT, &[])).collect();
        let abs = h.typed_class("java.util.AbstractList", C_OBJECT, &[]);
        let al = h.typed_class(
            "java.util.ArrayList",
            abs,
            &[("size", BasicType::Int), ("elementData", BasicType::Object)],
        );
        let mut lists = Vec::new();
        for n in 0..6 {
            let mut slots = items[..n].to_vec();
            slots.resize(n.max(1) * 2, 0);
            let a = h.array(&slots);
            lists.push(h.typed_object(
                al,
                &[Value::Int(i32::try_from(n).unwrap()), Value::Object(a)],
            ));
        }
        let lbq_node = h.typed_class(
            "java.util.concurrent.LinkedBlockingQueue$Node",
            C_OBJECT,
            &[("item", BasicType::Object), ("next", BasicType::Object)],
        );
        let atomic = h.typed_class(
            "java.util.concurrent.atomic.AtomicInteger",
            C_OBJECT,
            &[("value", BasicType::Int)],
        );
        let lbq = h.typed_class(
            "java.util.concurrent.LinkedBlockingQueue",
            C_OBJECT,
            &[("count", BasicType::Object), ("head", BasicType::Object)],
        );
        let n2 = h.typed_object(lbq_node, &[Value::Object(items[1]), Value::Object(0)]);
        let n1 = h.typed_object(lbq_node, &[Value::Object(items[0]), Value::Object(n2)]);
        let head = h.typed_object(lbq_node, &[Value::Object(0), Value::Object(n1)]);
        let count = h.typed_object(atomic, &[Value::Int(2)]);
        let q = h.typed_object(lbq, &[Value::Object(count), Value::Object(head)]);
        // Only some are reachable.
        for &l in &lists[..4] {
            h.root(GcRootKind::JniGlobal, l);
        }
        h.root(GcRootKind::JniGlobal, q);
        let built = h.build();
        for v in [built.view(), built.graph_view()] {
            let reader = DumpReader::new(&v, &built.src);
            let objects = Objects::new(&v, &reader);
            let s = collections_by_size(&objects, CollectionScope::Heap, 3).unwrap();
            let reachable = v.full.is_some();
            // Lists and their arrays (and the queue, sized through its counter).
            let lists_read = if reachable { 4 } else { 6 };
            assert_eq!(s.counts.collections, 2 * lists_read + 1, "{s:?}");
            let sized = |size: i64| {
                s.rows
                    .iter()
                    .find(|r| r.size == size)
                    .map_or(0, |r| r.objects)
            };
            assert_eq!(sized(0), 2);
            assert_eq!(sized(2), 3);
            let f = collection_fill_ratio(&objects, CollectionScope::Heap, 5, 1).unwrap();
            // Every list and array half full but the empty ones (0 of 2).
            let half = f
                .rows
                .iter()
                .find(|r| r.upper == 0.599_999_999_999_999_6)
                .unwrap();
            assert_eq!(half.objects, 2 * (lists_read - 1));
            let c = map_collision_ratio(&objects, CollectionScope::Heap, 5, 1).unwrap();
            assert_eq!(c.bucketed, 0);
        }
        // The visitor's rows are what the queries count.
        for v in [built.view(), built.graph_view()] {
            let reader = DumpReader::new(&v, &built.src);
            let objects = Objects::new(&v, &reader);
            let never = std::sync::atomic::AtomicBool::new(false);
            let (states, counts) = super::visit_collections(
                &objects,
                CollectionScope::Heap,
                2,
                &never,
                Vec::new,
                |out: &mut Vec<super::CollectionRow>, r| out.push(*r),
            )
            .unwrap()
            .unwrap();
            let rows: Vec<super::CollectionRow> = states.concat();
            let s = collections_by_size(&objects, CollectionScope::Heap, 1).unwrap();
            assert_eq!(counts, s.counts);
            assert_eq!(rows.len() as u64, s.counts.collections);
            for r in &s.rows {
                let n = rows.iter().filter(|x| x.size == Some(r.size)).count() as u64;
                assert_eq!(n, r.objects, "size {}", r.size);
            }
            let lists = rows
                .iter()
                .filter(|r| r.layout == "java.util.ArrayList")
                .count();
            assert_eq!(lists as u64, if v.full.is_some() { 4 } else { 6 });
            assert!(rows.iter().all(|r| r.collision_ratio.is_none()));
            let stop = std::sync::atomic::AtomicBool::new(true);
            let r = super::visit_collections(
                &objects,
                CollectionScope::Heap,
                2,
                &stop,
                || (),
                |(), _| {},
            )
            .unwrap();
            assert!(r.is_none());
        }
        // A set of one list: that list alone.
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let set = ObjectSet::from_ids(v.objects, [built.id(lists[3])]).unwrap();
        let s = collections_by_size(&objects, CollectionScope::Set(&set), 1).unwrap();
        assert_eq!(s.counts.collections, 1);
        assert_eq!(s.rows[0].size, 3);
    }
}

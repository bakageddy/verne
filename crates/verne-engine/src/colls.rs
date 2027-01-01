//! What the collection queries know of one collection ([`Facts`]: size, capacity, fill ratio,
//! collision ratio), computed by Eclipse MAT's rules for each shape of [`crate::layouts`],
//! over a [`Heap`]: the objects read one at a time ([`ReadHeap`]), or what a pass over the
//! records collected (the whole-heap queries).
//!
//! MAT's rules, kept as MAT has them (including two quirks noted in `docs/mat-parity.md`):
//! - Size: the size field (MAT's `intValue`, so a `long` is cut to 32 bits); without one, the
//!   non-null slots of the array, or the elements counted. One deliberate difference: a
//!   `ConcurrentHashMap`'s size adds its counter cells to `baseCount`, as its `size()` does
//!   (MAT reads `baseCount` alone; see [`counted_size`]).
//! - Capacity: the array's length (the table of a hash map, half the table of an identity
//!   map); none for linked lists and trees.
//! - Fill ratio: size / capacity, and 1 when both are 0. Hash maps: 1 when the table is null.
//! - Collision ratio (maps): (size - occupied table slots) / size, 0 for an empty map;
//!   identity maps: `0.29 r + 0.21 r^2` with `r` the share of occupied pairs whose
//!   predecessor pair is occupied too.

use std::collections::HashMap;

use verne_hprof::{IdSize, Value};

use crate::fields::{FieldAt, nearest_field, read_id};
use crate::layouts::{Layout, Layouts, Shape, Small, Via};
use crate::objects::{Body, Objects, QueryError};

/// What is known of one collection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Facts {
    /// Elements or entries (`None`: cannot be told).
    pub(crate) size: Option<i64>,
    /// Slots of its backing array.
    pub(crate) capacity: Option<i64>,
    pub(crate) fill: Option<f64>,
    /// Maps only (`None` counts as 0 in the collision query).
    pub(crate) collision: Option<f64>,
    /// Whether MAT reads it as a map (the collision query takes only those).
    pub(crate) map: bool,
}

impl Facts {
    fn rule_a(size: Option<i64>, capacity: Option<i64>, map: bool) -> Self {
        let fill = match (size, capacity) {
            (Some(0), Some(0)) => Some(1.0),
            (Some(s), Some(c)) => Some(ratio(s, c)),
            _ => None,
        };
        Self {
            size,
            capacity,
            fill,
            collision: None,
            map,
        }
    }
}

#[allow(clippy::cast_precision_loss)] // ratios of object counts
fn ratio(a: i64, b: i64) -> f64 {
    a as f64 / b as f64
}

/// An object array's length and occupancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ArrayStats {
    pub(crate) length: u64,
    pub(crate) non_null: u64,
    /// Pairs of slots (key, value) with a non-null slot.
    pub(crate) pairs: u64,
    /// Occupied pairs whose previous pair is occupied too (the first's previous is the last).
    pub(crate) adjacent: u64,
}

impl ArrayStats {
    /// The statistics of elements `data` (identifier-sized addresses) of an array of
    /// `length` slots.
    pub(crate) fn of(length: u64, data: &[u8], id_size: IdSize) -> Self {
        let size = id_size.bytes_usize();
        let mut s = Self {
            length,
            ..Self::default()
        };
        let mut prev = false;
        let mut first = false;
        for (i, pair) in data.chunks(2 * size).enumerate() {
            let a = pair.get(..size).is_some_and(|b| read_id(b, id_size) != 0);
            let b = pair.get(size..).is_some_and(|b| read_id(b, id_size) != 0);
            s.non_null += u64::from(a) + u64::from(b);
            let used = a || b;
            if used {
                s.pairs += 1;
                if prev {
                    s.adjacent += 1;
                }
            }
            if i == 0 {
                first = used;
            }
            prev = used;
        }
        if first && prev && data.len() > 2 * size {
            s.adjacent += 1;
        }
        s
    }

    /// MAT's collision ratio of an identity map with this table.
    pub(crate) fn identity_collision(&self) -> f64 {
        if self.pairs == 0 {
            return 0.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let r = self.adjacent as f64 / self.pairs as f64;
        0.29 * r + 0.21 * r * r
    }
}

/// Why a [`Heap`] cannot answer.
#[derive(Debug)]
pub(crate) enum Miss {
    /// The answer needs objects the heap has not read (a pass heap; ask a [`ReadHeap`]).
    NeedsRead,
    Query(QueryError),
}

impl From<QueryError> for Miss {
    fn from(e: QueryError) -> Self {
        Self::Query(e)
    }
}

/// Objects as the collection rules need them.
pub(crate) trait Heap {
    fn layouts(&self) -> &Layouts;
    /// The class of the object at `address`.
    fn class_at(&self, address: u64) -> Option<u32>;
    /// The value of field `f` of the instance at `address`.
    fn value(&mut self, address: u64, f: FieldAt) -> Result<Option<Value>, Miss>;
    /// The value of the field named `name` of the instance at `address` (the nearest
    /// declaration from its class up).
    fn named(&mut self, address: u64, name: &'static str) -> Result<Option<Value>, Miss>;
    /// The object array at `address`; `None` when it is null or no object array.
    fn array(&mut self, address: u64) -> Result<Option<ArrayStats>, Miss>;
    /// The elements of the object array at `address`.
    fn elements(&mut self, address: u64) -> Result<Vec<u64>, Miss>;
    /// Members of collection `address` counted by walking them.
    fn count(&mut self, address: u64) -> Result<u64, Miss>;
}

fn int(v: Option<Value>) -> Option<i64> {
    Some(match v? {
        // MAT's `intValue`: a long is cut to 32 bits.
        #[allow(clippy::cast_possible_truncation)]
        Value::Long(x) => i64::from(x as i32),
        Value::Int(x) => i64::from(x),
        Value::Short(x) => i64::from(x),
        Value::Byte(x) => i64::from(x),
        Value::Char(x) => i64::from(x),
        _ => return None,
    })
}

fn addr(v: Option<Value>) -> u64 {
    match v {
        Some(Value::Object(a)) => a,
        _ => 0,
    }
}

fn len(s: Option<ArrayStats>) -> Option<i64> {
    s.map(|s| i64::try_from(s.length).unwrap_or(i64::MAX))
}

fn non_null(s: Option<ArrayStats>) -> Option<i64> {
    s.map(|s| i64::try_from(s.non_null).unwrap_or(i64::MAX))
}

/// A `ConcurrentHashMap`'s size as its `size()` gives it: `baseCount` plus the `value` of
/// each counter cell, at least 0. MAT reads `baseCount` alone, which is wrong once threads
/// contended on the map: cells then hold part of the count, and can be negative (a map
/// emptied under contention keeps a positive `baseCount`). The cells are read only when
/// `counterCells` is not null.
fn counted_size(
    h: &mut dyn Heap,
    address: u64,
    base: Option<i64>,
    cells: FieldAt,
) -> Result<Option<i64>, Miss> {
    let c = addr(h.value(address, cells)?);
    if c == 0 {
        return Ok(base);
    }
    let mut sum = base.unwrap_or(0);
    for cell in h.elements(c)? {
        if cell != 0 {
            sum = sum.saturating_add(long(h.named(cell, "value")?).unwrap_or(0));
        }
    }
    Ok(Some(sum.clamp(0, i64::from(i32::MAX))))
}

/// A number as a long (the cells' counts are longs).
fn long(v: Option<Value>) -> Option<i64> {
    match v? {
        Value::Long(x) => Some(x),
        other => int(Some(other)),
    }
}

/// The facts of the collection at `address` read with layout `layout`; `None` when MAT skips
/// it (no content, an unknown layout, a wrapper of nothing known).
pub(crate) fn facts(
    h: &mut dyn Heap,
    address: u64,
    layout: &Layout,
) -> Result<Option<Facts>, Miss> {
    facts_at(h, address, layout, 0)
}

#[allow(clippy::too_many_lines)] // one arm per shape
fn facts_at(
    h: &mut dyn Heap,
    address: u64,
    layout: &Layout,
    depth: u32,
) -> Result<Option<Facts>, Miss> {
    let Layout::Known { shape, .. } = layout else {
        return Ok(None);
    };
    let shape = *shape;
    Ok(Some(match shape {
        Shape::SizeArray { size, array } => {
            let a = addr(h.value(address, array)?);
            let stats = h.array(a)?;
            let size = match size {
                Some(f) => int(h.value(address, f)?).or(non_null(stats)),
                None => non_null(stats),
            };
            Facts::rule_a(size, len(stats), false)
        }
        Shape::Circular {
            first,
            last,
            array,
            size,
        } => {
            let a = addr(h.value(address, array)?);
            let stats = h.array(a)?;
            let cap = len(stats);
            let sized = match size {
                Some(f) => int(h.value(address, f)?),
                None => None,
            };
            let size = if sized.is_some() {
                sized
            } else {
                // MAT's rule, its quirk included: a tail at 0 reads as empty.
                let f = int(h.value(address, first)?);
                let l = int(h.value(address, last)?);
                match (f, l) {
                    (None, None) => non_null(stats),
                    (Some(_), None) => None,
                    (None, Some(l)) => Some(l),
                    (Some(_), Some(l)) if l <= 0 => Some(l),
                    (Some(f), Some(l)) if l >= f => Some(l - f),
                    (Some(f), Some(l)) => cap.map(|c| l - f + c),
                }
            };
            Facts::rule_a(size, cap, false)
        }
        Shape::SubList { size, .. } => {
            let s = int(h.value(address, size)?);
            Facts::rule_a(s, s, false)
        }
        Shape::Hash {
            size, table, cells, ..
        } => {
            let mut s = int(h.value(address, size)?);
            if let Some(c) = cells {
                s = counted_size(h, address, s, c)?;
            }
            let t = addr(h.value(address, table)?);
            let stats = h.array(t)?;
            hash_facts(s, stats)
        }
        Shape::Segments { segments } => {
            let segs = addr(h.value(address, segments)?);
            let (mut size, mut used) = (0i64, 0u64);
            for s in h.elements(segs)? {
                let Some(class) = h.class_at(s) else {
                    continue;
                };
                let Some(Layout::Known {
                    shape:
                        Shape::Hash {
                            size: sf, table, ..
                        },
                    ..
                }) = h.layouts().of(class).copied()
                else {
                    continue;
                };
                size += int(h.value(s, sf)?).unwrap_or(0);
                let t = addr(h.value(s, table)?);
                used += h.array(t)?.map_or(0, |x| x.non_null);
            }
            // MAT adds the segments' sizes as the capacity too.
            let mut f = Facts::rule_a(Some(size), Some(size), true);
            f.collision = Some(if size <= 0 {
                0.0
            } else {
                ratio(size - i64::try_from(used).unwrap_or(0), size)
            });
            f
        }
        Shape::Identity { size, table } => {
            let s = int(h.value(address, size)?);
            let t = addr(h.value(address, table)?);
            let stats = h.array(t)?;
            let mut f = Facts::rule_a(s, len(stats).map(|l| l / 2), true);
            f.collision = Some(stats.map_or(0.0, |x| x.identity_collision()));
            f
        }
        Shape::Linked { size, .. } => {
            let s = match size {
                Some((f, None)) => int(h.value(address, f)?),
                Some((f, Some(name))) => {
                    let inner = addr(h.value(address, f)?);
                    if inner == 0 {
                        None
                    } else {
                        int(h.named(inner, name)?)
                    }
                }
                None => None,
            };
            let s = match s {
                Some(s) => s,
                None => i64::try_from(h.count(address)?).unwrap_or(i64::MAX),
            };
            Facts {
                size: Some(s),
                capacity: None,
                fill: None,
                collision: None,
                map: false,
            }
        }
        Shape::Tree { size, .. } => Facts {
            size: int(h.value(address, size)?),
            capacity: None,
            fill: None,
            collision: None,
            map: true,
        },
        Shape::SkipList { .. } => Facts {
            size: Some(i64::try_from(h.count(address)?).unwrap_or(i64::MAX)),
            capacity: None,
            fill: None,
            collision: Some(0.0),
            map: true,
        },
        Shape::Delegate { inner, via } => {
            let a = addr(h.value(address, inner)?);
            let Some(class) = h.class_at(a) else {
                return Ok(None);
            };
            if depth > 8 {
                return Ok(None);
            }
            let inner_layout = if a != 0 {
                h.layouts().of(class).copied()
            } else {
                None
            };
            let Some(l) = inner_layout else {
                return Ok(None);
            };
            let Some(mut f) = facts_at(h, a, &l, depth + 1)? else {
                return Ok(None);
            };
            match via {
                Via::Wrapper | Via::Values => f.map = false,
                Via::WrapperMap | Via::KeySet => f.map = true,
                Via::Path => {}
                Via::TreeSet => {
                    f.fill = None;
                    f.map = true;
                }
            }
            f
        }
        Shape::SetFrom { inner, collision } => {
            let mut f = small_facts(h, address, inner)?;
            f.collision = collision;
            f.map = true;
            f
        }
        Shape::Small(s) => small_facts(h, address, s)?,
        Shape::SetN { array } => {
            let a = addr(h.value(address, array)?);
            let stats = h.array(a)?;
            Facts::rule_a(non_null(stats), len(stats), true)
        }
        Shape::EnumMap { size, values } => {
            let s = int(h.value(address, size)?);
            let v = addr(h.value(address, values)?);
            let mut f = Facts::rule_a(s, len(h.array(v)?), true);
            f.collision = Some(0.0);
            f
        }
        Shape::EnumSet { bits, universe } => {
            let b = match h.value(address, bits)? {
                Some(Value::Long(b)) => Some(i64::from(b.count_ones())),
                _ => None,
            };
            let u = addr(h.value(address, universe)?);
            let mut f = Facts::rule_a(b, len(h.array(u)?), true);
            f.collision = Some(0.0);
            f
        }
        Shape::NoContent => return Ok(None),
    }))
}

/// MAT's rules for a hash table of `size` entries over the table `stats`.
fn hash_facts(size: Option<i64>, stats: Option<ArrayStats>) -> Facts {
    let capacity = len(stats);
    let fill = match (size, capacity) {
        (Some(0), Some(0)) | (None, _) | (_, None) => 1.0,
        (Some(s), Some(c)) => ratio(s, c),
    };
    let collision = match size {
        Some(s) if s > 0 => ratio(s - non_null(stats).unwrap_or(0), s),
        _ => 0.0,
    };
    Facts {
        size,
        capacity,
        fill: Some(fill),
        collision: Some(collision),
        map: true,
    }
}

fn small_facts(h: &mut dyn Heap, address: u64, s: Small) -> Result<Facts, Miss> {
    let set = |x: u64| i64::from(x != 0);
    let fixed = |size: i64, cap: i64, fill: f64, map: bool| Facts {
        size: Some(size),
        capacity: Some(cap),
        fill: Some(fill),
        collision: map.then_some(0.0),
        map,
    };
    Ok(match s {
        Small::Empty { map } => Facts {
            size: Some(0),
            capacity: Some(0),
            fill: None,
            collision: map.then_some(0.0),
            map,
        },
        Small::Singleton(e) => {
            let e = addr(h.value(address, e)?);
            fixed(1, 1, ratio(set(e), 1), false)
        }
        Small::SingletonMap(_, v) => {
            let v = addr(h.value(address, v)?);
            fixed(1, 1, ratio(set(v), 1), true)
        }
        Small::Pair(a, b) => {
            let (a, b) = (addr(h.value(address, a)?), addr(h.value(address, b)?));
            fixed(2, 2, ratio(set(a) + set(b), 2), false)
        }
        Small::Pair12(a, b) => {
            let (a, b) = (addr(h.value(address, a)?), addr(h.value(address, b)?));
            let marker = h.layouts().empty_marker;
            let size = if b == 0 || Some(b) == marker { 1 } else { 2 };
            fixed(size, 2, ratio(set(a) + set(b), 2), false)
        }
        Small::Replicated { n, .. } => {
            let n = int(h.value(address, n)?).unwrap_or(0);
            let mut f = Facts::rule_a(Some(n), Some(n), false);
            f.fill = Some(1.0);
            f
        }
    })
}

/// The facts of an object array as MAT reads any `Object[]`: its non-null slots against its
/// length (1 when empty); not a map.
pub(crate) fn array_facts(stats: ArrayStats) -> Facts {
    let length = i64::try_from(stats.length).unwrap_or(i64::MAX);
    let nn = i64::try_from(stats.non_null).unwrap_or(i64::MAX);
    Facts {
        size: Some(nn),
        capacity: Some(length),
        fill: Some(if length == 0 { 1.0 } else { ratio(nn, length) }),
        collision: None,
        map: false,
    }
}

/// One element of a list or set, or one entry of a map, as addresses (0 for null).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Member {
    Element(u64),
    Entry { key: u64, value: u64 },
}

/// A [`Heap`] that reads objects one at a time.
pub(crate) struct ReadHeap<'o, 'v, 'a> {
    pub(crate) objects: &'o Objects<'v, 'a>,
    pub(crate) layouts: &'o Layouts,
    named: HashMap<(u32, &'static str), Option<FieldAt>>,
    buf: Vec<u8>,
    data: Vec<u8>,
}

impl<'o, 'v, 'a> ReadHeap<'o, 'v, 'a> {
    pub(crate) fn new(objects: &'o Objects<'v, 'a>, layouts: &'o Layouts) -> Self {
        Self {
            objects,
            layouts,
            named: HashMap::new(),
            buf: Vec::new(),
            data: Vec::new(),
        }
    }

    fn id_size(&self) -> IdSize {
        self.objects.view.layout.id_size
    }

    /// Reads the instance at `address` into `self.data`; false when it is none.
    fn load(&mut self, address: u64) -> Result<bool, QueryError> {
        let Some(id) = self.objects.id_at(address) else {
            return Ok(false);
        };
        if id < self.objects.view.address_index.class_count() {
            return Ok(false);
        }
        let mut buf = std::mem::take(&mut self.buf);
        let ok = match self.objects.read(id, 0, &mut buf) {
            Ok(o) => match o.body {
                Body::Instance(f) => {
                    self.data.clear();
                    self.data.extend_from_slice(f.data());
                    true
                }
                _ => false,
            },
            Err(QueryError::Undecodable(_)) => false,
            Err(e) => return Err(e),
        };
        self.buf = buf;
        Ok(ok)
    }

    /// The field named `name` of instances of `class`, nearest declaration first (cached).
    fn field_named(&mut self, class: u32, name: &'static str) -> Option<FieldAt> {
        let view = self.objects.view;
        let key = (class, name);
        *self
            .named
            .entry(key)
            .or_insert_with(|| nearest_field(view, class, name))
    }

    fn field_of(&mut self, address: u64, name: &'static str) -> Result<Option<Value>, QueryError> {
        let Some(class) = self.class_at(address) else {
            return Ok(None);
        };
        let Some(f) = self.field_named(class, name) else {
            return Ok(None);
        };
        if !self.load(address)? {
            return Ok(None);
        }
        Ok(f.value(&self.data, self.id_size()))
    }

    fn ref_of(&mut self, address: u64, name: &'static str) -> Result<u64, QueryError> {
        Ok(addr(self.field_of(address, name)?))
    }

    /// The references in the fields named `names` of the instance at `address` (0 for null
    /// and for a field it lacks), read with one load of the instance.
    fn refs_of<const N: usize>(
        &mut self,
        address: u64,
        names: [&'static str; N],
    ) -> Result<[u64; N], QueryError> {
        let mut out = [0u64; N];
        let Some(class) = self.class_at(address) else {
            return Ok(out);
        };
        let mut at = [None; N];
        for (slot, name) in at.iter_mut().zip(names) {
            *slot = self.field_named(class, name);
        }
        if at.iter().all(Option::is_none) || !self.load(address)? {
            return Ok(out);
        }
        let id_size = self.id_size();
        for (o, fa) in out.iter_mut().zip(at) {
            if let Some(fa) = fa {
                *o = addr(fa.value(&self.data, id_size));
            }
        }
        Ok(out)
    }

    /// Whether the object at `address` is a class or a plain `java.lang.Object` (where MAT's
    /// entry walk stops).
    fn is_end(&self, address: u64) -> bool {
        let view = self.objects.view;
        match self.objects.id_at(address) {
            None => true,
            Some(id) if id < view.address_index.class_count() => true,
            Some(id) => view.class_of(id) == view.classes.java_lang_object,
        }
    }

    /// Calls `f` for every member of collection `address` in storage order until it returns
    /// `false`. Maps and map views give entries, key sets keys, value views values.
    pub(crate) fn members(
        &mut self,
        address: u64,
        f: &mut dyn FnMut(Member) -> bool,
    ) -> Result<(), QueryError> {
        self.members_at(address, f, 0).map(|_| ())
    }

    #[allow(clippy::too_many_lines)] // one arm per shape
    fn members_at(
        &mut self,
        address: u64,
        f: &mut dyn FnMut(Member) -> bool,
        depth: u32,
    ) -> Result<bool, QueryError> {
        let Some(class) = self.class_at(address) else {
            return Ok(true);
        };
        let Some(Layout::Known { shape, name, .. }) = self.layouts.of(class).copied() else {
            return Ok(true);
        };
        let id_size = self.id_size();
        let get = |h: &mut Self, fa: FieldAt| -> Result<Option<Value>, QueryError> {
            if !h.load(address)? {
                return Ok(None);
            }
            Ok(fa.value(&h.data, id_size))
        };
        match shape {
            Shape::SizeArray { size, array } => {
                let a = addr(get(self, array)?);
                let n = match size {
                    Some(s) => int(get(self, s)?),
                    None => None,
                };
                for (i, e) in (0i64..).zip(self.elements_of(a)?) {
                    if n.is_some_and(|n| i >= n) {
                        break;
                    }
                    // Without a size field MAT lists the non-null slots.
                    if (n.is_some() || e != 0) && !f(Member::Element(e)) {
                        return Ok(false);
                    }
                }
            }
            Shape::SetN { array } => {
                let a = addr(get(self, array)?);
                for e in self.elements_of(a)? {
                    if e != 0 && !f(Member::Element(e)) {
                        return Ok(false);
                    }
                }
            }
            Shape::Circular { first, array, .. } => {
                let layout = self.layouts.of(class).copied();
                let size = match layout {
                    Some(l) => match facts(self, address, &l) {
                        Ok(x) => x.and_then(|x| x.size).unwrap_or(0),
                        Err(Miss::Query(e)) => return Err(e),
                        Err(Miss::NeedsRead) => 0,
                    },
                    None => 0,
                };
                let first = int(get(self, first)?).unwrap_or(0);
                let a = addr(get(self, array)?);
                let elems = self.elements_of(a)?;
                let cap = elems.len();
                for k in 0..usize::try_from(size.max(0)).unwrap_or(0) {
                    if cap == 0 {
                        break;
                    }
                    let at = (usize::try_from(first.max(0)).unwrap_or(0) + k) % cap;
                    if !f(Member::Element(elems.get(at).copied().unwrap_or(0))) {
                        return Ok(false);
                    }
                }
            }
            Shape::SubList { size, root, offset } => {
                let n = int(get(self, size)?).unwrap_or(0);
                let o = int(get(self, offset)?).unwrap_or(0);
                let r = addr(get(self, root)?);
                let data = self.ref_of(r, "elementData")?;
                let elems = self.elements_of(data)?;
                let lo = usize::try_from(o.max(0)).unwrap_or(0);
                let hi = lo.saturating_add(usize::try_from(n.max(0)).unwrap_or(0));
                for &e in elems.get(lo..hi.min(elems.len())).unwrap_or_default() {
                    if !f(Member::Element(e)) {
                        return Ok(false);
                    }
                }
            }
            Shape::Hash {
                table, key, value, ..
            } => {
                let t = addr(get(self, table)?);
                if !self.hash_chains(t, key, value, f)? {
                    return Ok(false);
                }
            }
            Shape::Segments { segments } => {
                let segs = addr(get(self, segments)?);
                for s in self.elements_of(segs)? {
                    if s != 0 && !self.members_at(s, f, depth + 1)? {
                        return Ok(false);
                    }
                }
            }
            Shape::Identity { table, .. } => {
                let t = addr(get(self, table)?);
                let elems = self.elements_of(t)?;
                for pair in elems.chunks(2) {
                    let k = pair.first().copied().unwrap_or(0);
                    let v = pair.get(1).copied().unwrap_or(0);
                    if (k != 0 || v != 0) && !f(Member::Entry { key: k, value: v }) {
                        return Ok(false);
                    }
                }
            }
            Shape::Linked { size, lead } => {
                let limit = match size {
                    Some((fa, None)) => int(get(self, fa)?),
                    Some((fa, Some(name))) => {
                        let inner = addr(get(self, fa)?);
                        int(self.field_of(inner, name)?)
                    }
                    None => None,
                }
                .and_then(|s| u64::try_from(s).ok())
                .unwrap_or(10_000_000);
                let start = addr(get(self, lead.0)?);
                let mut node = start;
                if let Some(c) = self.class_at(node) {
                    let name = self.objects.class_name(c);
                    if matches!(
                        name,
                        "java.util.LinkedList$Entry"
                            | "java.util.LinkedList$Link"
                            | "java.util.concurrent.LinkedBlockingQueue$Node"
                    ) || lead.1.is_some()
                    {
                        node = self.ref_of(node, "next")?;
                    }
                }
                let keep_nulls = name == "java.util.LinkedList";
                let mut steps = 0u64;
                while node != 0 && steps < limit {
                    steps += 1;
                    let mut item = 0;
                    for n in ["element", "data", "item"] {
                        item = self.ref_of(node, n)?;
                        if item != 0 {
                            break;
                        }
                    }
                    // A `LinkedList` holds null elements, each a member (as the array-backed
                    // lists list their null slots; MAT leaves them out). Other linked shapes
                    // skip null items: their unlinked or sentinel nodes hold null.
                    if (item != 0 || keep_nulls) && !f(Member::Element(item)) {
                        return Ok(false);
                    }
                    let next = self.ref_of(node, "next")?;
                    if next == node || next == start {
                        break;
                    }
                    node = next;
                }
            }
            Shape::Tree { root, .. } => {
                let mut stack = Vec::new();
                let mut cur = addr(get(self, root)?);
                let mut steps = u64::from(self.objects.view.objects);
                while (cur != 0 || !stack.is_empty()) && steps > 0 {
                    steps -= 1;
                    while cur != 0 && steps > 0 {
                        steps -= 1;
                        stack.push(cur);
                        cur = self.ref_of(cur, "left")?;
                    }
                    let Some(top) = stack.pop() else {
                        break;
                    };
                    let key = self.ref_of(top, "key")?;
                    let value = self.ref_of(top, "value")?;
                    if !f(Member::Entry { key, value }) {
                        return Ok(false);
                    }
                    cur = self.ref_of(top, "right")?;
                }
            }
            Shape::SkipList { head, key, value } => {
                let h = addr(get(self, head)?);
                let mut node = self.ref_of(h, "node")?;
                let mut steps = u64::from(self.objects.view.objects);
                while node != 0 && steps > 0 {
                    steps -= 1;
                    let k = self.ref_of(node, key)?;
                    let v = self.ref_of(node, value)?;
                    if k != 0 && !f(Member::Entry { key: k, value: v }) {
                        return Ok(false);
                    }
                    let next = self.ref_of(node, "next")?;
                    if next == node {
                        break;
                    }
                    node = next;
                }
            }
            Shape::Delegate { inner, via } => {
                let a = addr(get(self, inner)?);
                if a == 0 || depth > 8 {
                    return Ok(true);
                }
                // Sets over maps list the keys, value views the values.
                let set = self.layouts.of(class).map(Layout::kind)
                    == Some(crate::layouts::CollectionKind::Set);
                let keys = via == Via::KeySet || (set && matches!(via, Via::Path | Via::TreeSet));
                let mut g = |m: Member| match m {
                    Member::Entry { key, .. } if keys => f(Member::Element(key)),
                    Member::Entry { value, .. } if via == Via::Values => f(Member::Element(value)),
                    _ => f(m),
                };
                return self.members_at(a, &mut g, depth + 1);
            }
            Shape::SetFrom { inner, .. } | Shape::Small(inner) => {
                if !self.load(address)? {
                    return Ok(true);
                }
                // The members' addresses first, then the calls.
                let d = &self.data;
                let r = |fa: FieldAt| addr(fa.value(d, id_size));
                let element = |x: u64| Some(Member::Element(x));
                let (members, times): ([Option<Member>; 2], i64) = match inner {
                    Small::Empty { .. } => ([None, None], 0),
                    Small::Singleton(e) => ([element(r(e)), None], 1),
                    Small::SingletonMap(k, v) => (
                        [
                            Some(Member::Entry {
                                key: r(k),
                                value: r(v),
                            }),
                            None,
                        ],
                        1,
                    ),
                    Small::Pair(a, b) => {
                        let (x, y) = (r(a), r(b));
                        (
                            [element(x).filter(|_| x != 0), element(y).filter(|_| y != 0)],
                            1,
                        )
                    }
                    Small::Pair12(a, b) => {
                        let y = r(b);
                        let second = y != 0 && Some(y) != self.layouts.empty_marker;
                        ([element(r(a)), element(y).filter(|_| second)], 1)
                    }
                    Small::Replicated { n, element: e } => (
                        [element(r(e)), None],
                        int(n.value(d, id_size)).unwrap_or(0).max(0),
                    ),
                };
                for _ in 0..times {
                    for m in members.into_iter().flatten() {
                        if !f(m) {
                            return Ok(false);
                        }
                    }
                }
            }
            Shape::EnumMap { values, .. } => {
                let keys = self.ref_of(address, "keyUniverse")?;
                let v = addr(get(self, values)?);
                let ks = self.elements_of(keys)?;
                for (i, value) in self.elements_of(v)?.into_iter().enumerate() {
                    if value != 0 {
                        let key = ks.get(i).copied().unwrap_or(0);
                        if !f(Member::Entry { key, value }) {
                            return Ok(false);
                        }
                    }
                }
            }
            Shape::EnumSet { bits, universe } => {
                let b = match get(self, bits)? {
                    Some(Value::Long(b)) => b.cast_unsigned(),
                    _ => 0,
                };
                let u = addr(get(self, universe)?);
                for (i, e) in self.elements_of(u)?.into_iter().enumerate() {
                    if i < 64 && b >> i & 1 == 1 && !f(Member::Element(e)) {
                        return Ok(false);
                    }
                }
            }
            Shape::NoContent => {}
        }
        Ok(true)
    }

    /// Walks every chain of hash table `table`, following `next`, reading `key` and `value`
    /// (tree bins of `ConcurrentHashMap` through their `first`).
    fn hash_chains(
        &mut self,
        table: u64,
        key: &'static str,
        value: &'static str,
        f: &mut dyn FnMut(Member) -> bool,
    ) -> Result<bool, QueryError> {
        let limit = u64::from(self.objects.view.objects);
        for head in self.elements_of(table)? {
            let mut e = head;
            let mut steps = 0u64;
            while e != 0 && !self.is_end(e) && steps < limit {
                steps += 1;
                if let Some(c) = self.class_at(e)
                    && self.objects.class_name(c)
                        == "java.util.concurrent.ConcurrentHashMap$TreeBin"
                {
                    e = self.ref_of(e, "first")?;
                    continue;
                }
                let k = self.ref_of(e, key)?;
                let v = self.ref_of(e, value)?;
                if !f(Member::Entry { key: k, value: v }) {
                    return Ok(false);
                }
                let next = self.ref_of(e, "next")?;
                if next == e {
                    break;
                }
                e = next;
            }
        }
        Ok(true)
    }

    /// The elements of the object array at `address` (empty when it is none).
    fn elements_of(&mut self, address: u64) -> Result<Vec<u64>, QueryError> {
        let Some(id) = self.objects.id_at(address) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        match self.objects.for_each_element(id, 0, |_, a| {
            out.push(a);
            true
        }) {
            Ok(()) | Err(QueryError::Undecodable(_)) => Ok(out),
            Err(e) => Err(e),
        }
    }
}

impl Heap for ReadHeap<'_, '_, '_> {
    fn layouts(&self) -> &Layouts {
        self.layouts
    }

    fn class_at(&self, address: u64) -> Option<u32> {
        self.objects
            .id_at(address)
            .and_then(|id| self.objects.view.class_of(id))
    }

    fn value(&mut self, address: u64, f: FieldAt) -> Result<Option<Value>, Miss> {
        if !self.load(address)? {
            return Ok(None);
        }
        Ok(f.value(&self.data, self.id_size()))
    }

    fn named(&mut self, address: u64, name: &'static str) -> Result<Option<Value>, Miss> {
        Ok(self.field_of(address, name)?)
    }

    fn array(&mut self, address: u64) -> Result<Option<ArrayStats>, Miss> {
        let Some(id) = self.objects.id_at(address) else {
            return Ok(None);
        };
        let mut buf = std::mem::take(&mut self.buf);
        let out = match self.objects.read(id, u64::MAX, &mut buf) {
            Ok(o) => match o.body {
                Body::ObjectArray { length, elements } => {
                    Some(ArrayStats::of(length, elements.as_bytes(), self.id_size()))
                }
                _ => None,
            },
            Err(QueryError::Undecodable(_)) => None,
            Err(e) => {
                self.buf = buf;
                return Err(e.into());
            }
        };
        self.buf = buf;
        Ok(out)
    }

    fn elements(&mut self, address: u64) -> Result<Vec<u64>, Miss> {
        Ok(self.elements_of(address)?)
    }

    fn count(&mut self, address: u64) -> Result<u64, Miss> {
        let mut n = 0u64;
        self.members(address, &mut |_| {
            n += 1;
            true
        })?;
        Ok(n)
    }
}

/// Elements read at a time by a [`Slots`].
const PIECE: usize = 1024;

/// An object array read from any index on, a piece of [`PIECE`] elements at a time (never the
/// whole array to get a few of them). A clone keeps the array and drops the piece read, so
/// the positions a [`Walk`] remembers hold no elements.
#[derive(Debug)]
pub(crate) struct Slots {
    /// The array (`None`: null or no object array, read as empty).
    id: Option<u32>,
    len: u64,
    piece: Vec<u64>,
    piece_at: u64,
}

impl Clone for Slots {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            len: self.len,
            piece: Vec::new(),
            piece_at: 0,
        }
    }
}

impl Slots {
    fn none() -> Self {
        Self {
            id: None,
            len: 0,
            piece: Vec::new(),
            piece_at: 0,
        }
    }

    /// The object array at `address` (its header only is read).
    fn new(h: &mut ReadHeap<'_, '_, '_>, address: u64) -> Result<Self, QueryError> {
        let Some(id) = h.objects.id_at(address) else {
            return Ok(Self::none());
        };
        let mut buf = std::mem::take(&mut h.buf);
        let length = match h.objects.read(id, 0, &mut buf) {
            Ok(o) => match o.body {
                Body::ObjectArray { length, .. } => Some(length),
                _ => None,
            },
            Err(QueryError::Undecodable(_)) => None,
            Err(e) => {
                h.buf = buf;
                return Err(e);
            }
        };
        h.buf = buf;
        Ok(match length {
            Some(len) => Self {
                id: Some(id),
                len,
                piece: Vec::new(),
                piece_at: 0,
            },
            None => Self::none(),
        })
    }

    /// Element `i`; `None` past the end (or past what can be decoded).
    fn get(&mut self, objects: &Objects<'_, '_>, i: u64) -> Result<Option<u64>, QueryError> {
        let Some(id) = self.id else {
            return Ok(None);
        };
        if i >= self.len {
            return Ok(None);
        }
        if let Some(k) = i.checked_sub(self.piece_at)
            && let Some(&e) = usize::try_from(k).ok().and_then(|k| self.piece.get(k))
        {
            return Ok(Some(e));
        }
        self.piece.clear();
        self.piece_at = i;
        let piece = &mut self.piece;
        match objects.for_each_element(id, i, |_, a| {
            piece.push(a);
            piece.len() < PIECE
        }) {
            Ok(()) | Err(QueryError::Undecodable(_)) => {}
            Err(e) => return Err(e),
        }
        if self.piece.is_empty() {
            // Nothing decodes from here: the end.
            self.len = i;
            return Ok(None);
        }
        Ok(self.piece.first().copied())
    }

    fn heap_bytes(&self) -> usize {
        self.piece.capacity() * std::mem::size_of::<u64>()
    }
}

/// A position in the walk over one collection's members, in the order
/// [`ReadHeap::members`] gives them, from which the walk goes on one member at a time
/// ([`Walk::next`]). A clone is a checkpoint: it holds the position only (indexes, the
/// node reached, the in-order stack of a tree), no elements read.
#[derive(Debug, Clone)]
pub(crate) enum Walk {
    /// No (more) members.
    Empty,
    /// Slots `i..end` of an array, null ones included when `nulls` (array lists, sets over an
    /// array, object arrays, sublists).
    Slots {
        a: Slots,
        i: u64,
        end: u64,
        nulls: bool,
    },
    /// `size` slots of a ring from `first` (`ArrayDeque`): the `k`th is `(first + k) % len`.
    Ring {
        a: Slots,
        first: u64,
        k: u64,
        size: u64,
    },
    /// Key and value pairs of slots; `j` is the next pair (`IdentityHashMap`).
    Pairs { a: Slots, j: u64 },
    /// Entry chains of a hash table: `b` is the next bucket, `node` the next node of the chain
    /// of bucket `b - 1` (0: the chain is done), `steps` the nodes taken in that chain.
    Chains {
        a: Slots,
        b: u64,
        node: u64,
        steps: u64,
        limit: u64,
        key: &'static str,
        value: &'static str,
    },
    /// Segments of an old `ConcurrentHashMap`: `s` is the next segment, `inner` the walk in
    /// segment `s - 1`.
    Segments {
        a: Slots,
        s: u64,
        inner: Option<Box<Walk>>,
        depth: u32,
    },
    /// A linked list: the next node and the nodes taken.
    Linked {
        node: u64,
        steps: u64,
        limit: u64,
        start: u64,
        keep_nulls: bool,
    },
    /// An in-order walk of a tree: the nodes whose left side is done, and the next subtree.
    Tree {
        stack: Vec<u64>,
        cur: u64,
        steps: u64,
    },
    /// A skip list's base level: the next node.
    Skip {
        node: u64,
        steps: u64,
        key: &'static str,
        value: &'static str,
    },
    /// The collection at `at` another refers to, its entries mapped to their keys (`keys`) or
    /// values (`values`).
    Map {
        at: u64,
        inner: Box<Walk>,
        keys: bool,
        values: bool,
    },
    /// Up to two members repeated: member `t % n` is next, of `total`.
    Fixed {
        members: [Member; 2],
        n: u8,
        t: u64,
        total: u64,
    },
    /// An `EnumMap`'s values with their keys; `i` is the next slot.
    EnumMap { keys: Slots, values: Slots, i: u64 },
    /// A `RegularEnumSet`'s constants whose bit is set; `i` is the next constant.
    EnumSet { a: Slots, bits: u64, i: u64 },
}

impl Walk {
    /// The walk over the non-null elements of the object array at `address`.
    pub(crate) fn array(h: &mut ReadHeap<'_, '_, '_>, address: u64) -> Result<Self, QueryError> {
        let a = Slots::new(h, address)?;
        Ok(Self::Slots {
            end: a.len,
            a,
            i: 0,
            nulls: false,
        })
    }

    /// The walk over the members of collection `address` from the first, as
    /// [`ReadHeap::members`] has them (`depth`: collections it is read through).
    #[allow(clippy::too_many_lines)] // one arm per shape
    pub(crate) fn start(
        h: &mut ReadHeap<'_, '_, '_>,
        address: u64,
        depth: u32,
    ) -> Result<Self, QueryError> {
        let Some(class) = h.class_at(address) else {
            return Ok(Self::Empty);
        };
        let Some(l @ Layout::Known { shape, name, kind }) = h.layouts.of(class).copied() else {
            return Ok(Self::Empty);
        };
        let id_size = h.id_size();
        let get =
            |h: &mut ReadHeap<'_, '_, '_>, fa: FieldAt| -> Result<Option<Value>, QueryError> {
                if !h.load(address)? {
                    return Ok(None);
                }
                Ok(fa.value(&h.data, id_size))
            };
        let objects = u64::from(h.objects.view.objects);
        Ok(match shape {
            Shape::SizeArray { size, array } => {
                let at = addr(get(h, array)?);
                let n = match size {
                    Some(s) => int(get(h, s)?),
                    None => None,
                };
                let a = Slots::new(h, at)?;
                match n {
                    Some(n) => Self::Slots {
                        end: u64::try_from(n).unwrap_or(0).min(a.len),
                        a,
                        i: 0,
                        nulls: true,
                    },
                    None => Self::array(h, at)?,
                }
            }
            Shape::SetN { array } => {
                let at = addr(get(h, array)?);
                Self::array(h, at)?
            }
            Shape::Circular { first, array, .. } => {
                let size = match facts(h, address, &l) {
                    Ok(x) => x.and_then(|x| x.size).unwrap_or(0),
                    Err(Miss::Query(e)) => return Err(e),
                    Err(Miss::NeedsRead) => 0,
                };
                let first = int(get(h, first)?).unwrap_or(0);
                let at = addr(get(h, array)?);
                Self::Ring {
                    a: Slots::new(h, at)?,
                    first: u64::try_from(first.max(0)).unwrap_or(0),
                    k: 0,
                    size: u64::try_from(size.max(0)).unwrap_or(0),
                }
            }
            Shape::SubList { size, root, offset } => {
                let n = int(get(h, size)?).unwrap_or(0);
                let o = int(get(h, offset)?).unwrap_or(0);
                let r = addr(get(h, root)?);
                let data = h.ref_of(r, "elementData")?;
                let a = Slots::new(h, data)?;
                let lo = u64::try_from(o.max(0)).unwrap_or(0);
                let hi = lo.saturating_add(u64::try_from(n.max(0)).unwrap_or(0));
                Self::Slots {
                    end: hi.min(a.len),
                    a,
                    i: lo,
                    nulls: true,
                }
            }
            Shape::Hash {
                table, key, value, ..
            } => {
                let t = addr(get(h, table)?);
                Self::Chains {
                    a: Slots::new(h, t)?,
                    b: 0,
                    node: 0,
                    steps: 0,
                    limit: objects,
                    key,
                    value,
                }
            }
            Shape::Segments { segments } => {
                let segs = addr(get(h, segments)?);
                Self::Segments {
                    a: Slots::new(h, segs)?,
                    s: 0,
                    inner: None,
                    depth,
                }
            }
            Shape::Identity { table, .. } => {
                let t = addr(get(h, table)?);
                Self::Pairs {
                    a: Slots::new(h, t)?,
                    j: 0,
                }
            }
            Shape::Linked { size, lead } => {
                let limit = match size {
                    Some((fa, None)) => int(get(h, fa)?),
                    Some((fa, Some(n))) => {
                        let inner = addr(get(h, fa)?);
                        int(h.field_of(inner, n)?)
                    }
                    None => None,
                }
                .and_then(|s| u64::try_from(s).ok())
                .unwrap_or(10_000_000);
                let start = addr(get(h, lead.0)?);
                let mut node = start;
                if let Some(c) = h.class_at(node) {
                    let n = h.objects.class_name(c);
                    if matches!(
                        n,
                        "java.util.LinkedList$Entry"
                            | "java.util.LinkedList$Link"
                            | "java.util.concurrent.LinkedBlockingQueue$Node"
                    ) || lead.1.is_some()
                    {
                        node = h.ref_of(node, "next")?;
                    }
                }
                Self::Linked {
                    node,
                    steps: 0,
                    limit,
                    start,
                    keep_nulls: name == "java.util.LinkedList",
                }
            }
            Shape::Tree { root, .. } => Self::Tree {
                stack: Vec::new(),
                cur: addr(get(h, root)?),
                steps: objects,
            },
            Shape::SkipList { head, key, value } => {
                let hd = addr(get(h, head)?);
                Self::Skip {
                    node: h.ref_of(hd, "node")?,
                    steps: objects,
                    key,
                    value,
                }
            }
            Shape::Delegate { inner, via } => {
                let a = addr(get(h, inner)?);
                if a == 0 || depth > 8 {
                    return Ok(Self::Empty);
                }
                let set = kind == crate::layouts::CollectionKind::Set;
                Self::Map {
                    at: a,
                    inner: Box::new(Self::start(h, a, depth + 1)?),
                    keys: via == Via::KeySet || (set && matches!(via, Via::Path | Via::TreeSet)),
                    values: via == Via::Values,
                }
            }
            Shape::SetFrom { inner, .. } | Shape::Small(inner) => {
                if !h.load(address)? {
                    return Ok(Self::Empty);
                }
                let d = &h.data;
                let r = |fa: FieldAt| addr(fa.value(d, id_size));
                let element = |x: u64| Some(Member::Element(x));
                let (members, times): ([Option<Member>; 2], i64) = match inner {
                    Small::Empty { .. } => ([None, None], 0),
                    Small::Singleton(e) => ([element(r(e)), None], 1),
                    Small::SingletonMap(k, v) => (
                        [
                            Some(Member::Entry {
                                key: r(k),
                                value: r(v),
                            }),
                            None,
                        ],
                        1,
                    ),
                    Small::Pair(a, b) => {
                        let (x, y) = (r(a), r(b));
                        (
                            [element(x).filter(|_| x != 0), element(y).filter(|_| y != 0)],
                            1,
                        )
                    }
                    Small::Pair12(a, b) => {
                        let y = r(b);
                        let second = y != 0 && Some(y) != h.layouts.empty_marker;
                        ([element(r(a)), element(y).filter(|_| second)], 1)
                    }
                    Small::Replicated { n, element: e } => (
                        [element(r(e)), None],
                        int(n.value(d, id_size)).unwrap_or(0).max(0),
                    ),
                };
                let mut packed = [Member::Element(0); 2];
                let mut n = 0u8;
                for m in members.into_iter().flatten() {
                    if let Some(slot) = packed.get_mut(usize::from(n)) {
                        *slot = m;
                        n += 1;
                    }
                }
                Self::Fixed {
                    members: packed,
                    n,
                    t: 0,
                    total: u64::try_from(times)
                        .unwrap_or(0)
                        .saturating_mul(u64::from(n)),
                }
            }
            Shape::EnumMap { values, .. } => {
                let keys = h.ref_of(address, "keyUniverse")?;
                let v = addr(get(h, values)?);
                Self::EnumMap {
                    keys: Slots::new(h, keys)?,
                    values: Slots::new(h, v)?,
                    i: 0,
                }
            }
            Shape::EnumSet { bits, universe } => {
                let b = match get(h, bits)? {
                    Some(Value::Long(b)) => b.cast_unsigned(),
                    _ => 0,
                };
                let u = addr(get(h, universe)?);
                Self::EnumSet {
                    a: Slots::new(h, u)?,
                    bits: b,
                    i: 0,
                }
            }
            Shape::NoContent => Self::Empty,
        })
    }

    /// The next member, or `None` at the end.
    #[allow(clippy::too_many_lines)] // one arm per shape
    pub(crate) fn next(
        &mut self,
        h: &mut ReadHeap<'_, '_, '_>,
    ) -> Result<Option<Member>, QueryError> {
        let objects = h.objects;
        match self {
            Self::Empty => {}
            Self::Slots { a, i, end, nulls } => {
                while *i < *end {
                    let Some(e) = a.get(objects, *i)? else {
                        *i = *end;
                        break;
                    };
                    *i += 1;
                    if *nulls || e != 0 {
                        return Ok(Some(Member::Element(e)));
                    }
                }
            }
            Self::Ring { a, first, k, size } => {
                if *k < *size && a.len > 0 {
                    let at = first.wrapping_add(*k) % a.len;
                    *k += 1;
                    return Ok(Some(Member::Element(a.get(objects, at)?.unwrap_or(0))));
                }
            }
            Self::Pairs { a, j } => {
                while let Some(k) = a.get(objects, j.saturating_mul(2))? {
                    let v = a.get(objects, j.saturating_mul(2) + 1)?.unwrap_or(0);
                    *j += 1;
                    if k != 0 || v != 0 {
                        return Ok(Some(Member::Entry { key: k, value: v }));
                    }
                }
            }
            Self::Chains {
                a,
                b,
                node,
                steps,
                limit,
                key,
                value,
            } => loop {
                if *node == 0 {
                    let Some(head) = a.get(objects, *b)? else {
                        break;
                    };
                    *b += 1;
                    *node = head;
                    *steps = 0;
                    continue;
                }
                let e = *node;
                if h.is_end(e) || *steps >= *limit {
                    *node = 0;
                    continue;
                }
                *steps += 1;
                if let Some(c) = h.class_at(e)
                    && h.objects.class_name(c) == "java.util.concurrent.ConcurrentHashMap$TreeBin"
                {
                    *node = h.ref_of(e, "first")?;
                    continue;
                }
                let [k, v, next] = h.refs_of(e, [*key, *value, "next"])?;
                *node = if next == e { 0 } else { next };
                return Ok(Some(Member::Entry { key: k, value: v }));
            },
            Self::Segments { a, s, inner, depth } => loop {
                if let Some(w) = inner {
                    if let Some(m) = w.next(h)? {
                        return Ok(Some(m));
                    }
                    *inner = None;
                }
                let Some(seg) = a.get(objects, *s)? else {
                    break;
                };
                *s += 1;
                if seg != 0 {
                    *inner = Some(Box::new(Self::start(h, seg, *depth + 1)?));
                }
            },
            Self::Linked {
                node,
                steps,
                limit,
                start,
                keep_nulls,
            } => {
                while *node != 0 && *steps < *limit {
                    *steps += 1;
                    let cur = *node;
                    let [element, data, item, next] =
                        h.refs_of(cur, ["element", "data", "item", "next"])?;
                    let item = [element, data, item]
                        .into_iter()
                        .find(|&x| x != 0)
                        .unwrap_or(0);
                    *node = if next == cur || next == *start {
                        0
                    } else {
                        next
                    };
                    if item != 0 || *keep_nulls {
                        return Ok(Some(Member::Element(item)));
                    }
                }
            }
            Self::Tree { stack, cur, steps } => {
                if (*cur != 0 || !stack.is_empty()) && *steps > 0 {
                    *steps -= 1;
                    while *cur != 0 && *steps > 0 {
                        *steps -= 1;
                        stack.push(*cur);
                        *cur = h.ref_of(*cur, "left")?;
                    }
                    if let Some(top) = stack.pop() {
                        let [k, v, right] = h.refs_of(top, ["key", "value", "right"])?;
                        *cur = right;
                        return Ok(Some(Member::Entry { key: k, value: v }));
                    }
                    // A walk out of steps with an empty stack ends.
                    *cur = 0;
                }
            }
            Self::Skip {
                node,
                steps,
                key,
                value,
            } => {
                while *node != 0 && *steps > 0 {
                    *steps -= 1;
                    let cur = *node;
                    let [k, v, next] = h.refs_of(cur, [*key, *value, "next"])?;
                    *node = if next == cur { 0 } else { next };
                    if k != 0 {
                        return Ok(Some(Member::Entry { key: k, value: v }));
                    }
                }
            }
            Self::Map {
                inner,
                keys,
                values,
                ..
            } => {
                return Ok(inner.next(h)?.map(|m| match m {
                    Member::Entry { key, .. } if *keys => Member::Element(key),
                    Member::Entry { value, .. } if *values => Member::Element(value),
                    _ => m,
                }));
            }
            Self::Fixed {
                members,
                n,
                t,
                total,
            } => {
                if *t < *total {
                    let m = members
                        .get(usize::try_from(*t % u64::from(*n)).unwrap_or(0))
                        .copied();
                    *t += 1;
                    return Ok(m);
                }
            }
            Self::EnumMap { keys, values, i } => {
                while let Some(value) = values.get(objects, *i)? {
                    let at = *i;
                    *i += 1;
                    if value != 0 {
                        let key = keys.get(objects, at)?.unwrap_or(0);
                        return Ok(Some(Member::Entry { key, value }));
                    }
                }
            }
            Self::EnumSet { a, bits, i } => {
                while *i < 64 {
                    let Some(e) = a.get(objects, *i)? else {
                        break;
                    };
                    let at = *i;
                    *i += 1;
                    if *bits >> at & 1 == 1 {
                        return Ok(Some(Member::Element(e)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Whether the walk reads collection `address` through this one (this one's inner
    /// collections, following the collections it reads another through).
    pub(crate) fn reads(&self, address: u64) -> bool {
        match self {
            Self::Map { at, inner, .. } => *at == address || inner.reads(address),
            _ => false,
        }
    }

    /// Bytes this position holds beyond its own size.
    pub(crate) fn heap_bytes(&self) -> usize {
        let boxed = |w: &Self| std::mem::size_of::<Self>() + w.heap_bytes();
        match self {
            Self::Slots { a, .. }
            | Self::Ring { a, .. }
            | Self::Pairs { a, .. }
            | Self::Chains { a, .. }
            | Self::EnumSet { a, .. } => a.heap_bytes(),
            Self::Segments { a, inner, .. } => a.heap_bytes() + inner.as_deref().map_or(0, boxed),
            Self::Tree { stack, .. } => stack.capacity() * std::mem::size_of::<u64>(),
            Self::Map { inner, .. } => boxed(inner),
            Self::EnumMap { keys, values, .. } => keys.heap_bytes() + values.heap_bytes(),
            Self::Empty | Self::Linked { .. } | Self::Skip { .. } | Self::Fixed { .. } => 0,
        }
    }
}

/// A [`Heap`] that counts the members of some collections another way: `count` answers
/// `Some(n)` for the ones it counts (the rest are counted by walking them, as a
/// [`ReadHeap`] does).
pub(crate) struct Counting<'h, 'o, 'v, 'a> {
    pub(crate) heap: &'h mut ReadHeap<'o, 'v, 'a>,
    pub(crate) count: &'h mut CountWith<'h, 'o, 'v, 'a>,
}

/// How a [`Counting`] heap counts: `Some(members)` of the collection at an address, or
/// `None` to walk it.
pub(crate) type CountWith<'c, 'o, 'v, 'a> =
    dyn FnMut(&mut ReadHeap<'o, 'v, 'a>, u64) -> Result<Option<u64>, QueryError> + 'c;

impl Heap for Counting<'_, '_, '_, '_> {
    fn layouts(&self) -> &Layouts {
        self.heap.layouts
    }

    fn class_at(&self, address: u64) -> Option<u32> {
        self.heap.class_at(address)
    }

    fn value(&mut self, address: u64, f: FieldAt) -> Result<Option<Value>, Miss> {
        self.heap.value(address, f)
    }

    fn named(&mut self, address: u64, name: &'static str) -> Result<Option<Value>, Miss> {
        self.heap.named(address, name)
    }

    fn array(&mut self, address: u64) -> Result<Option<ArrayStats>, Miss> {
        self.heap.array(address)
    }

    fn elements(&mut self, address: u64) -> Result<Vec<u64>, Miss> {
        self.heap.elements(address)
    }

    fn count(&mut self, address: u64) -> Result<u64, Miss> {
        match (self.count)(self.heap, address)? {
            Some(n) => Ok(n),
            None => self.heap.count(address),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::float_cmp)]

    use verne_hprof::{BasicType, Value};

    use super::{Facts, Member, ReadHeap, facts};
    use crate::layouts::{Layout, Layouts};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, TestHeap};

    const I: BasicType = BasicType::Int;
    const O: BasicType = BasicType::Object;

    fn obj(a: u64) -> Value {
        Value::Object(a)
    }

    /// Facts and members of the collection at each address, read one object at a time.
    fn read(h: &TestHeap, at: &[u64]) -> Vec<(Option<Layout>, Option<Facts>, Vec<Member>)> {
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let layouts = Layouts::resolve(&v);
        let mut heap = ReadHeap::new(&objects, &layouts);
        at.iter()
            .map(|&a| {
                let class = v.class_of(built.id(a)).unwrap();
                let layout = layouts.of(class).copied();
                let f = layout.and_then(|l| facts(&mut heap, a, &l).ok().flatten());
                let mut m = Vec::new();
                heap.members(a, &mut |x| {
                    m.push(x);
                    true
                })
                .unwrap();
                (layout, f, m)
            })
            .collect()
    }

    fn elements(m: &[Member]) -> Vec<u64> {
        m.iter()
            .map(|x| match x {
                Member::Element(e) => *e,
                Member::Entry { key, .. } => *key,
            })
            .collect()
    }

    #[test]
    fn lists_arrays_and_deques() {
        let mut h = TestHeap::new();
        let items: Vec<u64> = (0..4).map(|_| h.object(C_OBJECT, &[])).collect();
        let abs = h.typed_class("java.util.AbstractList", C_OBJECT, &[]);
        let al = h.typed_class(
            "java.util.ArrayList",
            abs,
            &[("size", I), ("elementData", O)],
        );
        let back = h.array(&[items[0], items[1], 0, 0, 0]);
        let list = h.typed_object(al, &[Value::Int(2), obj(back)]);
        // A missing backing array: a size but no capacity.
        let bare = h.typed_object(al, &[Value::Int(3), obj(0)]);
        // A subclass takes the layout.
        let sub = h.typed_class("com.example.MyArrayList", al, &[]);
        let none = h.array(&[]);
        let mine = h.typed_object(sub, &[Value::Int(0), obj(none)]);
        // Arrays.asList: no size field, the non-null slots.
        let asl = h.typed_class("java.util.Arrays$ArrayList", abs, &[("a", O)]);
        let a3 = h.array(&[items[0], 0, items[2]]);
        let as_list = h.typed_object(asl, &[obj(a3)]);
        // ArrayDeque: head 6, tail 2 of 8 slots: 4 elements, wrapping.
        let dq = h.typed_class(
            "java.util.ArrayDeque",
            C_OBJECT,
            &[("elements", O), ("head", I), ("tail", I)],
        );
        let ring = h.array(&[items[2], items[3], 0, 0, 0, 0, items[0], items[1]]);
        let deque = h.typed_object(dq, &[obj(ring), Value::Int(6), Value::Int(2)]);
        // MAT's quirk: tail 0 with head > 0 reads as empty.
        let ring2 = h.array(&[0, 0, 0, 0, 0, 0, items[0], items[1]]);
        let deque0 = h.typed_object(dq, &[obj(ring2), Value::Int(6), Value::Int(0)]);
        // An ArrayList of another JDK's fields: a known class, an unknown layout.
        let r = read(&h, &[list, bare, mine, as_list, deque, deque0]);
        let f = |i: usize| r[i].1.unwrap();
        assert_eq!(
            (f(0).size, f(0).capacity, f(0).fill),
            (Some(2), Some(5), Some(0.4))
        );
        assert_eq!(elements(&r[0].2), [items[0], items[1]]);
        assert_eq!((f(1).size, f(1).capacity, f(1).fill), (Some(3), None, None));
        assert_eq!(r[1].2, []);
        assert_eq!(r[2].0.unwrap().name(), "java.util.ArrayList");
        assert_eq!((f(2).size, f(2).fill), (Some(0), Some(1.0)));
        assert_eq!((f(3).size, f(3).capacity), (Some(2), Some(3)));
        assert_eq!(elements(&r[3].2), [items[0], items[2]]);
        assert_eq!((f(4).size, f(4).capacity), (Some(4), Some(8)));
        assert_eq!(elements(&r[4].2), [items[0], items[1], items[2], items[3]]);
        assert_eq!(f(5).size, Some(0));
        assert!(!f(0).map);
    }

    #[test]
    fn unknown_layouts_and_catch_alls() {
        let mut h = TestHeap::new();
        let abs = h.typed_class("java.util.AbstractList", C_OBJECT, &[]);
        let al = h.typed_class("java.util.ArrayList", abs, &[("count", I), ("data", O)]);
        let odd = h.typed_object(al, &[Value::Int(1), obj(0)]);
        let own = h.typed_class("com.example.Own", abs, &[]);
        let own_list = h.typed_object(own, &[]);
        let empty = h.typed_class("java.util.Collections$EmptyList", abs, &[]);
        let e = h.typed_object(empty, &[]);
        let r = read(&h, &[odd, own_list, e]);
        assert!(matches!(
            r[0].0,
            Some(Layout::Unknown {
                name: "java.util.ArrayList",
                ..
            })
        ));
        assert!(r[0].1.is_none());
        assert!(matches!(
            r[1].0,
            Some(Layout::Known {
                name: "java.util.AbstractList",
                ..
            })
        ));
        assert!(r[1].1.is_none());
        let f = r[2].1.unwrap();
        assert_eq!((f.size, f.capacity, f.fill), (Some(0), Some(0), None));
    }

    #[test]
    fn hash_maps_tree_bins_and_views() {
        let mut h = TestHeap::new();
        let keys: Vec<u64> = (0..5).map(|_| h.object(C_OBJECT, &[])).collect();
        let node = h.typed_class(
            "java.util.HashMap$Node",
            C_OBJECT,
            &[("hash", I), ("key", O), ("value", O), ("next", O)],
        );
        let lhm_entry = h.typed_class(
            "java.util.LinkedHashMap$Entry",
            node,
            &[("before", O), ("after", O)],
        );
        let tree = h.typed_class(
            "java.util.HashMap$TreeNode",
            lhm_entry,
            &[
                ("parent", O),
                ("left", O),
                ("right", O),
                ("prev", O),
                ("red", BasicType::Boolean),
            ],
        );
        let nodes = h.typed_class("java.util.HashMap$Node[]", C_OBJECT, &[]);
        let am = h.typed_class("java.util.AbstractMap", C_OBJECT, &[]);
        let hm = h.typed_class("java.util.HashMap", am, &[("table", O), ("size", I)]);
        // A tree bin of 3 (its nodes also chained by `next`) and a plain node.
        let t_fields = |k: u64, next: u64| {
            [
                obj(0),
                obj(0),
                obj(0),
                obj(0),
                Value::Boolean(false),
                obj(0),
                obj(0),
            ]
            .into_iter()
            .chain([Value::Int(0), obj(k), obj(k), obj(next)])
            .collect::<Vec<_>>()
        };
        let t3 = h.typed_object(tree, &t_fields(keys[2], 0));
        let t2 = h.typed_object(tree, &t_fields(keys[1], t3));
        let t1 = h.typed_object(tree, &t_fields(keys[0], t2));
        let plain = h.typed_object(node, &[Value::Int(0), obj(keys[3]), obj(keys[4]), obj(0)]);
        let table = h.typed_array(nodes, &[t1, 0, plain, 0]);
        let map = h.typed_object(hm, &[obj(table), Value::Int(4)]);
        // No table yet: full, as in MAT.
        let fresh = h.typed_object(hm, &[obj(0), Value::Int(0)]);
        // HashSet over the map: its keys.
        let aset = h.typed_class("java.util.AbstractSet", C_OBJECT, &[]);
        let hs = h.typed_class("java.util.HashSet", aset, &[("map", O)]);
        let set = h.typed_object(hs, &[obj(map)]);
        let ks = h.typed_class("java.util.HashMap$KeySet", aset, &[("this$0", O)]);
        let key_set = h.typed_object(ks, &[obj(map)]);
        let vs = h.typed_class("java.util.HashMap$Values", C_OBJECT, &[("this$0", O)]);
        let values = h.typed_object(vs, &[obj(map)]);
        let r = read(&h, &[map, fresh, set, key_set, values]);
        let f = r[0].1.unwrap();
        assert_eq!((f.size, f.capacity, f.fill), (Some(4), Some(4), Some(1.0)));
        // 4 entries in 2 slots.
        assert_eq!(f.collision, Some(0.5));
        assert!(f.map);
        assert_eq!(
            r[0].2[3],
            Member::Entry {
                key: keys[3],
                value: keys[4]
            }
        );
        assert_eq!(elements(&r[0].2), [keys[0], keys[1], keys[2], keys[3]]);
        let f = r[1].1.unwrap();
        assert_eq!(
            (f.size, f.capacity, f.fill, f.collision),
            (Some(0), None, Some(1.0), Some(0.0))
        );
        assert_eq!(r[2].1.unwrap().size, Some(4));
        assert!(r[2].1.unwrap().map);
        assert_eq!(
            r[2].2,
            elements(&r[0].2)
                .into_iter()
                .map(Member::Element)
                .collect::<Vec<_>>()
        );
        assert_eq!(r[3].2, r[2].2);
        assert!(!r[4].1.unwrap().map);
        assert_eq!(r[4].2[3], Member::Element(keys[4]));
    }

    #[test]
    fn jdk8_concurrent_maps_identity_maps_and_trees() {
        let mut h = TestHeap::new();
        let k: Vec<u64> = (0..4).map(|_| h.object(C_OBJECT, &[])).collect();
        let am = h.typed_class("java.util.AbstractMap", C_OBJECT, &[]);
        let cnode = h.typed_class(
            "java.util.concurrent.ConcurrentHashMap$Node",
            C_OBJECT,
            &[("hash", I), ("key", O), ("val", O), ("next", O)],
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
        let n2 = h.typed_object(cnode, &[Value::Int(0), obj(k[1]), obj(k[1]), obj(0)]);
        let n1 = h.typed_object(cnode, &[Value::Int(0), obj(k[0]), obj(k[0]), obj(n2)]);
        let tab = h.array(&[0, n1]);
        let c = h.typed_object(chm, &[obj(tab), Value::Long(2), obj(0)]);
        // IdentityHashMap: pairs of slots; occupied pairs 0, 1 and 3 of 4, the first and last
        // adjacent through the wrap.
        let ihm = h.typed_class(
            "java.util.IdentityHashMap",
            am,
            &[("table", O), ("size", I)],
        );
        let it = h.array(&[k[0], k[0], k[1], k[1], 0, 0, k[2], k[2]]);
        let i = h.typed_object(ihm, &[obj(it), Value::Int(3)]);
        // TreeMap: root with a left and a right child.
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
        let left = h.typed_object(te, &[obj(k[0]), obj(k[0]), obj(0), obj(0), obj(0)]);
        let right = h.typed_object(te, &[obj(k[2]), obj(k[2]), obj(0), obj(0), obj(0)]);
        let root = h.typed_object(te, &[obj(k[1]), obj(k[1]), obj(left), obj(right), obj(0)]);
        let tm = h.typed_class("java.util.TreeMap", am, &[("root", O), ("size", I)]);
        let t = h.typed_object(tm, &[obj(root), Value::Int(3)]);
        // JDK 6 LinkedList: a header sentinel in a ring; JDK 8: first and last.
        let abs = h.typed_class("java.util.AbstractSequentialList", C_OBJECT, &[]);
        let ent = h.typed_class(
            "java.util.LinkedList$Entry",
            C_OBJECT,
            &[("element", O), ("next", O), ("previous", O)],
        );
        let ll = h.typed_class("java.util.LinkedList", abs, &[("header", O), ("size", I)]);
        // Addresses are handed out 0x10 apart: the header's next is the entry made after it
        // and the one after that.
        let before = h.object(C_OBJECT, &[]);
        let (header, e1, e2) = (before + 0x10, before + 0x20, before + 0x30);
        assert_eq!(h.typed_object(ent, &[obj(0), obj(e1), obj(e2)]), header);
        assert_eq!(h.typed_object(ent, &[obj(k[0]), obj(e2), obj(header)]), e1);
        assert_eq!(h.typed_object(ent, &[obj(k[1]), obj(header), obj(e1)]), e2);
        let old = h.typed_object(ll, &[obj(header), Value::Int(2)]);
        let r = read(&h, &[c, i, t, old]);
        let f = r[0].1.unwrap();
        assert_eq!(
            (f.size, f.capacity, f.collision),
            (Some(2), Some(2), Some(0.5))
        );
        assert_eq!(elements(&r[0].2), [k[0], k[1]]);
        let f = r[1].1.unwrap();
        assert_eq!((f.size, f.capacity), (Some(3), Some(4)));
        // r = 2 adjacent of 3 occupied.
        let x = 2.0 / 3.0;
        assert_eq!(f.collision, Some(0.29 * x + 0.21 * x * x));
        assert_eq!(elements(&r[1].2), [k[0], k[1], k[2]]);
        let f = r[2].1.unwrap();
        assert_eq!((f.size, f.capacity, f.fill), (Some(3), None, None));
        assert_eq!(elements(&r[2].2), [k[0], k[1], k[2]]);
        assert_eq!(r[3].1.unwrap().size, Some(2));
        assert_eq!(r[3].0.unwrap().name(), "java.util.LinkedList");
        assert_eq!(elements(&r[3].2), [k[0], k[1]]);
    }
}

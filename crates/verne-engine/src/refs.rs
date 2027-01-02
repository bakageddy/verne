//! An object's references, each with what holds it: the field, array index, static or thread
//! root record. The index stores the targets only (null fields dropped), so the names come from
//! decoding the referring object; the decoded list is the stored one, edge for edge.

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use verne_hprof::{BasicType, Value};

use verne_index::HeapView as IndexView;

use crate::inspect::{ObjectBrief, brief};
use crate::objects::{Body, Objects, QueryError};
use crate::report::Text;

/// How an object refers to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via<'v> {
    /// Every object's first reference: its class.
    Class,
    /// A class object's superclass.
    Superclass,
    /// A class object's class loader.
    ClassLoader,
    /// A static field of a class object.
    Static { name: Text<'v> },
    /// An instance field.
    Field {
        declared_in: &'v str,
        name: Text<'v>,
    },
    /// An element of an object array.
    Element { index: u64 },
    /// A GC root record of a thread (a frame's local, a JNI local, ...) attributed to it.
    ThreadRoot {
        root_kind: &'static str,
        /// Frame number in the thread's stack trace, if the record has one.
        frame: Option<u32>,
    },
}

impl Via<'_> {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Superclass => "superclass",
            Self::ClassLoader => "class_loader",
            Self::Static { .. } => "static",
            Self::Field { .. } => "field",
            Self::Element { .. } => "element",
            Self::ThreadRoot { .. } => "thread_root",
        }
    }
}

impl std::fmt::Display for Via<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Class => f.write_str("<class>"),
            Self::Superclass => f.write_str("<super>"),
            Self::ClassLoader => f.write_str("<classloader>"),
            Self::Static { name } => write!(f, "static {name}"),
            Self::Field { name, .. } => write!(f, "{name}"),
            Self::Element { index } => write!(f, "[{index}]"),
            Self::ThreadRoot {
                root_kind,
                frame: Some(d),
            } => write!(f, "<{root_kind} frame {d}>"),
            Self::ThreadRoot {
                root_kind,
                frame: None,
            } => write!(f, "<{root_kind}>"),
        }
    }
}

impl Serialize for Via<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Via", 6)?;
        st.serialize_field("kind", self.kind())?;
        let (name, declared_in, index, root_kind, frame) = match *self {
            Self::Static { name } => (Some(name), None, None, None, None),
            Self::Field { declared_in, name } => (Some(name), Some(declared_in), None, None, None),
            Self::Element { index } => (None, None, Some(index), None, None),
            Self::ThreadRoot { root_kind, frame } => (None, None, None, Some(root_kind), frame),
            Self::Class | Self::Superclass | Self::ClassLoader => (None, None, None, None, None),
        };
        st.serialize_field("name", &name)?;
        st.serialize_field("declared_in", &declared_in)?;
        st.serialize_field("index", &index)?;
        st.serialize_field("root_kind", &root_kind)?;
        st.serialize_field("frame", &frame)?;
        st.end()
    }
}

/// Calls `f(via, target)` for each outbound reference of `id` in the index's order (the order
/// of [`verne_index::HeapView::outbound_of`]), until `f` returns `false`. Large object arrays
/// are read in pieces.
pub fn for_each_outgoing<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    mut f: impl FnMut(Via<'v>, u32) -> bool,
) -> Result<(), QueryError> {
    let view = objects.view;
    let Some(class) = view.class_of(id) else {
        return Err(QueryError::NoObject(id));
    };
    if !f(Via::Class, class) {
        return Ok(());
    }
    let mut buf = Vec::new();
    let o = objects.read(id, 0, &mut buf)?;
    let mut go = true;
    match o.body {
        Body::Instance(fields) => {
            for fd in fields {
                if let Value::Object(a) = fd.value
                    && let Some(t) = objects.id_at(a)
                {
                    let via = Via::Field {
                        declared_in: objects.class_name(fd.declared_in),
                        name: Text(fd.name),
                    };
                    if !f(via, t) {
                        return Ok(());
                    }
                }
            }
        }
        Body::ObjectArray { .. } => {
            objects.for_each_element(id, 0, |i, a| {
                if let Some(t) = objects.id_at(a) {
                    go = f(Via::Element { index: i }, t);
                }
                go
            })?;
            if !go {
                return Ok(());
            }
        }
        Body::Class(info) => {
            let out = view.outbound.targets_of(id);
            let mut at = 1usize;
            if info.super_address != 0 && info.super_index.is_some() {
                if let Some(&s) = out.get(at)
                    && !f(Via::Superclass, s)
                {
                    return Ok(());
                }
                at += 1;
            }
            if let Some(&l) = out.get(at)
                && !f(Via::ClassLoader, l)
            {
                return Ok(());
            }
            for st in &info.statics {
                if st.ty != BasicType::Object || st.value == 0 {
                    continue;
                }
                if let Some(t) = objects.id_at(st.value) {
                    let name = Text(view.strings.get(st.name_id).unwrap_or_default());
                    if !f(Via::Static { name }, t) {
                        return Ok(());
                    }
                }
            }
        }
        Body::PrimitiveArray { .. } | Body::SystemLoader => {}
    }
    // A thread object: then the distinct objects of its thread-scoped root records.
    for &t in view.roots.locals_of(id) {
        let rec = view
            .roots
            .thread_locals
            .iter()
            .filter(|l| l.thread == id && l.object == t);
        let best = rec
            .clone()
            .find(|l| l.frame.is_some())
            .or(rec.clone().next());
        let via = Via::ThreadRoot {
            root_kind: best.map_or("unknown", |l| l.kind.name()),
            frame: best.and_then(|l| l.frame),
        };
        if !f(via, t) {
            return Ok(());
        }
    }
    Ok(())
}

/// One reference.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reference<'v> {
    /// What holds it: a field, element or root record of the referring object.
    pub via: Via<'v>,
    /// The other object: the target of an outgoing reference, the referrer of an incoming one.
    pub object: ObjectBrief<'v>,
}

/// A page of references.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RefPage<'v> {
    pub object: ObjectBrief<'v>,
    /// `outgoing` or `incoming`.
    pub direction: &'static str,
    /// Outgoing: references in the index. Incoming: distinct referrers.
    pub total: u64,
    pub offset: u64,
    pub references: Vec<Reference<'v>>,
}

/// References between two remembered positions of a [`RefCursor`].
pub const REF_CHECKPOINT: u64 = 4096;

/// Pages through the outgoing references of one object in the index's order. For an object
/// array it remembers, while it reads, the element index of every [`REF_CHECKPOINT`]th
/// reference (null elements have no reference, so the two differ), so that reading a page costs
/// what the page costs once the cursor has been past it: scrolling an array of ten million
/// elements reads each part of it once. Other objects have a few references each and are read
/// from the start. Memory: 16 bytes per [`REF_CHECKPOINT`] references passed.
#[derive(Debug, Clone)]
pub struct RefCursor {
    id: u32,
    total: u64,
    /// Whether `id` is an object array, once read.
    array: Option<bool>,
    /// `(reference number, element index)` of references `1, 1 + STEP, 1 + 2 STEP, ...`.
    marks: Vec<(u64, u64)>,
}

impl RefCursor {
    /// A cursor over the references of `id` (as many as the index stores).
    pub fn new(view: &IndexView<'_>, id: u32) -> Self {
        Self {
            id,
            total: view.outbound_of(id).len() as u64,
            array: None,
            marks: Vec::new(),
        }
    }

    pub fn object(&self) -> u32 {
        self.id
    }

    /// References in the index.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Calls `f(number, via, target)` for each reference from number `from` on, until `f`
    /// returns `false`.
    pub fn visit<'v>(
        &mut self,
        objects: &Objects<'v, '_>,
        from: u64,
        mut f: impl FnMut(u64, Via<'v>, u32) -> bool,
    ) -> Result<(), QueryError> {
        let id = self.id;
        let array = if let Some(a) = self.array {
            a
        } else {
            let mut buf = Vec::new();
            let a = matches!(
                objects.read(id, 0, &mut buf)?.body,
                Body::ObjectArray { .. }
            );
            self.array = Some(a);
            a
        };
        if !array {
            let mut n = 0u64;
            return for_each_outgoing(objects, id, |via, t| {
                let go = n < from || f(n, via, t);
                n += 1;
                go
            });
        }
        let class = objects.view.class_of(id).ok_or(QueryError::NoObject(id))?;
        if from == 0 && !f(0, Via::Class, class) {
            return Ok(());
        }
        let want = from.max(1);
        let k = self
            .marks
            .partition_point(|m| m.0 <= want)
            .saturating_sub(1);
        let (mut n, start) = self.marks.get(k).copied().unwrap_or((1, 0));
        let marks = &mut self.marks;
        objects.for_each_element(id, start, |i, a| {
            let Some(t) = objects.id_at(a) else {
                return true;
            };
            if (n - 1) % REF_CHECKPOINT == 0 && (n - 1) / REF_CHECKPOINT == marks.len() as u64 {
                marks.push((n, i));
            }
            let go = n < want || f(n, Via::Element { index: i }, t);
            n += 1;
            go
        })
    }
}

/// Outgoing references of `id`, `offset..offset + limit` of them, in the index's order.
pub fn outgoing<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<RefPage<'v>, QueryError> {
    let mut cursor = RefCursor::new(objects.view, id);
    outgoing_page(objects, &mut cursor, offset, limit, string_chars)
}

/// [`outgoing`] through a cursor kept between pages.
pub fn outgoing_page<'v>(
    objects: &Objects<'v, '_>,
    cursor: &mut RefCursor,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<RefPage<'v>, QueryError> {
    let id = cursor.object();
    let object = brief(objects, id, string_chars)?;
    let mut picked: Vec<(Via<'v>, u32)> = Vec::with_capacity(limit.min(1024));
    if limit > 0 {
        cursor.visit(objects, offset, |_, via, t| {
            picked.push((via, t));
            picked.len() < limit
        })?;
    }
    let mut references = Vec::with_capacity(picked.len());
    for (via, t) in picked {
        references.push(Reference {
            via,
            object: brief(objects, t, string_chars)?,
        });
    }
    Ok(RefPage {
        object,
        direction: "outgoing",
        total: cursor.total(),
        offset,
        references,
    })
}

/// Distinct referrers between two remembered positions of [`Referrers`].
pub const REFERRER_CHECKPOINT: u64 = 64;

/// The distinct referrers of one object, by number, over its inbound list (ascending, with one
/// entry per reference, so a referrer with several references to it appears several times).
/// Remembers where every [`REFERRER_CHECKPOINT`]th distinct referrer starts, so the referrer
/// with any number is found by reading at most that many of them. Memory: 4 bytes per
/// [`REFERRER_CHECKPOINT`] distinct referrers. Holds no borrow: each call takes the list.
#[derive(Debug, Clone)]
pub struct Referrers {
    distinct: u64,
    marks: Vec<u32>,
}

impl Referrers {
    /// One pass over `sources` (the inbound list of the object).
    pub fn new(sources: &[u32]) -> Self {
        let (mut distinct, mut marks) = (0u64, Vec::new());
        let mut prev = None;
        for (p, &s) in (0u32..).zip(sources) {
            if prev == Some(s) {
                continue;
            }
            prev = Some(s);
            if distinct % REFERRER_CHECKPOINT == 0 {
                marks.push(p);
            }
            distinct += 1;
        }
        Self { distinct, marks }
    }

    /// Distinct referrers.
    pub fn len(&self) -> u64 {
        self.distinct
    }

    pub fn is_empty(&self) -> bool {
        self.distinct == 0
    }

    /// Referrer number `i` (ascending ids), from the same `sources`.
    pub fn get(&self, sources: &[u32], i: u64) -> Option<u32> {
        let k = usize::try_from(i / REFERRER_CHECKPOINT).ok()?;
        let mut p = *self.marks.get(k)? as usize;
        let mut left = i % REFERRER_CHECKPOINT;
        let mut cur = *sources.get(p)?;
        while left > 0 {
            p += 1;
            let s = *sources.get(p)?;
            if s != cur {
                cur = s;
                left -= 1;
            }
        }
        Some(cur)
    }
}

/// How `referrer` refers to `target`: every reference of it that does. For an object array, the
/// elements are compared with the target's address (a large array has millions; resolving each
/// would cost more).
pub fn vias_to<'v>(
    objects: &Objects<'v, '_>,
    referrer: u32,
    target: u32,
) -> Result<Vec<Via<'v>>, QueryError> {
    let view = objects.view;
    let mut vias = Vec::new();
    if view.class_of(referrer) == Some(target) {
        vias.push(Via::Class);
    }
    if crate::inspect::kind_of(objects, referrer) == crate::ObjectKind::Array
        && let Some(address) = view.address_of(target)
    {
        let mut buf = Vec::new();
        if let Body::ObjectArray { .. } = objects.read(referrer, 0, &mut buf)?.body {
            objects.for_each_element(referrer, 0, |i, a| {
                if a == address {
                    vias.push(Via::Element { index: i });
                }
                true
            })?;
            return Ok(vias);
        }
    }
    let mut first = true;
    for_each_outgoing(objects, referrer, |via, t| {
        // The class reference was handled above.
        if t == target && !(first && via == Via::Class) {
            vias.push(via);
        }
        first = false;
        true
    })?;
    Ok(vias)
}

/// For each of `children`, the first reference of `parent` to it in the index's order, or
/// `None` where `parent` does not refer to it directly. A child listed twice gets the same
/// answer twice.
///
/// One walk over the references of `parent` serves the whole list and stops once every child
/// is found, so the cost is that of the references up to the last child found, or all of them
/// when one is missing: an object array is read up to that element, which for an array of
/// millions can be most of it. The children are sorted once to be looked up (`n log n`).
pub fn first_vias_to<'v>(
    objects: &Objects<'v, '_>,
    parent: u32,
    children: &[u32],
) -> Result<Vec<Option<Via<'v>>>, QueryError> {
    let mut found = vec![None; children.len()];
    if children.is_empty() {
        return Ok(found);
    }
    // Positions in `children`, by child id, so that a target is looked up by binary search and
    // every position of a child listed twice is filled at once.
    let mut order: Vec<usize> = (0..children.len()).collect();
    order.sort_unstable_by_key(|&i| children.get(i).copied());
    let mut left = order.len();
    for_each_outgoing(objects, parent, |via, t| {
        let start = order.partition_point(|&i| children.get(i).is_some_and(|&c| c < t));
        for &i in order.get(start..).unwrap_or_default() {
            if children.get(i) != Some(&t) {
                break;
            }
            if let Some(slot @ None) = found.get_mut(i) {
                *slot = Some(via);
                left -= 1;
            }
        }
        left > 0
    })?;
    Ok(found)
}

/// Incoming references of `id` (needs the full stage: the inbound graph, whose referrers are
/// reachable objects only): distinct referrers `offset..offset + limit`, ascending by id, each
/// with every field of it that points here.
pub fn incoming<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<RefPage<'v>, QueryError> {
    let view = objects.view;
    let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let object = brief(objects, id, string_chars)?;
    if id >= view.objects {
        return Err(QueryError::NoObject(id));
    }
    let sources = full.inbound_of(id);
    let referrers = Referrers::new(sources);
    let mut references = Vec::new();
    let end = offset.saturating_add(limit as u64).min(referrers.len());
    for i in offset..end {
        let Some(s) = referrers.get(sources, i) else {
            break;
        };
        let who = brief(objects, s, string_chars)?;
        for via in vias_to(objects, s, id)? {
            references.push(Reference {
                via,
                object: who.clone(),
            });
        }
    }
    Ok(RefPage {
        object,
        direction: "incoming",
        total: referrers.len(),
        offset,
        references,
    })
}

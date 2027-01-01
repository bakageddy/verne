//! An object's references, each with what holds it: the field, array index, static or thread
//! root record. The index stores the targets only (null fields dropped), so the names come from
//! decoding the referring object; the decoded list is the stored one, edge for edge.

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use verne_hprof::{BasicType, Value};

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

/// Outgoing references of `id`, `offset..offset + limit` of them, in the index's order.
pub fn outgoing<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<RefPage<'v>, QueryError> {
    let view = objects.view;
    let object = brief(objects, id, string_chars)?;
    let total = view.outbound.targets_of(id).len() as u64;
    let mut picked: Vec<(Via<'v>, u32)> = Vec::with_capacity(limit.min(1024));
    let mut i = 0u64;
    if limit > 0 {
        for_each_outgoing(objects, id, |via, t| {
            if i >= offset {
                picked.push((via, t));
            }
            i += 1;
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
        total,
        offset,
        references,
    })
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
    let sources = full.inbound.targets_of(id);
    // The list is ascending; a referrer holding several references appears once per edge.
    let distinct = sources
        .iter()
        .zip(sources.iter().skip(1))
        .fold(u64::from(!sources.is_empty()), |n, (a, b)| {
            n + u64::from(a != b)
        });
    let mut references = Vec::new();
    let mut seen = 0u64;
    let mut taken = 0usize;
    let mut prev = None;
    for &s in sources {
        if prev == Some(s) {
            continue;
        }
        prev = Some(s);
        seen += 1;
        if seen <= offset {
            continue;
        }
        if taken >= limit {
            break;
        }
        taken += 1;
        let who = brief(objects, s, string_chars)?;
        for_each_outgoing(objects, s, |via, t| {
            if t == id {
                references.push(Reference {
                    via,
                    object: who.clone(),
                });
            }
            true
        })?;
    }
    Ok(RefPage {
        object,
        direction: "incoming",
        total: distinct,
        offset,
        references,
    })
}

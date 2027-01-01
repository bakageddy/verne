//! One object in full: what `verne inspect` shows. Built from the index (class, sizes,
//! dominator) and from the object's record in the dump, decoded through [`Objects`].

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use verne_graph::{NONE, VIRTUAL_ROOT};
use verne_hprof::{BasicType, GcRootKind, Value};
use verne_index::GcRootEntry;

use crate::objects::{Body, JavaString, Objects, QueryError, primitive_element};
use crate::report::{ObjectKind, Text};

/// Limits of what is read and shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectOptions {
    /// Array elements shown.
    pub elements: u64,
    /// Characters of a string shown (the inspected object's and those its fields refer to).
    pub string_chars: usize,
}

impl Default for InspectOptions {
    fn default() -> Self {
        Self {
            elements: 20,
            string_chars: 200,
        }
    }
}

/// An object in a list, with what identifies it at a glance.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ObjectBrief<'v> {
    pub id: u32,
    pub address: u64,
    /// Its class (`java.lang.Class` for class objects).
    pub class: &'v str,
    pub kind: ObjectKind,
    /// For class objects, the class it is.
    pub describes: Option<&'v str>,
    pub shallow_bytes: u64,
    /// With the full stage (0 when unreachable).
    pub retained_bytes: Option<u64>,
    /// For a `java.lang.String`, its text (cut at the limit asked for).
    pub string: Option<JavaString>,
}

/// What kind of object `id` is.
pub fn kind_of(objects: &Objects<'_, '_>, id: u32) -> ObjectKind {
    let view = objects.view;
    if id < view.address_index.class_count() {
        return ObjectKind::Class;
    }
    let is_thread = view
        .roots
        .entries
        .iter()
        .any(|r| r.object == id && r.kind == GcRootKind::ThreadObject);
    if is_thread {
        return ObjectKind::Thread;
    }
    let Some(class) = view.class_of(id) else {
        return ObjectKind::Instance;
    };
    let loader = view.classes.java_lang_class_loader;
    if objects.is_subclass(class, loader) {
        ObjectKind::ClassLoader
    } else if view.classes.get(class).is_some_and(|c| c.is_array) {
        ObjectKind::Array
    } else {
        ObjectKind::Instance
    }
}

/// A short description of `id`; reads the dump only for strings (`string_chars > 0`).
pub fn brief<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    string_chars: usize,
) -> Result<ObjectBrief<'v>, QueryError> {
    let view = objects.view;
    if id >= view.objects {
        return Err(QueryError::NoObject(id));
    }
    let class = view.class_of(id).unwrap_or(NONE);
    let kind = kind_of(objects, id);
    let string = if string_chars > 0 && objects.is_string_class(class) {
        objects.string(id, string_chars)?
    } else {
        None
    };
    Ok(ObjectBrief {
        id,
        address: view.address_of(id).unwrap_or(0),
        class: objects.class_name(class),
        kind,
        describes: (kind == ObjectKind::Class).then(|| objects.class_name(id)),
        shallow_bytes: view.shallow_of(id).unwrap_or(0),
        retained_bytes: view
            .full
            .as_ref()
            .map(|f| f.retained.get(id as usize).copied().unwrap_or(0)),
        string,
    })
}

/// A field's or element's value.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueView<'v> {
    /// A primitive value.
    Primitive(Value),
    Null,
    /// A reference to an object of the dump.
    Object(ObjectBrief<'v>),
    /// A reference to an address that is no object of the dump (dropped from the graph).
    Unresolved(u64),
}

impl<'v> ValueView<'v> {
    /// `v` with references resolved and described.
    pub fn of(
        objects: &Objects<'v, '_>,
        v: Value,
        string_chars: usize,
    ) -> Result<Self, QueryError> {
        Ok(match v {
            Value::Object(0) => Self::Null,
            Value::Object(a) => match objects.id_at(a) {
                Some(id) => Self::Object(brief(objects, id, string_chars)?),
                None => Self::Unresolved(a),
            },
            p => Self::Primitive(p),
        })
    }
}

/// The JSON value of a primitive: a number, a boolean, or a string for chars and for floats
/// that are not finite.
pub(crate) struct PrimitiveJson(pub(crate) Value);

impl Serialize for PrimitiveJson {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(a) => s.collect_str(&format_args!("0x{a:x}")),
            Value::Boolean(b) => s.serialize_bool(b),
            Value::Char(c) => s.collect_str(&CharText(c)),
            Value::Float(f) if f.is_finite() => s.serialize_f32(f),
            Value::Float(f) => s.collect_str(&f),
            Value::Double(d) if d.is_finite() => s.serialize_f64(d),
            Value::Double(d) => s.collect_str(&d),
            Value::Byte(b) => s.serialize_i8(b),
            Value::Short(v) => s.serialize_i16(v),
            Value::Int(v) => s.serialize_i32(v),
            Value::Long(v) => s.serialize_i64(v),
        }
    }
}

/// A Java `char` as text: the character, or `\uXXXX` for a lone surrogate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharText(pub u16);

impl std::fmt::Display for CharText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match char::from_u32(u32::from(self.0)) {
            Some(c) => write!(f, "{c}"),
            None => write!(f, "\\u{:04X}", self.0),
        }
    }
}

/// Serializes `value` and `ref` of a [`ValueView`] into an open struct.
fn value_fields<S: SerializeStruct>(st: &mut S, v: &ValueView<'_>) -> Result<(), S::Error> {
    match v {
        ValueView::Primitive(p) => {
            st.serialize_field("value", &PrimitiveJson(*p))?;
            st.serialize_field("ref", &None::<()>)
        }
        ValueView::Null => {
            st.serialize_field("value", &None::<()>)?;
            st.serialize_field("ref", &None::<()>)
        }
        ValueView::Object(b) => {
            st.serialize_field("value", &PrimitiveJson(Value::Object(b.address)))?;
            st.serialize_field("ref", b)
        }
        ValueView::Unresolved(a) => {
            st.serialize_field("value", &PrimitiveJson(Value::Object(*a)))?;
            st.serialize_field("ref", &None::<()>)
        }
    }
}

/// An instance or static field and its value.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldValue<'v> {
    pub declared_in: &'v str,
    pub name: Text<'v>,
    pub ty: BasicType,
    pub value: ValueView<'v>,
}

impl Serialize for FieldValue<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Field", 5)?;
        st.serialize_field("declared_in", self.declared_in)?;
        st.serialize_field("name", &self.name)?;
        st.serialize_field("type", self.ty.name())?;
        value_fields(&mut st, &self.value)?;
        st.end()
    }
}

/// One array element.
#[derive(Debug, Clone, PartialEq)]
pub struct Element<'v> {
    pub index: u64,
    pub value: ValueView<'v>,
}

impl Serialize for Element<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Element", 3)?;
        st.serialize_field("index", &self.index)?;
        value_fields(&mut st, &self.value)?;
        st.end()
    }
}

/// An array's length and first elements.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArrayContents<'v> {
    /// `object` for object arrays, else the primitive type.
    pub element_type: &'static str,
    pub length: u64,
    /// The first elements (at most [`InspectOptions::elements`]).
    pub elements: Vec<Element<'v>>,
}

/// A class object's own data.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassDetails<'v> {
    pub name: &'v str,
    pub superclass: Option<ObjectBrief<'v>>,
    /// The loader object (the synthetic system class loader for the bootstrap loader).
    pub class_loader: Option<ObjectBrief<'v>>,
    /// Instance size as the JVM declared it.
    pub declared_instance_size: u32,
    /// Shallow size of one instance, as Eclipse MAT computes it.
    pub instance_shallow_bytes: u32,
    /// Instances in the dump (all objects, unreachable ones included).
    pub instances: u64,
    pub is_array: bool,
    /// A class the dump refers to but does not describe.
    pub placeholder: bool,
    pub statics: Vec<FieldValue<'v>>,
    /// The instance fields this class declares (not its superclasses'), in order.
    pub instance_fields: Vec<FieldDecl<'v>>,
}

/// A declared field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FieldDecl<'v> {
    pub name: Text<'v>,
    #[serde(rename = "type")]
    pub ty: &'static str,
}

/// The immediate dominator of an object.
#[derive(Debug, Clone, PartialEq)]
pub enum Dominator<'v> {
    /// Dominated only by the virtual root (a top-level object of the dominator tree).
    Root,
    Object(ObjectBrief<'v>),
    /// Not reachable from a GC root.
    Unreachable,
}

impl Serialize for Dominator<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Dominator", 2)?;
        match self {
            Self::Root => {
                st.serialize_field("kind", "root")?;
                st.serialize_field("object", &None::<()>)?;
            }
            Self::Object(b) => {
                st.serialize_field("kind", "object")?;
                st.serialize_field("object", b)?;
            }
            Self::Unreachable => {
                st.serialize_field("kind", "unreachable")?;
                st.serialize_field("object", &None::<()>)?;
            }
        }
        st.end()
    }
}

/// Everything about one object.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Inspection<'v> {
    pub object: ObjectBrief<'v>,
    pub class_id: u32,
    /// The object's class, then each superclass up to `java.lang.Object`.
    pub class_chain: Vec<&'v str>,
    /// With the full stage: objects retained (itself included).
    pub retained_objects: Option<u64>,
    /// With the full stage.
    pub dominator: Option<Dominator<'v>>,
    /// Kinds of the GC root records of this object (empty if it is not a root).
    pub gc_roots: Vec<&'static str>,
    /// For a thread object, its name.
    pub thread_name: Option<String>,
    /// Instance fields in HPROF order (own class first); empty for arrays and classes.
    pub fields: Vec<FieldValue<'v>>,
    pub array: Option<ArrayContents<'v>>,
    pub class: Option<ClassDetails<'v>>,
}

/// Everything about object `id`.
#[allow(clippy::too_many_lines)] // one section per kind of object
pub fn inspect<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    opts: &InspectOptions,
) -> Result<Inspection<'v>, QueryError> {
    let view = objects.view;
    let object = brief(objects, id, opts.string_chars)?;
    let class_id = view.class_of(id).unwrap_or(NONE);
    let mut class_chain = Vec::new();
    let mut c = Some(class_id);
    while let Some(x) = c {
        let Some(info) = view.classes.get(x) else {
            break;
        };
        if class_chain.len() > view.classes.len() {
            break;
        }
        class_chain.push(info.name.as_str());
        c = info.super_index.filter(|_| info.super_address != 0);
    }
    let (retained_objects, dominator) = match &view.full {
        Some(f) => {
            let d = match f.idom.get(id as usize).copied().unwrap_or(NONE) {
                VIRTUAL_ROOT => Dominator::Root,
                NONE => Dominator::Unreachable,
                d => Dominator::Object(brief(objects, d, 0)?),
            };
            (
                Some(u64::from(f.subtree.get(id as usize).copied().unwrap_or(0))),
                Some(d),
            )
        }
        None => (None, None),
    };
    let gc_roots = root_kinds(&view.roots.entries, id);
    let thread_name = if object.kind == ObjectKind::Thread {
        thread_name(objects, id)?
    } else {
        None
    };
    let mut buf = Vec::new();
    let o = objects.read(id, opts.elements, &mut buf)?;
    let mut fields = Vec::new();
    let mut array = None;
    let mut class = None;
    match o.body {
        Body::Instance(fs) => {
            for f in fs {
                fields.push(FieldValue {
                    declared_in: objects.class_name(f.declared_in),
                    name: Text(f.name),
                    ty: f.value.basic_type(),
                    value: ValueView::of(objects, f.value, opts.string_chars)?,
                });
            }
        }
        Body::ObjectArray { length, elements } => {
            let mut out = Vec::with_capacity(elements.len());
            for (i, a) in (0u64..).zip(elements.iter()) {
                out.push(Element {
                    index: i,
                    value: ValueView::of(objects, Value::Object(a), opts.string_chars)?,
                });
            }
            array = Some(ArrayContents {
                element_type: "object",
                length,
                elements: out,
            });
        }
        Body::PrimitiveArray {
            element,
            length,
            data,
        } => {
            let n = data.len() / usize::from(element.size(view.layout.id_size));
            let elements = (0..n)
                .filter_map(|i| primitive_element(element, data, i))
                .zip(0u64..)
                .map(|(v, i)| Element {
                    index: i,
                    value: ValueView::Primitive(v),
                })
                .collect();
            array = Some(ArrayContents {
                element_type: element.name(),
                length,
                elements,
            });
        }
        Body::Class(info) => {
            let strings = &view.strings;
            let mut statics = Vec::with_capacity(info.statics.len());
            for st in &info.statics {
                let value = static_value(st.ty, st.value);
                statics.push(FieldValue {
                    declared_in: info.name.as_str(),
                    name: Text(strings.get(st.name_id).unwrap_or_default()),
                    ty: st.ty,
                    value: ValueView::of(objects, value, opts.string_chars)?,
                });
            }
            let superclass = match info.super_index.filter(|_| info.super_address != 0) {
                Some(s) => Some(brief(objects, s, 0)?),
                None => None,
            };
            let loader = crate::ClassLookup::loader_edge(view.classes, id)
                .and_then(|i| view.outbound.targets_of(id).get(i).copied());
            let class_loader = match loader {
                Some(l) => Some(brief(objects, l, 0)?),
                None => None,
            };
            class = Some(ClassDetails {
                name: info.name.as_str(),
                superclass,
                class_loader,
                declared_instance_size: info.declared_instance_size,
                instance_shallow_bytes: info.instance_shallow,
                instances: view.histogram.instances(id),
                is_array: info.is_array,
                placeholder: info.placeholder,
                statics,
                instance_fields: info
                    .fields
                    .iter()
                    .map(|f| FieldDecl {
                        name: Text(strings.get(f.name_id).unwrap_or_default()),
                        ty: f.ty.name(),
                    })
                    .collect(),
            });
        }
        Body::SystemLoader => {}
    }
    Ok(Inspection {
        object,
        class_id,
        class_chain,
        retained_objects,
        dominator,
        gc_roots,
        thread_name,
        fields,
        array,
        class,
    })
}

/// Elements `offset..offset + limit` of array `id` (references resolved and described, strings
/// cut at `string_chars`), reading only those elements. `None` when `id` is not an array.
pub fn array_page<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
    offset: u64,
    limit: usize,
    string_chars: usize,
) -> Result<Option<ArrayContents<'v>>, QueryError> {
    let id_size = objects.view.layout.id_size;
    let mut buf = Vec::new();
    let Some(range) = objects.array_range(id, offset, limit as u64, &mut buf)? else {
        return Ok(None);
    };
    let (ty, length, data) = (range.element, range.length, range.data);
    let mut elements = Vec::with_capacity(limit.min(4096));
    if ty == BasicType::Object {
        let ids = verne_hprof::IdSlice::new(data, id_size);
        for (i, a) in (offset..).zip(ids.iter()) {
            elements.push(Element {
                index: i,
                value: ValueView::of(objects, Value::Object(a), string_chars)?,
            });
        }
    } else {
        let n = data.len() / usize::from(ty.size(id_size)).max(1);
        for (k, i) in (0..n).zip(offset..) {
            if let Some(v) = primitive_element(ty, data, k) {
                elements.push(Element {
                    index: i,
                    value: ValueView::Primitive(v),
                });
            }
        }
    }
    Ok(Some(ArrayContents {
        element_type: if ty == BasicType::Object {
            "object"
        } else {
            ty.name()
        },
        length,
        elements,
    }))
}

/// Kinds of the GC root records of `id` among `roots` (empty when it is not a root), each
/// once, in record order.
pub fn root_kinds(roots: &[GcRootEntry], id: u32) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for r in roots.iter().filter(|r| r.object == id) {
        if !kinds.contains(&r.kind.name()) {
            kinds.push(r.kind.name());
        }
    }
    kinds
}

/// A static field's stored value (the class table keeps each as `u64` bits).
pub fn static_value(ty: BasicType, bits: u64) -> Value {
    // Truncating casts: the bits of a narrower type are the low bits.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    match ty {
        BasicType::Object => Value::Object(bits),
        BasicType::Boolean => Value::Boolean(bits & 0xff != 0),
        BasicType::Char => Value::Char(bits as u16),
        BasicType::Float => Value::Float(f32::from_bits(bits as u32)),
        BasicType::Double => Value::Double(f64::from_bits(bits)),
        BasicType::Byte => Value::Byte(bits as u8 as i8),
        BasicType::Short => Value::Short(bits as u16 as i16),
        BasicType::Int => Value::Int(bits as u32 as i32),
        BasicType::Long => Value::Long(bits as i64),
    }
}

/// A thread's state, as `java.lang.Thread.State` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ThreadState {
    New,
    Runnable,
    Blocked,
    Waiting,
    TimedWaiting,
    Terminated,
}

impl ThreadState {
    /// The JDK's name: `RUNNABLE`, `TIMED_WAITING`, ...
    pub const fn name(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Runnable => "RUNNABLE",
            Self::Blocked => "BLOCKED",
            Self::Waiting => "WAITING",
            Self::TimedWaiting => "TIMED_WAITING",
            Self::Terminated => "TERMINATED",
        }
    }

    /// The state of a `threadStatus` value (JVMTI state bits), as the JDK's
    /// `VM.toThreadState` reads it.
    pub const fn of_status(status: i32) -> Self {
        if status & 0x0004 != 0 {
            Self::Runnable
        } else if status & 0x0400 != 0 {
            Self::Blocked
        } else if status & 0x0010 != 0 {
            Self::Waiting
        } else if status & 0x0020 != 0 {
            Self::TimedWaiting
        } else if status & 0x0002 != 0 {
            Self::Terminated
        } else if status & 0x0001 == 0 {
            Self::New
        } else {
            Self::Runnable
        }
    }
}

/// An object named by its id and class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClassedRef<'v> {
    pub id: u32,
    pub class: &'v str,
}

/// What a thread object says of the thread; each `None` when the dump's `Thread` class has no
/// such field (or the value is not of the expected type).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ThreadAttributes<'v> {
    /// `Thread.tid`, the id `Thread.getId()` returns.
    pub tid: Option<i64>,
    pub daemon: Option<bool>,
    pub priority: Option<i32>,
    /// From `threadStatus`.
    pub state: Option<ThreadState>,
    /// `Thread.contextClassLoader`; `None` too when it is null.
    pub context_class_loader: Option<ClassedRef<'v>>,
}

/// The attributes of thread object `id`. Since JDK 19 `daemon`, `priority` and `threadStatus`
/// are fields of the thread's `holder` (a `java.lang.Thread$FieldHolder`); before, of the
/// thread itself. Both layouts are read.
pub fn thread_attributes<'v>(
    objects: &Objects<'v, '_>,
    id: u32,
) -> Result<ThreadAttributes<'v>, QueryError> {
    let mut out = ThreadAttributes {
        tid: None,
        daemon: None,
        priority: None,
        state: None,
        context_class_loader: None,
    };
    let mut holder = 0u64;
    let mut loader = 0u64;
    let mut buf = Vec::new();
    let o = objects.read(id, 0, &mut buf)?;
    let Body::Instance(fields) = o.body else {
        return Ok(out);
    };
    let take =
        |f: &crate::objects::Field<'_>, out: &mut ThreadAttributes<'v>| match (f.name, f.value) {
            (b"daemon", Value::Boolean(b)) => out.daemon = Some(b),
            (b"priority", Value::Int(p)) => out.priority = Some(p),
            (b"threadStatus", Value::Int(s)) => out.state = Some(ThreadState::of_status(s)),
            _ => {}
        };
    for f in fields {
        if objects.class_name(f.declared_in) != "java.lang.Thread" {
            continue;
        }
        match (f.name, f.value) {
            (b"tid", Value::Long(t)) => out.tid = Some(t),
            (b"holder", Value::Object(a)) => holder = a,
            (b"contextClassLoader", Value::Object(a)) => loader = a,
            _ => take(&f, &mut out),
        }
    }
    if let Some(h) = objects.id_at(holder) {
        let o = objects.read(h, 0, &mut buf)?;
        if let Body::Instance(fields) = o.body {
            for f in fields {
                if objects.class_name(f.declared_in) == "java.lang.Thread$FieldHolder" {
                    take(&f, &mut out);
                }
            }
        }
    }
    out.context_class_loader = objects.id_at(loader).map(|l| ClassedRef {
        id: l,
        class: objects
            .view
            .class_of(l)
            .map_or("?", |c| objects.class_name(c)),
    });
    Ok(out)
}

/// The name of thread object `id` (its `java.lang.Thread.name`), if it can be read.
pub fn thread_name(objects: &Objects<'_, '_>, id: u32) -> Result<Option<String>, QueryError> {
    let mut buf = Vec::new();
    let o = objects.read(id, 0, &mut buf)?;
    let Body::Instance(fields) = o.body else {
        return Ok(None);
    };
    let mut name = 0u64;
    for f in fields {
        if f.name == b"name" && objects.class_name(f.declared_in) == "java.lang.Thread" {
            if let Value::Object(a) = f.value {
                name = a;
            }
            break;
        }
    }
    match objects.id_at(name) {
        Some(s) => Ok(objects
            .string(s, verne_index::MAX_STRING_CHARS)?
            .map(|s| s.text)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod thread_tests {
    #![allow(clippy::unwrap_used)]

    use verne_hprof::{BasicType, Value};

    use super::{ThreadState, thread_attributes};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_LOADER, C_OBJECT, C_THREAD, TestHeap};

    #[test]
    fn states_are_read_as_the_jdk_reads_them() {
        assert_eq!(ThreadState::of_status(0), ThreadState::New);
        assert_eq!(ThreadState::of_status(0x0005), ThreadState::Runnable);
        assert_eq!(ThreadState::of_status(0x0401), ThreadState::Blocked);
        assert_eq!(ThreadState::of_status(0x0191), ThreadState::Waiting);
        assert_eq!(ThreadState::of_status(0x01a1), ThreadState::TimedWaiting);
        assert_eq!(ThreadState::of_status(0x0002), ThreadState::Terminated);
        assert_eq!(ThreadState::of_status(0x0001), ThreadState::Runnable);
        for s in [ThreadState::New, ThreadState::TimedWaiting] {
            assert_eq!(serde_json::to_value(s).unwrap(), s.name());
        }
    }

    #[test]
    fn attributes_of_both_thread_layouts() {
        // Before JDK 19: the fields are the thread's.
        let mut h = TestHeap::new();
        h.set_fields(
            C_THREAD,
            &[
                ("tid", BasicType::Long),
                ("priority", BasicType::Int),
                ("daemon", BasicType::Boolean),
                ("threadStatus", BasicType::Int),
                ("contextClassLoader", BasicType::Object),
            ],
        );
        let loader = h.object(C_LOADER, &[0]);
        let t = h.typed_object(
            C_THREAD,
            &[
                Value::Long(7),
                Value::Int(5),
                Value::Boolean(true),
                Value::Int(0x0191),
                Value::Object(loader),
            ],
        );
        let bare = h.typed_object(
            C_THREAD,
            &[
                Value::Long(8),
                Value::Int(1),
                Value::Boolean(false),
                Value::Int(0),
                Value::Object(0),
            ],
        );
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let a = thread_attributes(&objects, built.id(t)).unwrap();
        assert_eq!(
            (a.tid, a.priority, a.daemon, a.state),
            (Some(7), Some(5), Some(true), Some(ThreadState::Waiting))
        );
        let l = a.context_class_loader.unwrap();
        assert_eq!((l.id, l.class), (built.id(loader), "java.lang.ClassLoader"));
        let b = thread_attributes(&objects, built.id(bare)).unwrap();
        assert_eq!(b.state, Some(ThreadState::New));
        assert_eq!(b.context_class_loader, None);

        // JDK 19 and later: daemon, priority and status in the holder.
        let mut h = TestHeap::new();
        let fh = h.typed_class(
            "java.lang.Thread$FieldHolder",
            C_OBJECT,
            &[
                ("priority", BasicType::Int),
                ("daemon", BasicType::Boolean),
                ("threadStatus", BasicType::Int),
            ],
        );
        h.set_fields(
            C_THREAD,
            &[
                ("tid", BasicType::Long),
                ("holder", BasicType::Object),
                ("contextClassLoader", BasicType::Object),
            ],
        );
        let holder = h.typed_object(
            fh,
            &[Value::Int(10), Value::Boolean(false), Value::Int(0x0005)],
        );
        let t = h.typed_object(
            C_THREAD,
            &[Value::Long(42), Value::Object(holder), Value::Object(0)],
        );
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let a = thread_attributes(&objects, built.id(t)).unwrap();
        assert_eq!(
            (a.tid, a.priority, a.daemon, a.state),
            (Some(42), Some(10), Some(false), Some(ThreadState::Runnable))
        );
        // Not a thread: nothing.
        let n = thread_attributes(&objects, built.id(holder)).unwrap();
        assert_eq!((n.tid, n.state), (None, None));
    }
}

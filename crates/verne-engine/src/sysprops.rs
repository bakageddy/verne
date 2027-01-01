//! The JVM's system properties (Eclipse MAT's `system_properties`): the entries of the
//! `Properties` that `java.lang.System` holds in its static `props` (or, in old JDKs,
//! `systemProperties`), read with the collection layouts (a `ConcurrentHashMap` inside it
//! from JDK 9, the `Hashtable` it extends before), sorted by key. Also the JVM's arguments,
//! which are in the heap only once something asked for them (`RuntimeMXBean`'s
//! `getInputArguments` keeps them in `sun.management.VMManagementImpl.vmArgs`).

use serde::Serialize;

use crate::contents::{CollectionContents, collection_contents};
use crate::inspect::ObjectBrief;
use crate::objects::{Objects, QueryError};
use crate::strings::{StringLayout, string_text};
use verne_hprof::BasicType;

/// Characters of each key and value read (MAT's labels are cut at 1,024).
pub const PROPERTY_CHARS: usize = 1024;

/// A class's static object field: the object's id, `None` when the class, the field or the
/// object is missing (or the field is null).
fn static_object(objects: &Objects<'_, '_>, class: &str, field: &str) -> Option<u32> {
    let view = objects.view;
    view.classes.by_name(class).find_map(|c| {
        let info = view.classes.get(c)?;
        let s = info.statics.iter().find(|s| {
            s.ty == BasicType::Object && view.strings.get(s.name_id) == Some(field.as_bytes())
        })?;
        objects.id_at(s.value).filter(|_| s.value != 0)
    })
}

/// One property: its key and value as text when they are strings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Property {
    /// The key's text, `None` when it is no string.
    pub key: Option<String>,
    /// The value's text, `None` when it is no string (or null).
    pub value: Option<String>,
    /// Whether both texts are whole (at most [`PROPERTY_CHARS`] characters are read).
    pub complete: bool,
    /// The key's and value's addresses (0: null).
    pub key_address: u64,
    pub value_address: u64,
}

/// The system properties.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemProperties<'v> {
    /// The `Properties` object.
    pub properties: ObjectBrief<'v>,
    /// The static field of `java.lang.System` it was found in.
    pub field: &'static str,
    /// The collection layout that read it.
    pub layout: &'static str,
    /// Its size as the collection records it.
    pub size: Option<i64>,
    /// Its entries by key (entries without a string key last).
    pub entries: Vec<Property>,
}

/// A string item's text, moved out of it.
fn text_of(item: crate::contents::ContentItem<'_>) -> Option<(String, bool)> {
    let s = item.object?.string?;
    Some((s.text, s.complete))
}

/// The properties, or `None` when the dump has no `java.lang.System` with a readable
/// `props` (or `systemProperties`) map.
pub fn system_properties<'v>(
    objects: &Objects<'v, '_>,
) -> Result<Option<SystemProperties<'v>>, QueryError> {
    let Some((id, field)) = ["props", "systemProperties"]
        .into_iter()
        .find_map(|f| static_object(objects, "java.lang.System", f).map(|id| (id, f)))
    else {
        return Ok(None);
    };
    let Ok(CollectionContents {
        collection,
        layout,
        size,
        members,
        ..
    }) = collection_contents(objects, id, 0, usize::MAX, PROPERTY_CHARS)?
    else {
        return Ok(None);
    };
    let mut entries: Vec<Property> = members
        .into_iter()
        .map(|e| {
            let key_address = e.key.as_ref().map_or(0, |k| k.address);
            let value_address = e.value.address;
            let key = e.key.and_then(text_of);
            let value = text_of(e.value);
            let complete = key.as_ref().is_none_or(|k| k.1) && value.as_ref().is_none_or(|v| v.1);
            Property {
                key: key.map(|k| k.0),
                value: value.map(|v| v.0),
                complete,
                key_address,
                value_address,
            }
        })
        .collect();
    entries.sort_by(|a, b| match (&a.key, &b.key) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    Ok(Some(SystemProperties {
        properties: collection,
        field,
        layout,
        size,
        entries,
    }))
}

/// What the heap tells of the JVM that wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct JvmInfo {
    /// `java.version`, `java.vm.name`, `java.vm.version` and `java.vendor` from the system
    /// properties (`None` when missing).
    pub java_version: Option<String>,
    pub vm_name: Option<String>,
    pub vm_version: Option<String>,
    pub vendor: Option<String>,
    /// `sun.java.command`: the main class or jar and the program's arguments.
    pub command: Option<String>,
    /// The JVM's own arguments (`-Xmx…`, `-D…`), `None` when nothing in the JVM had asked
    /// for them before the dump.
    pub arguments: Option<Vec<String>>,
}

/// The JVM's version and arguments, from the system properties and the arguments the
/// management classes keep.
pub fn jvm_info(objects: &Objects<'_, '_>) -> Result<JvmInfo, QueryError> {
    let mut info = JvmInfo::default();
    if let Some(p) = system_properties(objects)? {
        for e in p.entries {
            let slot = match e.key.as_deref() {
                Some("java.version") => &mut info.java_version,
                Some("java.vm.name") => &mut info.vm_name,
                Some("java.vm.version") => &mut info.vm_version,
                Some("java.vendor") => &mut info.vendor,
                Some("sun.java.command") => &mut info.command,
                _ => continue,
            };
            *slot = e.value;
        }
    }
    info.arguments = vm_arguments(objects)?;
    Ok(info)
}

/// `VMManagementImpl.vmArgs`, the list `RuntimeMXBean.getInputArguments` returns, read once
/// and kept by the JVM.
fn vm_arguments(objects: &Objects<'_, '_>) -> Result<Option<Vec<String>>, QueryError> {
    let view = objects.view;
    let Some(layout) = StringLayout::of(view) else {
        return Ok(None);
    };
    let Some(class) = view
        .classes
        .by_name("sun.management.VMManagementImpl")
        .next()
    else {
        return Ok(None);
    };
    let Some(field) = crate::fields::nearest_field(view, class, "vmArgs") else {
        return Ok(None);
    };
    // The class has one instance, which `ManagementFactoryHelper.jvm` holds; failing that,
    // the class's instances are looked for (one pass over the object table).
    let owners = match static_object(objects, "sun.management.ManagementFactoryHelper", "jvm") {
        Some(id) if view.class_of(id) == Some(class) => vec![id],
        _ => crate::instances::instances_of(view, class, false),
    };
    let mut list = None;
    let mut buf = Vec::new();
    for id in owners {
        let o = objects.read(id, 0, &mut buf)?;
        if let crate::objects::Body::Instance(f) = o.body
            && let Some(verne_hprof::Value::Object(a)) = field.value(f.data(), view.layout.id_size)
            && a != 0
        {
            list = objects.id_at(a);
            break;
        }
    }
    let Some(list) = list else {
        return Ok(None);
    };
    let Ok(c) = collection_contents(objects, list, 0, usize::MAX, 0)? else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(c.members.len());
    for m in c.members {
        if let Some(o) = m.value.object
            && let Some((t, _, _)) = string_text(objects, &layout, o.id, PROPERTY_CHARS)?
        {
            out.push(t);
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::{BasicType, Value};

    use super::{jvm_info, system_properties};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, C_STRING, TestHeap};

    fn string(h: &mut TestHeap, text: &str) -> u64 {
        let a = h.byte_array(text.as_bytes());
        h.typed_object(C_STRING, &[Value::Object(a), Value::Byte(0)])
    }

    #[test]
    fn properties_of_a_hashtable_sorted_by_key() {
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[("value", BasicType::Object), ("coder", BasicType::Byte)],
        );
        let entry = h.typed_class(
            "java.util.Hashtable$Entry",
            C_OBJECT,
            &[
                ("hash", BasicType::Int),
                ("key", BasicType::Object),
                ("value", BasicType::Object),
                ("next", BasicType::Object),
            ],
        );
        let ht = h.typed_class(
            "java.util.Hashtable",
            C_OBJECT,
            &[("table", BasicType::Object), ("count", BasicType::Int)],
        );
        let props = h.typed_class("java.util.Properties", ht, &[]);
        let mut slots = Vec::new();
        for (k, v) in [
            ("java.version", "1.8.0"),
            ("a.b", "x"),
            ("java.vm.name", "VM"),
        ] {
            let (k, v) = (string(&mut h, k), string(&mut h, v));
            slots.push(h.typed_object(
                entry,
                &[
                    Value::Int(0),
                    Value::Object(k),
                    Value::Object(v),
                    Value::Object(0),
                ],
            ));
        }
        slots.push(0);
        let table = h.array(&slots);
        let p = h.typed_object(props, &[Value::Object(table), Value::Int(3)]);
        let system = h.typed_class("java.lang.System", C_OBJECT, &[]);
        h.static_ref(system, "props", p);
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let s = system_properties(&objects).unwrap().unwrap();
        assert_eq!(
            (s.field, s.layout, s.size),
            ("props", "java.util.Hashtable", Some(3))
        );
        let keys: Vec<_> = s
            .entries
            .iter()
            .map(|e| e.key.as_deref().unwrap())
            .collect();
        assert_eq!(keys, ["a.b", "java.version", "java.vm.name"]);
        assert_eq!(s.entries[1].value.as_deref(), Some("1.8.0"));
        assert!(s.entries.iter().all(|e| e.complete));
        let j = jvm_info(&objects).unwrap();
        assert_eq!(j.java_version.as_deref(), Some("1.8.0"));
        assert_eq!(j.vm_name.as_deref(), Some("VM"));
        assert_eq!((j.vendor, j.arguments), (None, None));
    }

    #[test]
    fn no_system_class_no_properties() {
        let h = TestHeap::new();
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        assert_eq!(system_properties(&objects).unwrap(), None);
    }
}

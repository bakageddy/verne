//! Class loaders (Eclipse MAT's "Class Loader Explorer") and classes several loaders define
//! ("Duplicate Classes").
//!
//! The loaders are the loaders of every class (the bootstrap loader appears as the synthetic
//! system class loader object the index adds, as MAT does) and every instance of
//! `java.lang.ClassLoader` and its subclasses, even one that defined no class. For each: its
//! `parent` and `name` fields (read from the dump), the classes it defined, how many objects
//! of those classes there are (reachable ones with the full stage, as the histogram) and
//! their shallow bytes, and its retained size.
//!
//! Memory: a row per loader and a loader per class.

use std::collections::HashMap;

use serde::Serialize;
use verne_hprof::Value;
use verne_index::HeapView as IndexView;

use crate::inspect::{ObjectBrief, brief};
use crate::objects::{Body, Objects, QueryError};
use crate::sets::{ObjectSet, class_loader};

/// One class loader.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoaderRow<'v> {
    pub loader: ObjectBrief<'v>,
    /// Its `name` field, when it has one (JDK 9 and later).
    pub name: Option<String>,
    /// Its `parent` field's object, when set.
    pub parent: Option<u32>,
    /// Classes it defined.
    pub classes: u64,
    /// Objects of those classes, and their shallow bytes.
    pub instances: u64,
    pub instances_shallow_bytes: u64,
}

/// The class loaders, most instances first.
pub fn class_loaders<'v>(objects: &Objects<'v, '_>) -> Result<Vec<LoaderRow<'v>>, QueryError> {
    let view = objects.view;
    let nc = u32::try_from(view.classes.len()).unwrap_or(u32::MAX);
    let mut rows: HashMap<u32, [u64; 3]> = HashMap::new();
    for c in 0..nc {
        let Some(l) = class_loader(view, c) else {
            continue;
        };
        let e = rows.entry(l).or_default();
        let (n, s) = class_counts(view, c);
        e[0] += 1;
        e[1] += n;
        e[2] += s;
    }
    // Loader instances that defined nothing.
    let loader_classes = crate::instances::classes_named(view, "java.lang.ClassLoader", true);
    for id in &ObjectSet::instances_of(view, &loader_classes, false) {
        rows.entry(id).or_default();
    }
    let mut out = Vec::with_capacity(rows.len());
    for (l, [classes, instances, shallow]) in rows {
        let (name, parent) = name_and_parent(objects, l)?;
        out.push(LoaderRow {
            loader: brief(objects, l, 0)?,
            name,
            parent,
            classes,
            instances,
            instances_shallow_bytes: shallow,
        });
    }
    out.sort_by(|x, y| {
        y.instances
            .cmp(&x.instances)
            .then(y.classes.cmp(&x.classes))
            .then(x.loader.id.cmp(&y.loader.id))
    });
    Ok(out)
}

/// Objects and shallow bytes of a class, as the histogram counts them.
fn class_counts(view: &IndexView<'_>, c: u32) -> (u64, u64) {
    match view.full.as_ref() {
        Some(f) => f
            .reachable_histogram
            .get(c as usize)
            .map_or((0, 0), |h| (h[0], h[1])),
        None => (view.histogram.instances(c), view.histogram.shallow_bytes(c)),
    }
}

/// A loader's `name` (a string) and `parent` fields, if it has them.
fn name_and_parent(
    objects: &Objects<'_, '_>,
    loader: u32,
) -> Result<(Option<String>, Option<u32>), QueryError> {
    if loader < objects.view.address_index.class_count() {
        return Ok((None, None));
    }
    let mut buf = Vec::new();
    let Ok(o) = objects.read(loader, 0, &mut buf) else {
        // The synthetic system class loader has no record in the dump.
        return Ok((None, None));
    };
    let Body::Instance(fields) = o.body else {
        return Ok((None, None));
    };
    let (mut name, mut parent) = (0u64, 0u64);
    for f in fields {
        if objects.class_name(f.declared_in) != "java.lang.ClassLoader" {
            continue;
        }
        match (f.name, f.value) {
            (b"name", Value::Object(a)) => name = a,
            (b"parent", Value::Object(a)) => parent = a,
            _ => {}
        }
    }
    let name = match objects.id_at(name) {
        Some(s) => objects
            .string(s, verne_index::MAX_STRING_CHARS)?
            .map(|s| s.text),
        None => None,
    };
    Ok((name, objects.id_at(parent)))
}

/// One definition of a duplicated class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClassDefinition<'v> {
    pub class_id: u32,
    /// The loader that defined it, and the loader's class.
    pub loader: Option<u32>,
    pub loader_class: &'v str,
    /// Objects of this definition, as the histogram counts them.
    pub instances: u64,
}

/// A class name several loaders define.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateClass<'v> {
    pub name: &'v str,
    /// Its definitions, in class id order.
    pub definitions: Vec<ClassDefinition<'v>>,
}

/// Class names defined more than once, most definitions first.
pub fn duplicate_classes<'v>(view: &IndexView<'v>) -> Vec<DuplicateClass<'v>> {
    let nc = u32::try_from(view.classes.len()).unwrap_or(u32::MAX);
    let mut by_name: HashMap<&'v str, Vec<u32>> = HashMap::new();
    for c in 0..nc {
        if let Some(i) = view.classes.get(c) {
            by_name.entry(i.name.as_str()).or_default().push(c);
        }
    }
    let mut out: Vec<DuplicateClass<'v>> = by_name
        .into_iter()
        .filter(|(_, cs)| cs.len() > 1)
        .map(|(name, cs)| DuplicateClass {
            name,
            definitions: cs
                .into_iter()
                .map(|c| {
                    let loader = class_loader(view, c);
                    ClassDefinition {
                        class_id: c,
                        loader,
                        loader_class: loader
                            .and_then(|l| view.class_of(l))
                            .and_then(|lc| view.classes.get(lc))
                            .map_or("?", |i| i.name.as_str()),
                        instances: class_counts(view, c).0,
                    }
                })
                .collect(),
        })
        .collect();
    out.sort_by(|x, y| {
        y.definitions
            .len()
            .cmp(&x.definitions.len())
            .then(x.name.cmp(y.name))
    });
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::GcRootKind;

    use super::{class_loaders, duplicate_classes};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_LOADER, C_OBJECT, TestHeap};

    #[test]
    fn loaders_parents_and_duplicates() {
        let mut h = TestHeap::new();
        let app_class = h.class("com.example.AppLoader", C_LOADER, &[]);
        let parent = h.object(app_class, &[0]);
        let app = h.object(app_class, &[parent]);
        let idle = h.object(app_class, &[0]);
        let a = h.class("com.example.Dup", C_OBJECT, &[]);
        let b = h.class("com.example.Dup", C_OBJECT, &[]);
        h.set_loader(a, app);
        h.set_loader(b, parent);
        let x = h.object(a, &[]);
        let y = h.object(b, &[]);
        let z = h.object(b, &[]);
        for r in [app, idle, x, y, z] {
            h.root(GcRootKind::JniGlobal, r);
        }
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let rows = class_loaders(&objects).unwrap();
        let row = |addr: u64| rows.iter().find(|r| r.loader.id == built.id(addr)).unwrap();
        assert_eq!((row(app).classes, row(app).instances), (1, 1));
        assert_eq!(row(app).parent, Some(built.id(parent)));
        assert_eq!((row(parent).classes, row(parent).instances), (1, 2));
        assert_eq!((row(idle).classes, row(idle).parent), (0, None));
        // The bootstrap classes' loader: every other class.
        assert!(rows.iter().any(|r| r.classes > 2));
        let d = duplicate_classes(&v);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "com.example.Dup");
        let loaders: Vec<Option<u32>> = d[0].definitions.iter().map(|x| x.loader).collect();
        assert_eq!(loaders, [Some(built.id(app)), Some(built.id(parent))]);
        assert_eq!(d[0].definitions[1].instances, 2);
        assert_eq!(d[0].definitions[0].loader_class, "com.example.AppLoader");
    }
}

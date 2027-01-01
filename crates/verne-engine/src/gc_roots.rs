//! The GC roots by kind, then by class (Eclipse MAT's "GC Roots" view): how many root records
//! and distinct objects each kind has, and their shallow and retained sizes. Thread-scoped
//! roots (Java frames, JNI locals, native stacks, thread blocks), which the index models as
//! references from their thread object, count under their kinds too.
//!
//! Retained sizes are each object's own added up (so an object that another root of the same
//! row dominates counts twice); `None` without the full stage.
//!
//! Memory: the root records' objects sorted per kind (one entry per record, thousands to a
//! few million), and a row per class with roots.

use std::collections::HashMap;

use serde::Serialize;
use verne_hprof::GcRootKind;
use verne_index::HeapView as IndexView;

use crate::analyze::SerialFrames;
use crate::objects::QueryError;
use crate::report::{Frame, ThreadNames};
use crate::sets::ObjectSet;
use crate::view::Stacks;

/// The roots of one class within a kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootClassRow<'v> {
    pub class_id: u32,
    pub class: &'v str,
    /// Distinct objects.
    pub objects: u64,
    pub shallow_bytes: u64,
    pub retained_bytes: Option<u64>,
}

/// The roots of one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootKindRow<'v> {
    pub kind: &'static str,
    /// Whether a root of this kind belongs to a thread ([`thread_scoped`]).
    pub thread_scoped: bool,
    /// Root records of this kind.
    pub records: u64,
    /// Distinct objects they hold.
    pub objects: u64,
    pub shallow_bytes: u64,
    pub retained_bytes: Option<u64>,
    /// By class, most objects first.
    pub classes: Vec<RootClassRow<'v>>,
}

/// Every GC root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GcRoots<'v> {
    /// Root records, thread-scoped ones included.
    pub records: u64,
    /// Distinct objects held by a root of any kind.
    pub objects: u64,
    /// Root records whose object is not in the dump, and thread-scoped ones whose thread is
    /// not (both dropped, as MAT drops them).
    pub missing_objects: u64,
    pub lost_thread_locals: u64,
    /// Sticky-class roots added because the dump had none.
    pub synthesized_sticky_classes: u64,
    /// By kind, most objects first.
    pub kinds: Vec<RootKindRow<'v>>,
}

/// The root objects of each kind, sorted and distinct, with the record counts.
fn by_kind(view: &IndexView<'_>) -> HashMap<GcRootKind, (u64, Vec<u32>)> {
    let mut m: HashMap<GcRootKind, (u64, Vec<u32>)> = HashMap::new();
    let roots = view.roots;
    let all = roots
        .entries
        .iter()
        .map(|r| (r.kind, r.object))
        .chain(roots.thread_locals.iter().map(|r| (r.kind, r.object)));
    for (kind, object) in all {
        let e = m.entry(kind).or_default();
        e.0 += 1;
        e.1.push(object);
    }
    for e in m.values_mut() {
        e.1.sort_unstable();
        e.1.dedup();
    }
    m
}

/// The GC roots by kind and class.
pub fn gc_roots<'v>(view: &IndexView<'v>) -> GcRoots<'v> {
    let full = view.full.as_ref();
    let retained = |id: u32| full.map(|f| f.retained.get(id as usize).copied().unwrap_or(0));
    let mut distinct: Vec<u32> = Vec::new();
    let mut kinds: Vec<RootKindRow<'v>> = by_kind(view)
        .into_iter()
        .map(|(kind, (records, objects))| {
            let mut classes: HashMap<u32, RootClassRow<'v>> = HashMap::new();
            for &id in &objects {
                let Some(c) = view.class_of(id) else { continue };
                let row = classes.entry(c).or_insert_with(|| RootClassRow {
                    class_id: c,
                    class: view.classes.get(c).map_or("?", |i| i.name.as_str()),
                    objects: 0,
                    shallow_bytes: 0,
                    retained_bytes: full.map(|_| 0),
                });
                row.objects += 1;
                row.shallow_bytes += view.shallow_of(id).unwrap_or(0);
                if let (Some(r), Some(x)) = (row.retained_bytes.as_mut(), retained(id)) {
                    *r += x;
                }
            }
            distinct.extend_from_slice(&objects);
            let mut classes: Vec<RootClassRow<'v>> = classes.into_values().collect();
            classes.sort_by(|x, y| {
                y.objects
                    .cmp(&x.objects)
                    .then(y.shallow_bytes.cmp(&x.shallow_bytes))
                    .then(x.class.cmp(y.class))
                    .then(x.class_id.cmp(&y.class_id))
            });
            RootKindRow {
                kind: kind.name(),
                thread_scoped: thread_scoped(kind),
                records,
                objects: objects.len() as u64,
                shallow_bytes: classes.iter().map(|c| c.shallow_bytes).sum(),
                retained_bytes: full.map(|_| classes.iter().filter_map(|c| c.retained_bytes).sum()),
                classes,
            }
        })
        .collect();
    kinds.sort_by(|x, y| y.objects.cmp(&x.objects).then(x.kind.cmp(y.kind)));
    distinct.sort_unstable();
    distinct.dedup();
    let roots = view.roots;
    GcRoots {
        records: (roots.entries.len() + roots.thread_locals.len()) as u64,
        objects: distinct.len() as u64,
        missing_objects: roots.missing_objects,
        lost_thread_locals: roots.lost_thread_locals,
        synthesized_sticky_classes: roots.synthesized_sticky_classes,
        kinds,
    }
}

/// Whether roots of `kind` belong to a thread: a Java frame's local, a JNI local, a native
/// stack's or a thread block's object, or the thread object itself.
pub const fn thread_scoped(kind: GcRootKind) -> bool {
    matches!(
        kind,
        GcRootKind::JavaFrame
            | GcRootKind::JniLocal
            | GcRootKind::NativeStack
            | GcRootKind::ThreadBlock
            | GcRootKind::ThreadObject
    )
}

/// A root record of a thread-scoped kind: the object it holds, its thread and frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThreadRoot<'a> {
    /// The object held.
    pub object: u32,
    /// The thread object (the object itself for a thread-object root); `None` when the
    /// record's thread serial names no thread object of the dump.
    pub thread: Option<u32>,
    /// The thread's name, when it could be read.
    pub thread_name: Option<&'a str>,
    /// The frame number in the thread's stack (0 = innermost), for the kinds that have one.
    pub frame_depth: Option<u32>,
    /// That frame, when the dump has the thread's stack trace.
    pub frame: Option<Frame<'a>>,
}

/// A record: (object, thread, thread serial, frame depth).
type Held = (u32, Option<u32>, Option<u32>, Option<u32>);

/// The records of thread-scoped `kind` holding each of `objects`, in the order of `objects`,
/// then of the file; identical records once. Empty for kinds that are not thread-scoped.
/// Cost: one pass over the root records.
pub fn thread_roots<'a>(
    view: &IndexView<'_>,
    stacks: Option<Stacks<'a>>,
    names: Option<&'a ThreadNames>,
    kind: GcRootKind,
    objects: &[u32],
) -> Vec<ThreadRoot<'a>> {
    if !thread_scoped(kind) || objects.is_empty() {
        return Vec::new();
    }
    let frames = stacks.map(SerialFrames::new);
    let roots = view.roots;
    let wanted: std::collections::HashSet<u32> = objects.iter().copied().collect();
    // Every record of the kind on one of `objects`.
    let mut found: Vec<Held> = Vec::new();
    for r in &roots.thread_locals {
        if r.kind == kind && wanted.contains(&r.object) {
            found.push((r.object, Some(r.thread), Some(r.thread_serial), r.frame));
        }
    }
    for r in &roots.entries {
        if r.kind == kind && wanted.contains(&r.object) {
            let thread = (kind == GcRootKind::ThreadObject).then_some(r.object);
            found.push((r.object, thread, r.thread_serial, r.frame));
        }
    }
    let position: HashMap<u32, usize> = objects.iter().enumerate().map(|(i, &o)| (o, i)).collect();
    // Stable: records of one object stay in file order (thread locals first).
    found.sort_by_key(|f| position.get(&f.0).copied().unwrap_or(usize::MAX));
    found.dedup();
    found
        .into_iter()
        .map(|(object, thread, serial, frame_depth)| ThreadRoot {
            object,
            thread,
            thread_name: thread.and_then(|t| names.and_then(|n| n.get(t))),
            frame_depth,
            frame: match (&frames, serial, frame_depth) {
                (Some(f), Some(s), Some(d)) => f.frame(s, d),
                _ => None,
            },
        })
        .collect()
}

/// The kind named `kind` ([`GcRootKind::name`]).
pub fn root_kind(kind: &str) -> Result<GcRootKind, QueryError> {
    GcRootKind::ALL
        .into_iter()
        .find(|k| k.name() == kind)
        .ok_or_else(|| QueryError::BadPattern {
            pattern: kind.to_owned(),
            reason: format!(
                "not a GC root kind; one of {}",
                GcRootKind::ALL.map(GcRootKind::name).join(", ")
            ),
        })
}

/// The distinct objects roots of `kind` hold (by its name, as [`GcRootKind::name`]).
pub fn root_objects(view: &IndexView<'_>, kind: &str) -> Result<ObjectSet, QueryError> {
    let kind = root_kind(kind)?;
    let objects = by_kind(view).remove(&kind).map_or_default(|e| e.1);
    ObjectSet::from_ids(view.objects, objects)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::GcRootKind;

    use super::{gc_roots, root_objects, thread_roots};
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn roots_by_kind_and_class() {
        let mut h = TestHeap::new();
        let item = h.class("com.example.Item", C_OBJECT, &["next"]);
        let b = h.object(item, &[0]);
        let a = h.object(item, &[b]);
        h.root(GcRootKind::JniGlobal, a);
        h.root(GcRootKind::JniGlobal, a);
        h.root(GcRootKind::JniGlobal, b);
        h.thread(1);
        h.local(1, b);
        let built = h.build();
        let v = built.view();
        let r = gc_roots(&v);
        let jni = r.kinds.iter().find(|k| k.kind == "jni_global").unwrap();
        assert_eq!((jni.records, jni.objects), (3, 2));
        assert_eq!(jni.classes[0].class, "com.example.Item");
        let f = v.full.as_ref().unwrap();
        let (ia, ib) = (built.id(a), built.id(b));
        assert_eq!(
            jni.retained_bytes,
            Some(f.retained[ia as usize] + f.retained[ib as usize])
        );
        let frame = r.kinds.iter().find(|k| k.kind == "java_frame").unwrap();
        assert_eq!(frame.objects, 1);
        assert!(r.kinds.iter().any(|k| k.kind == "thread_object"));
        assert_eq!(
            root_objects(&v, "java_frame")
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            [ib]
        );
        assert!(root_objects(&v, "nope").is_err());
        assert!(!jni.thread_scoped && frame.thread_scoped);
        let held = thread_roots(&v, None, None, GcRootKind::JavaFrame, &[ib, ia]);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].object, ib);
        let t = held[0].thread.unwrap();
        assert!(
            r.kinds
                .iter()
                .any(|k| k.kind == "thread_object" && k.thread_scoped)
        );
        let own = thread_roots(&v, None, None, GcRootKind::ThreadObject, &[t]);
        assert_eq!(own[0].thread, Some(t));
        assert_eq!(
            thread_roots(&v, None, None, GcRootKind::JniGlobal, &[ia]),
            []
        );
        let g = gc_roots(&built.graph_view());
        assert!(g.kinds.iter().all(|k| k.retained_bytes.is_none()));
        assert_eq!(g.objects, r.objects);
    }
}

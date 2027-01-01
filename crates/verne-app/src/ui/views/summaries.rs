//! The views over one engine summary each: their build functions (run on the background
//! executor) and their `open` functions for the registry.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{App, Entity, Window};
use verne_engine::{class_loaders, duplicate_classes, gc_roots, root_objects};
use verne_index::HeapView as IndexView;

use crate::adapter::Heap;
use crate::format::group_digits;
use crate::records::{Kids, Name, ObjCol, Rec, Records, Val};
use crate::ui::body::{AnyBody, DumpState};
use crate::ui::registry::Arg;
use crate::ui::style::Kind;
use crate::ui::views::summary::{Built, open_with};
use crate::ui::vtable::{ColumnSpec, Target};

/// The most objects a GC root row lists when expanded (the roots of one kind and class).
pub(crate) const ROOT_OBJECTS_MAX: usize = 100_000;

fn class_target(c: u32) -> Target {
    Target {
        object: c,
        class: Some(c),
    }
}

fn object_target(v: &IndexView<'_>, id: u32) -> Target {
    Target {
        object: id,
        class: v.class_of(id),
    }
}

fn index(recs: &[Rec]) -> u32 {
    u32::try_from(recs.len()).unwrap_or(u32::MAX)
}

fn sizes_columns(first: &'static str) -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::name(first, 380.),
        ColumnSpec::number("Objects", 110.),
        ColumnSpec::number("Shallow bytes", 140.),
        ColumnSpec::number("Retained bytes", 150.),
        ColumnSpec::share("% of reachable", 150.),
    ]
}

fn sizes(objects: u64, shallow: u64, retained: Option<u64>) -> Vec<Val> {
    vec![
        Val::Num(objects),
        Val::Num(shallow),
        Val::Maybe(retained),
        retained.map_or(Val::Blank, Val::Share),
    ]
}

fn run<T>(
    heap: &Arc<Heap>,
    f: impl FnOnce(&IndexView<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let v = heap.session.index().map_err(|e| e.to_string())?;
    f(&v)
}

// ---- GC roots ----

pub(crate) fn open_gc_roots(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_with(s, arg, "Reading the GC roots", build_gc_roots, cx)
}

/// Kind, then class, then the objects (read when a class row is expanded).
fn build_gc_roots(heap: &Arc<Heap>, _: Arg) -> Result<Built, String> {
    let total = heap.reachable_bytes();
    run(heap, |v| {
        let r = gc_roots(v);
        let mut recs = Vec::new();
        let mut top = Vec::new();
        for k in &r.kinds {
            let kind_rec = index(&recs) + u32::try_from(k.classes.len()).unwrap_or(0);
            let mut kids = Vec::with_capacity(k.classes.len());
            for c in &k.classes {
                kids.push(index(&recs));
                let (kind, class) = (k.kind, c.class_id);
                let read: crate::records::ReadObjects = Arc::new(move |h: &Heap| {
                    h.session.index().map_or_else(
                        |_| Vec::new(),
                        |v| {
                            root_objects(&v, kind).map_or_else(
                                |_| Vec::new(),
                                |set| {
                                    set.iter()
                                        .filter(|&id| v.class_of(id) == Some(class))
                                        .take(ROOT_OBJECTS_MAX)
                                        .collect()
                                },
                            )
                        },
                    )
                });
                recs.push(
                    Rec::new(
                        Name::Class(c.class_id),
                        Some(Kind::Class),
                        sizes(c.objects, c.shallow_bytes, c.retained_bytes),
                    )
                    .target(Some(class_target(c.class_id)))
                    .kids(Kids::Read {
                        count: c.objects,
                        read,
                    }),
                );
            }
            debug_assert_eq!(kind_rec, index(&recs));
            top.push(index(&recs));
            recs.push(
                Rec::new(
                    Name::Text(k.kind.into()),
                    Some(Kind::GcRoot),
                    sizes(k.objects, k.shallow_bytes, k.retained_bytes),
                )
                .kids(Kids::Recs(kids.into())),
            );
        }
        let status = format!(
            "{} root records hold {} distinct objects in {} kinds",
            group_digits(r.records),
            group_digits(r.objects),
            r.kinds.len()
        );
        let cols = vec![
            ObjCol::Blank,
            ObjCol::Shallow,
            ObjCol::Retained,
            ObjCol::Share,
        ];
        Ok(Built {
            records: Records::new(
                heap.clone(),
                sizes_columns("GC root kind, class, object"),
                cols,
                recs,
                top,
                total,
            ),
            status,
            default_action: None,
        })
    })
}

// ---- class loaders ----

pub(crate) fn open_class_loaders(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_with(s, arg, "Reading the class loaders", build_class_loaders, cx)
}

fn build_class_loaders(heap: &Arc<Heap>, _: Arg) -> Result<Built, String> {
    let rows = heap
        .with(|q| {
            class_loaders(&q.objects).map(|rows| {
                rows.into_iter()
                    .map(|l| {
                        Rec::new(
                            Name::Object(l.loader.id),
                            Some(Kind::ClassLoader),
                            vec![
                                Val::Text(l.name.unwrap_or_default().into()),
                                Val::Num(l.classes),
                                Val::Num(l.instances),
                                Val::Num(l.instances_shallow_bytes),
                            ],
                        )
                        .target(Some(object_target(q.index, l.loader.id)))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let status = format!("{} class loaders", rows.len());
    let cols = vec![
        ColumnSpec::name("Class loader", 380.),
        ColumnSpec::text("Name", 180.),
        ColumnSpec::number("Classes", 100.),
        ColumnSpec::number("Instances", 120.),
        ColumnSpec::number("Shallow bytes of instances", 200.),
    ];
    Ok(Built {
        records: Records::list(heap.clone(), cols, rows, 0),
        status,
        default_action: None,
    })
}

// ---- duplicate classes ----

pub(crate) fn open_duplicate_classes(
    s: &Entity<DumpState>,
    arg: Arg,
    _: &mut Window,
    cx: &mut App,
) -> Rc<dyn AnyBody> {
    open_with(
        s,
        arg,
        "Finding classes defined more than once",
        build_duplicate_classes,
        cx,
    )
}

/// Each class name several loaders define, then each definition with its loader.
fn build_duplicate_classes(heap: &Arc<Heap>, _: Arg) -> Result<Built, String> {
    run(heap, |v| {
        let dups = duplicate_classes(v);
        let mut recs = Vec::new();
        let mut top = Vec::new();
        for d in &dups {
            let mut kids = Vec::with_capacity(d.definitions.len());
            for def in &d.definitions {
                kids.push(index(&recs));
                let by = match (def.loader, def.loader.and_then(|l| v.address_of(l))) {
                    (Some(_), Some(a)) => format!("{} @ {a:#x}", def.loader_class),
                    _ => "the bootstrap loader".to_owned(),
                };
                recs.push(
                    Rec::new(
                        Name::Class(def.class_id),
                        Some(Kind::Class),
                        vec![Val::Text(by.into()), Val::Blank, Val::Num(def.instances)],
                    )
                    .target(Some(class_target(def.class_id))),
                );
            }
            let instances = d.definitions.iter().map(|x| x.instances).sum();
            top.push(index(&recs));
            recs.push(
                Rec::new(
                    Name::Text(d.name.to_owned().into()),
                    Some(Kind::Group),
                    vec![
                        Val::Blank,
                        Val::Num(d.definitions.len() as u64),
                        Val::Num(instances),
                    ],
                )
                .kids(Kids::Recs(kids.into())),
            );
        }
        let status = format!("{} class names defined more than once", dups.len());
        let cols = vec![
            ColumnSpec::name("Class name, definition", 420.),
            ColumnSpec::text("Defined by", 320.),
            ColumnSpec::number("Definitions", 110.),
            ColumnSpec::number("Instances", 120.),
        ];
        let obj = vec![ObjCol::Blank; 3];
        Ok(Built {
            records: Records::new(heap.clone(), cols, obj, recs, top, 0),
            status,
            default_action: None,
        })
    })
}

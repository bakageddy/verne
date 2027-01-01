//! The object panel's "Fields" tab: what [`verne_engine::inspect`] says about one object, as
//! rows. First the facts (class chain, dominator, GC roots, a thread's name; for a class, its
//! superclass, loader and instance fields), then the instance fields (declared class, name,
//! type, value) or a class's statics, then an array's elements, read a page at a time with
//! [`array_page`] so an array of any length costs what the rows on screen cost.
//!
//! Strings show at most [`STRING_CHARS`] characters. Values are only ever drawn: nothing here
//! logs or prints them.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::SharedString;
use verne_engine::{Dominator, InspectOptions, ValueView, array_page, inspect};
use verne_hprof::Value;

use crate::adapter::Heap;
use crate::objects::brief_label;
use crate::ui::paged::RowSource;
use crate::ui::vtable::{ColumnSpec, Row, Target};

/// Characters of a string value shown.
pub(crate) const STRING_CHARS: usize = 200;

/// What kind of row a row of the head is (the self-check counts them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    Fact,
    Field,
    Static,
    InstanceFieldDecl,
}

/// A formatted row of the head, with the object its value refers to.
#[derive(Debug)]
pub(crate) struct HeadRow {
    pub kind: RowKind,
    pub cells: Row,
    pub target: Option<u32>,
}

/// One object's fields and elements. Holds one formatted row per fact, field and static (a
/// class's count, not the heap's) and nothing per array element.
pub(crate) struct Fields {
    heap: Arc<Heap>,
    pub object: u32,
    pub head: Vec<HeadRow>,
    /// Elements of the array (0 for other objects).
    pub length: u64,
    pub element_type: &'static str,
    pub error: Option<String>,
}

pub(crate) fn primitive_text(v: Value) -> String {
    match v {
        Value::Object(a) => format!("{a:#x}"),
        Value::Boolean(b) => b.to_string(),
        Value::Char(c) => {
            let ch =
                char::from_u32(u32::from(c)).map_or_else(|| format!("\\u{c:04X}"), String::from);
            format!("'{ch}' ({c})")
        }
        Value::Float(f) => f.to_string(),
        Value::Double(d) => d.to_string(),
        Value::Byte(b) => b.to_string(),
        Value::Short(s) => s.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Long(l) => l.to_string(),
    }
}

/// The text of a value and the object it refers to.
fn value_text(v: &ValueView<'_>) -> (String, Option<u32>) {
    match v {
        ValueView::Primitive(p) => (primitive_text(*p), None),
        ValueView::Null => ("null".into(), None),
        ValueView::Object(b) => (brief_label(b), Some(b.id)),
        ValueView::Unresolved(a) => (format!("{a:#x} (not in the dump)"), None),
    }
}

fn row(cells: [String; 4]) -> Row {
    cells.map(SharedString::from).into()
}

impl Fields {
    /// Inspects `id` (on the background executor: it reads the object and its strings).
    #[allow(clippy::too_many_lines)] // one row per fact, in display order
    pub(crate) fn build(heap: Arc<Heap>, id: u32) -> Self {
        let mut me = Self {
            heap: heap.clone(),
            object: id,
            head: Vec::new(),
            length: 0,
            element_type: "",
            error: None,
        };
        let opts = InspectOptions {
            elements: 0,
            string_chars: STRING_CHARS,
        };
        let result = heap.with(|q| {
            let i = inspect(&q.objects, id, &opts)?;
            let mut rows = Vec::new();
            let mut fact = |k: &str, v: String, target: Option<u32>| {
                rows.push(HeadRow {
                    kind: RowKind::Fact,
                    cells: row([k.to_owned(), String::new(), v, String::new()]),
                    target,
                });
            };
            fact("object", brief_label(&i.object), None);
            fact(
                "class chain",
                i.class_chain.join(" \u{2192} "),
                Some(i.class_id),
            );
            if let Some(n) = &i.thread_name {
                fact("thread name", n.clone(), None);
            }
            if !i.gc_roots.is_empty() {
                fact("GC root", i.gc_roots.join(", "), None);
            }
            match &i.dominator {
                Some(Dominator::Root) => fact("dominator", "the root (a GC root)".into(), None),
                Some(Dominator::Object(b)) => fact("dominator", brief_label(b), Some(b.id)),
                Some(Dominator::Unreachable) => fact("dominator", "unreachable".into(), None),
                None => {}
            }
            if let Some(n) = i.retained_objects {
                fact("retained objects", crate::format::group_digits(n), None);
            }
            if let Some(c) = &i.class {
                match &c.superclass {
                    Some(s) => fact("superclass", brief_label(s), Some(s.id)),
                    None => fact("superclass", "none".into(), None),
                }
                match &c.class_loader {
                    Some(l) => fact("class loader", brief_label(l), Some(l.id)),
                    None => fact("class loader", "bootstrap".into(), None),
                }
                fact("instances", crate::format::group_digits(c.instances), None);
                fact(
                    "instance size",
                    format!("{} bytes", c.instance_shallow_bytes),
                    None,
                );
                for s in &c.statics {
                    let (v, t) = value_text(&s.value);
                    rows.push(HeadRow {
                        kind: RowKind::Static,
                        cells: row([
                            s.name.to_string(),
                            format!("static {}", s.ty.name()),
                            v,
                            s.declared_in.to_owned(),
                        ]),
                        target: t,
                    });
                }
                for d in &c.instance_fields {
                    rows.push(HeadRow {
                        kind: RowKind::InstanceFieldDecl,
                        cells: row([
                            d.name.to_string(),
                            d.ty.to_owned(),
                            "(declared for instances)".into(),
                            c.name.to_owned(),
                        ]),
                        target: None,
                    });
                }
            }
            for f in &i.fields {
                let (v, t) = value_text(&f.value);
                rows.push(HeadRow {
                    kind: RowKind::Field,
                    cells: row([
                        f.name.to_string(),
                        f.ty.name().to_owned(),
                        v,
                        f.declared_in.to_owned(),
                    ]),
                    target: t,
                });
            }
            let array = i.array.as_ref().map(|a| (a.length, a.element_type));
            Ok::<_, verne_engine::QueryError>((rows, array))
        });
        match result {
            Ok(Ok((rows, array))) => {
                me.head = rows;
                if let Some((length, ty)) = array {
                    me.length = length;
                    me.element_type = ty;
                }
            }
            Ok(Err(e)) | Err(e) => me.error = Some(e.to_string()),
        }
        me
    }

    /// Rows of the given kind, for the self-check.
    pub(crate) fn count(&self, kind: RowKind) -> usize {
        self.head.iter().filter(|r| r.kind == kind).count()
    }

    fn head_len(&self) -> u64 {
        self.head.len() as u64
    }
}

impl RowSource for Fields {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::mono("Name", 200.),
            ColumnSpec::mono("Type", 140.),
            ColumnSpec::text("Value", 360.).flexible(),
            ColumnSpec::text("Declared in", 260.),
        ]
    }

    fn row_count(&self) -> u64 {
        self.head_len() + self.length
    }

    /// Head rows from memory; element rows from one [`array_page`] read.
    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        let mut out: Vec<Row> = rows
            .clone()
            .take_while(|&r| r < self.head_len())
            .filter_map(|r| self.head.get(usize::try_from(r).ok()?))
            .map(|h| h.cells.clone())
            .collect();
        let from = rows.start.max(self.head_len());
        if from < rows.end {
            let offset = from - self.head_len();
            let limit = usize::try_from(rows.end - from).unwrap_or(usize::MAX);
            let page = self.heap.with(|q| {
                let a = array_page(&q.objects, self.object, offset, limit, STRING_CHARS).ok()??;
                Some(
                    a.elements
                        .iter()
                        .map(|e| {
                            let (v, _) = value_text(&e.value);
                            row([
                                format!("[{}]", e.index),
                                a.element_type.to_owned(),
                                v,
                                String::new(),
                            ])
                        })
                        .collect::<Vec<_>>(),
                )
            });
            match page {
                Ok(Some(rows)) => out.extend(rows),
                _ => out.extend((from..rows.end).map(|i| {
                    row([
                        format!("[{}]", i - self.head_len()),
                        String::new(),
                        "(cannot be read)".into(),
                        String::new(),
                    ])
                })),
            }
        }
        out
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        u32::try_from(row).ok()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        (u64::from(key) < self.row_count()).then_some(u64::from(key))
    }

    /// A row whose value is a reference stands for the object referred to; element rows read
    /// the element's id from the index's outbound list (the elements, after the class).
    fn target(&self, row: u64) -> Option<Target> {
        let id = if row < self.head_len() {
            self.head.get(usize::try_from(row).ok()?)?.target?
        } else {
            self.element_target(row - self.head_len())?
        };
        Some(Target {
            object: id,
            class: self.heap.class_of(id),
        })
    }
}

impl Fields {
    /// The object element `i` of an object array refers to, read from the dump (null and
    /// unresolved elements have none).
    fn element_target(&self, i: u64) -> Option<u32> {
        if self.element_type != "object" {
            return None;
        }
        self.heap
            .with(|q| {
                let a = array_page(&q.objects, self.object, i, 1, 0).ok()??;
                match a.elements.first().map(|e| &e.value) {
                    Some(ValueView::Object(b)) => Some(b.id),
                    _ => None,
                }
            })
            .ok()?
    }
}

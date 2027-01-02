//! The object panel's "Fields" tab: what [`verne_engine::inspect`] says about one object, as
//! rows. First the facts (class chain, dominator, GC roots, a thread's name; for a class, its
//! superclass, loader and instance fields), then the instance fields (declared class, name,
//! type, value) or a class's statics, then an array's elements, read a page at a time with
//! [`array_page`] so an array of any length costs what the rows on screen cost.
//!
//! Strings show at most [`STRING_CHARS`] characters. Values are only ever drawn: nothing here
//! logs or prints them.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use verne_engine::{Dominator, InspectOptions, ValueView, array_page, inspect};
use verne_hprof::Value;

use crate::adapter::Heap;
use crate::objects::brief_label;
use crate::remote::FromSpec;
use crate::remote::proto::RowsKind;
use crate::ui::paged::RowSource;
use crate::ui::vtable::{ColumnSpec, Row, SortKey, Target};

/// Objects with at most this many rows (fields, statics, elements) sort: the sort reads every
/// element once and holds 4 bytes a row. Longer arrays keep their order.
pub(crate) const SORT_MAX: u64 = 1_000_000;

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
    /// What the value column sorts by.
    pub value: RawValue,
}

/// A value as it sorts: nothing, a number, or an object (by class rank and address).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ValueKey {
    Missing,
    Num(i128),
    Name(u32, u64),
}

impl ValueKey {
    fn sort_key(self) -> SortKey {
        match self {
            Self::Missing => SortKey::Missing,
            Self::Num(n) => SortKey::Num(n),
            Self::Name(r, a) => SortKey::Name(r, a),
        }
    }
}

/// A value kept to sort by: no figure (a fact), a primitive, null, an object, an address not
/// in the dump.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RawValue {
    None,
    Primitive(Value),
    Null,
    Object(u32),
    Unresolved(u64),
}

impl RawValue {
    fn of(v: &ValueView<'_>) -> Self {
        match v {
            ValueView::Primitive(p) => Self::Primitive(*p),
            ValueView::Null => Self::Null,
            ValueView::Object(b) => Self::Object(b.id),
            ValueView::Unresolved(a) => Self::Unresolved(*a),
        }
    }

    fn key(self, heap: &Heap, v: &verne_index::HeapView<'_>) -> ValueKey {
        let float = |f: f64| match SortKey::float(f) {
            SortKey::Num(n) => ValueKey::Num(n),
            _ => ValueKey::Missing,
        };
        match self {
            Self::None | Self::Null => ValueKey::Missing,
            Self::Primitive(p) => match p {
                Value::Object(a) => ValueKey::Name(u32::MAX, a),
                Value::Boolean(b) => ValueKey::Num(i128::from(b)),
                Value::Char(c) => ValueKey::Num(i128::from(c)),
                Value::Float(f) => float(f64::from(f)),
                Value::Double(d) => float(d),
                Value::Byte(b) => ValueKey::Num(i128::from(b)),
                Value::Short(x) => ValueKey::Num(i128::from(x)),
                Value::Int(i) => ValueKey::Num(i128::from(i)),
                Value::Long(l) => ValueKey::Num(i128::from(l)),
            },
            Self::Object(id) => {
                let (r, a) = Heap::name_key(v, heap.class_ranks(), id);
                ValueKey::Name(r, a)
            }
            Self::Unresolved(a) => ValueKey::Name(u32::MAX, a),
        }
    }
}

/// One object's fields and elements. Holds one formatted row per fact, field and static (a
/// class's count, not the heap's) and nothing per array element.
pub(crate) struct Fields {
    heap: Arc<Heap>,
    pub object: u32,
    pub head: Arc<Vec<HeadRow>>,
    /// Elements of the array (0 for other objects).
    pub length: u64,
    pub element_type: &'static str,
    pub error: Option<String>,
    /// `(column, descending)` of [`Self::order`]; `None`: the inspector's order.
    sort: Option<(usize, bool)>,
    /// Sorted: the rows after the facts, by their row number in the inspector's order (the
    /// facts stay on top, in their order).
    order: Option<Vec<u32>>,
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
            head: Arc::default(),
            length: 0,
            element_type: "",
            error: None,
            sort: None,
            order: None,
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
                    value: RawValue::None,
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
                        value: RawValue::of(&s.value),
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
                        value: RawValue::None,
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
                    value: RawValue::of(&f.value),
                });
            }
            let array = i.array.as_ref().map(|a| (a.length, a.element_type));
            Ok::<_, verne_engine::QueryError>((rows, array))
        });
        match result {
            Ok(Ok((rows, array))) => {
                me.head = Arc::new(rows);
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

    /// The facts on top (never sorted).
    fn facts(&self) -> u64 {
        self.head
            .iter()
            .take_while(|r| r.kind == RowKind::Fact)
            .count() as u64
    }

    /// The row in the inspector's order that row `row` shows.
    fn orig(&self, row: u64) -> Option<u64> {
        match &self.order {
            None => Some(row),
            Some(_) if row < self.facts() => Some(row),
            Some(o) => o
                .get(usize::try_from(row - self.facts()).ok()?)
                .map(|&r| u64::from(r)),
        }
    }

    /// Rows `rows` in the inspector's order.
    fn fetch_orig(&self, rows: Range<u64>) -> Vec<Row> {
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

    /// The value keys of the array's elements `from..from + count` (one read).
    fn element_keys(&self, from: u64, count: u64) -> Vec<ValueKey> {
        let Ok(v) = self.heap.session.index() else {
            return Vec::new();
        };
        let limit = usize::try_from(count).unwrap_or(usize::MAX);
        self.heap
            .with(|q| {
                array_page(&q.objects, self.object, from, limit, 0)
                    .ok()
                    .flatten()
                    .map_or_default(|a| {
                        a.elements
                            .iter()
                            .map(|e| RawValue::of(&e.value).key(&self.heap, &v))
                            .collect()
                    })
            })
            .unwrap_or_default()
    }

    /// Row `r` (in the inspector's order) in text column `col` (name, type, declared in).
    fn text_of(&self, r: u64, col: usize) -> Option<&str> {
        match self.head.get(usize::try_from(r).ok()?) {
            Some(h) => h.cells.get(col).map(AsRef::as_ref),
            None if col == 1 => Some(self.element_type),
            None => Some(""),
        }
    }
}

impl Fields {
    /// The table's columns (the same for every object).
    pub(crate) fn column_specs() -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::mono("Name", 200.),
            ColumnSpec::mono("Type", 140.),
            ColumnSpec::text("Value", 360.).flexible(),
            ColumnSpec::text("Declared in", 260.),
        ]
    }
}

impl RowSource for Fields {
    fn columns(&self) -> Vec<ColumnSpec> {
        Self::column_specs()
    }

    fn row_count(&self) -> u64 {
        self.head_len() + self.length
    }

    /// Head rows from memory; element rows from one [`array_page`] read (one per row when
    /// sorted).
    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        if self.order.is_none() {
            return self.fetch_orig(rows);
        }
        rows.filter_map(|r| self.orig(r))
            .filter_map(|o| self.fetch_orig(o..o + 1).pop())
            .collect()
    }

    /// The row's number in the inspector's order.
    fn row_key(&self, row: u64) -> Option<u32> {
        u32::try_from(self.orig(row)?).ok()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        let k = u64::from(key);
        if k >= self.row_count() {
            return None;
        }
        match &self.order {
            Some(o) if k >= self.facts() => o
                .iter()
                .position(|&r| r == key)
                .map(|p| p as u64 + self.facts()),
            _ => Some(k),
        }
    }

    /// Every column, for objects of at most [`SORT_MAX`] rows.
    fn sortable(&self, col: usize) -> bool {
        col < 4 && self.row_count() <= SORT_MAX
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.sort
    }

    /// Facts have no key: they stay on top.
    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        if row < self.facts() {
            return None;
        }
        let r = self.orig(row)?;
        let head = self.head.get(usize::try_from(r).ok()?);
        Some(match (col, head) {
            (0, None) => SortKey::Num(i128::from(r - self.head_len())),
            (2, Some(h)) => {
                let v = self.heap.session.index().ok()?;
                h.value.key(&self.heap, &v).sort_key()
            }
            (2, None) => self
                .element_keys(r - self.head_len(), 1)
                .first()?
                .sort_key(),
            _ => SortKey::Text(self.text_of(r, col)?.to_owned()),
        })
    }

    /// The rows after the facts, sorted (ties by the inspector's order); elements by index
    /// in the name column, by value (one read of the array) in the value column.
    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        let (facts, head) = (self.facts(), self.head_len());
        let n = u32::try_from(self.row_count()).ok()?;
        let mut order: Vec<u32> = (u32::try_from(facts).ok()?..n).collect();
        let elem = |r: u32| u64::from(r).checked_sub(head);
        let cmp: Box<dyn Fn(u32, u32) -> Ordering> = match col {
            0 => Box::new(|a, b| match (elem(a), elem(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                // Elements (numbers) before fields (names), as the keys order.
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => self.text_of(a.into(), 0).cmp(&self.text_of(b.into(), 0)),
            }),
            2 => {
                let v = self.heap.session.index().ok()?;
                let head_keys: Vec<ValueKey> = self
                    .head
                    .iter()
                    .map(|h| h.value.key(&self.heap, &v))
                    .collect();
                let elements = if self.length > 0 {
                    self.element_keys(0, self.length)
                } else {
                    Vec::new()
                };
                let key = move |r: u32| match elem(r) {
                    Some(e) => elements
                        .get(usize::try_from(e).unwrap_or(usize::MAX))
                        .copied(),
                    None => head_keys.get(r as usize).copied(),
                };
                Box::new(move |a, b| key(a).cmp(&key(b)))
            }
            c => Box::new(move |a, b| self.text_of(a.into(), c).cmp(&self.text_of(b.into(), c))),
        };
        order.sort_by(|&a, &b| {
            let o = cmp(a, b);
            (if descending { o.reverse() } else { o }).then(a.cmp(&b))
        });
        drop(cmp);
        Some(Self {
            heap: self.heap.clone(),
            object: self.object,
            head: self.head.clone(),
            length: self.length,
            element_type: self.element_type,
            error: self.error.clone(),
            sort: Some((col, descending)),
            order: Some(order),
        })
    }

    /// A row whose value is a reference stands for the object referred to; element rows read
    /// the element's id from the index's outbound list (the elements, after the class).
    fn target(&self, row: u64) -> Option<Target> {
        let row = self.orig(row)?;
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

/// What the Fields tab says above the rows: the object's error, or what it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FieldsInfo {
    /// Why the object cannot be read.
    pub error: Option<String>,
    /// An array's element type (empty for other objects).
    pub element_type: String,
    /// An array's length.
    pub length: u64,
    pub fields: u64,
    pub statics: u64,
    /// Instance fields a class declares.
    pub declared: u64,
}

impl FromSpec for Fields {
    const KIND: RowsKind = RowsKind::Fields;
    /// The object.
    type Spec = u32;
    type Info = FieldsInfo;

    fn build(heap: &Arc<Heap>, id: &u32) -> Self {
        Fields::build(Arc::clone(heap), *id)
    }

    fn info(&self) -> FieldsInfo {
        let count = |k: RowKind| self.count(k) as u64;
        FieldsInfo {
            error: self.error.clone(),
            element_type: self.element_type.to_owned(),
            length: self.length,
            fields: count(RowKind::Field),
            statics: count(RowKind::Static),
            declared: count(RowKind::InstanceFieldDecl),
        }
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

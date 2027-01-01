//! Builders of the small tables: classes, roots, threads, frames, fields, summary. Each runs
//! once per process, on the table's first scan, over the decoded tables of the index.
//!
//! Copies: these build new Arrow arrays (the names and the rows are not stored as Arrow
//! columns in the index); at most a few megabytes, once.

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::arrow::array::{
    ArrayRef, BooleanArray, Int32Array, RecordBatch, RecordBatchOptions, StringArray, UInt32Array,
    UInt64Array,
};
use datafusion::arrow::datatypes::SchemaRef;
use verne_hprof::{BasicType, GcRootKind};
use verne_index::disk::Tables;

use crate::error::Error;
use crate::heap::Heap;

/// Named columns, put in the schema's order (columns the stage lacks are dropped).
struct Rows {
    cols: Vec<(&'static str, ArrayRef)>,
    len: usize,
}

impl Rows {
    fn new(len: usize) -> Self {
        Self {
            cols: Vec::new(),
            len,
        }
    }

    fn u32(mut self, name: &'static str, v: Vec<u32>) -> Self {
        self.cols.push((name, Arc::new(UInt32Array::from(v))));
        self
    }

    fn u32n(mut self, name: &'static str, v: Vec<Option<u32>>) -> Self {
        self.cols.push((name, Arc::new(UInt32Array::from(v))));
        self
    }

    fn u64(mut self, name: &'static str, v: Vec<u64>) -> Self {
        self.cols.push((name, Arc::new(UInt64Array::from(v))));
        self
    }

    fn u64n(mut self, name: &'static str, v: Vec<Option<u64>>) -> Self {
        self.cols.push((name, Arc::new(UInt64Array::from(v))));
        self
    }

    fn i32(mut self, name: &'static str, v: Vec<i32>) -> Self {
        self.cols.push((name, Arc::new(Int32Array::from(v))));
        self
    }

    fn bool(mut self, name: &'static str, v: Vec<bool>) -> Self {
        self.cols.push((name, Arc::new(BooleanArray::from(v))));
        self
    }

    fn str<S: AsRef<str>>(mut self, name: &'static str, v: &[S]) -> Self {
        let a: StringArray = v.iter().map(|s| Some(s.as_ref())).collect();
        self.cols.push((name, Arc::new(a)));
        self
    }

    fn strn<S: AsRef<str>>(mut self, name: &'static str, v: &[Option<S>]) -> Self {
        let a: StringArray = v.iter().map(|s| s.as_ref().map(AsRef::as_ref)).collect();
        self.cols.push((name, Arc::new(a)));
        self
    }

    fn batch(self, schema: &SchemaRef) -> Result<RecordBatch, Error> {
        let arrays: Result<Vec<ArrayRef>, Error> = schema
            .fields()
            .iter()
            .map(|f| {
                self.cols
                    .iter()
                    .find(|(n, _)| *n == f.name())
                    .map(|(_, a)| Arc::clone(a))
                    .ok_or(Error::BadIndex("small table column"))
            })
            .collect();
        let opts = RecordBatchOptions::new().with_row_count(Some(self.len));
        RecordBatch::try_new_with_options(Arc::clone(schema), arrays?, &opts).map_err(|e| {
            Error::Sql {
                message: e.to_string(),
            }
        })
    }
}

fn lossy(b: Option<&[u8]>) -> Option<String> {
    b.map(|b| String::from_utf8_lossy(b).into_owned())
}

/// `java/lang/String` as `java.lang.String`.
fn dotted(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace('/', ".")
}

pub(crate) fn classes(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let cls = &t.classes.classes;
    let n = cls.len();
    let ids: Vec<u32> = (0..u32::try_from(n).unwrap_or(u32::MAX)).collect();
    let loader = |class: u32| -> Option<u32> {
        // As the engine: the class object's edges are java.lang.Class, the superclass if it
        // resolved, then the loader.
        let c = t.classes.get(class)?;
        let i = 1 + usize::from(c.super_address != 0 && c.super_index.is_some());
        h.outbound_of(class).get(i).copied()
    };
    let hist: Vec<[u64; 2]> = ids.iter().map(|&c| h.class_histogram(c)).collect();
    let mut rows = Rows::new(n)
        .u32("id", ids.clone())
        .str(
            "name",
            &cls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        )
        .u64("address", cls.iter().map(|c| c.address).collect())
        .u32n("superclass_id", cls.iter().map(|c| c.super_index).collect())
        .u32n("loader_id", ids.iter().map(|&c| loader(c)).collect())
        .u32(
            "instance_size",
            cls.iter().map(|c| c.instance_shallow).collect(),
        )
        .bool("is_array", cls.iter().map(|c| c.is_array).collect())
        .bool("placeholder", cls.iter().map(|c| c.placeholder).collect())
        .u32(
            "declared_fields",
            cls.iter()
                .map(|c| u32::try_from(c.fields.len()).unwrap_or(u32::MAX))
                .collect(),
        )
        .u32(
            "static_fields",
            cls.iter()
                .map(|c| u32::try_from(c.statics.len()).unwrap_or(u32::MAX))
                .collect(),
        )
        .u64("instances", hist.iter().map(|x| x[0]).collect())
        .u64("shallow_bytes", hist.iter().map(|x| x[1]).collect());
    if let Some(f) = &h.full {
        let reach: Vec<[u64; 2]> = ids
            .iter()
            .map(|&c| h.class_histogram_reachable(c).unwrap_or([0, 0]))
            .collect();
        let retained = f.class_retained.as_slice();
        rows = rows
            .u64("reachable_instances", reach.iter().map(|x| x[0]).collect())
            .u64(
                "reachable_shallow_bytes",
                reach.iter().map(|x| x[1]).collect(),
            )
            .u64(
                "retained_bytes",
                ids.iter()
                    .map(|&c| retained.get(c as usize).copied().unwrap_or(0))
                    .collect(),
            );
    }
    rows.batch(schema)
}

/// Thread serial to thread object id (`thread_object` roots; a later record wins, as in the
/// index).
fn thread_by_serial(t: &Tables) -> HashMap<u32, u32> {
    t.roots
        .entries
        .iter()
        .filter(|r| r.kind == GcRootKind::ThreadObject)
        .filter_map(|r| Some((r.thread_serial?, r.object)))
        .collect()
}

pub(crate) fn gc_roots(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let threads = thread_by_serial(t);
    let (mut obj, mut kind, mut thread, mut frame, mut via) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for r in &t.roots.entries {
        obj.push(r.object);
        kind.push(r.kind.name());
        thread.push(r.thread_serial.and_then(|s| threads.get(&s).copied()));
        frame.push(r.frame);
        via.push(false);
    }
    for l in &t.roots.thread_locals {
        obj.push(l.object);
        kind.push(l.kind.name());
        thread.push(Some(l.thread));
        frame.push(l.frame);
        via.push(true);
    }
    Rows::new(obj.len())
        .u32("object_id", obj)
        .str("kind", &kind)
        .u32n("thread_id", thread)
        .u32n("frame_depth", frame)
        .bool("via_thread", via)
        .batch(schema)
}

/// Thread objects with their serials, ascending ids.
fn thread_list(t: &Tables) -> Vec<(u32, u32)> {
    let mut v: Vec<(u32, u32)> = thread_by_serial(t)
        .into_iter()
        .map(|(s, id)| (id, s))
        .collect();
    v.sort_unstable();
    v.dedup_by_key(|e| e.0);
    v
}

/// One frame, resolved.
struct FrameRow {
    class: String,
    method: String,
    signature: String,
    source: Option<String>,
    line: i32,
}

/// Resolves stack frames by id: the frame records and the class names of their classes.
struct Frames<'a> {
    t: &'a Tables,
    strings: verne_index::StringTable<verne_store::Borrowed<'a>>,
    by_id: HashMap<u64, usize>,
    class_by_serial: HashMap<u32, u64>,
}

impl<'a> Frames<'a> {
    fn new(h: &'a Heap) -> Result<Self, Error> {
        let t = h.tables()?;
        Ok(Self {
            t,
            strings: h.index.strings()?,
            by_id: t
                .frames
                .iter()
                .enumerate()
                .map(|(i, f)| (f.frame_id, i))
                .collect(),
            class_by_serial: t
                .load_classes
                .iter()
                .map(|c| (c.class_serial, c.name_id))
                .collect(),
        })
    }

    /// The trace (frame ids, innermost first) of a thread serial.
    fn trace(&self, serial: u32) -> &'a [u64] {
        self.t
            .traces
            .iter()
            .find(|tr| tr.thread_serial == serial)
            .map_or(&[], |tr| tr.frame_ids)
    }

    fn frame(&self, id: u64) -> Option<FrameRow> {
        let f = self.t.frames.get(*self.by_id.get(&id)?)?;
        let s = |id: u64| self.strings.get(id);
        Some(FrameRow {
            class: self
                .class_by_serial
                .get(&f.class_serial)
                .and_then(|&n| s(n))
                .map_or_else(|| "?".to_owned(), dotted),
            method: lossy(s(f.method_name_id)).unwrap_or_else(|| "?".to_owned()),
            signature: lossy(s(f.method_signature_id)).unwrap_or_default(),
            source: lossy(s(f.source_file_id)),
            line: f.line,
        })
    }
}

/// `(thread, depth, object, kind)` of the thread-held objects, one row per thread, frame and
/// object, in record order.
fn locals(t: &Tables) -> Vec<(u32, Option<u32>, u32, &'static str)> {
    let mut seen = std::collections::HashSet::new();
    t.roots
        .thread_locals
        .iter()
        .filter(|l| seen.insert((l.thread, l.frame, l.object)))
        .map(|l| (l.thread, l.frame, l.object, l.kind.name()))
        .collect()
}

pub(crate) fn threads(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let list = thread_list(t);
    let frames = Frames::new(h)?;
    let strings = h.index.strings()?;
    let names: HashMap<u32, u64> = t
        .threads
        .iter()
        .map(|s| (s.thread_serial, s.name_id))
        .collect();
    let locals = locals(t);
    let mut per_thread: HashMap<u32, u32> = HashMap::new();
    for l in &locals {
        *per_thread.entry(l.0).or_default() += 1;
    }
    let mut thread_names: Vec<Option<String>> = list
        .iter()
        .map(|e| names.get(&e.1).and_then(|&n| lossy(strings.get(n))))
        .collect();
    // HotSpot writes no names in START_THREAD: read the thread objects' name fields.
    if h.dump.is_some() && thread_names.iter().any(Option::is_none) {
        let _ = crate::inside::with_objects(h, "threads", |objects| {
            for (name, e) in thread_names.iter_mut().zip(&list) {
                if name.is_none() {
                    *name = verne_engine::thread_name(objects, e.0).ok().flatten();
                }
            }
            Ok(())
        });
    }
    let mut rows = Rows::new(list.len())
        .u32("thread_id", list.iter().map(|e| e.0).collect())
        .u32("serial", list.iter().map(|e| e.1).collect())
        .strn("name", &thread_names)
        .u32(
            "frames",
            list.iter()
                .map(|e| u32::try_from(frames.trace(e.1).len()).unwrap_or(u32::MAX))
                .collect(),
        )
        .u32(
            "locals",
            list.iter()
                .map(|e| per_thread.get(&e.0).copied().unwrap_or(0))
                .collect(),
        );
    if let Some(f) = &h.full {
        let (r, s) = (f.retained.as_slice(), f.subtree.as_slice());
        rows = rows
            .u64(
                "retained_size",
                list.iter()
                    .map(|e| r.get(e.0 as usize).copied().unwrap_or(0))
                    .collect(),
            )
            .u32(
                "retained_objects",
                list.iter()
                    .map(|e| s.get(e.0 as usize).copied().unwrap_or(0))
                    .collect(),
            );
    }
    rows.batch(schema)
}

pub(crate) fn stack_frames(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let frames = Frames::new(h)?;
    let (mut thread, mut depth, mut rows) = (Vec::new(), Vec::new(), Vec::new());
    for (id, serial) in thread_list(t) {
        for (d, &fid) in (0u32..).zip(frames.trace(serial)) {
            let r = frames.frame(fid).unwrap_or(FrameRow {
                class: "?".to_owned(),
                method: "?".to_owned(),
                signature: String::new(),
                source: None,
                line: -1,
            });
            thread.push(id);
            depth.push(d);
            rows.push(r);
        }
    }
    Rows::new(rows.len())
        .u32("thread_id", thread)
        .u32("depth", depth)
        .str(
            "class_name",
            &rows.iter().map(|r| r.class.as_str()).collect::<Vec<_>>(),
        )
        .str(
            "method",
            &rows.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(),
        )
        .str(
            "signature",
            &rows
                .iter()
                .map(|r| r.signature.as_str())
                .collect::<Vec<_>>(),
        )
        .strn(
            "source_file",
            &rows.iter().map(|r| r.source.as_deref()).collect::<Vec<_>>(),
        )
        .i32("line", rows.iter().map(|r| r.line).collect())
        .batch(schema)
}

pub(crate) fn frame_locals(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let l = locals(t);
    Rows::new(l.len())
        .u32("thread_id", l.iter().map(|e| e.0).collect())
        .u32n("depth", l.iter().map(|e| e.1).collect())
        .u32("object_id", l.iter().map(|e| e.2).collect())
        .str("kind", &l.iter().map(|e| e.3).collect::<Vec<_>>())
        .batch(schema)
}

pub(crate) fn unreachable_classes(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let u = h.full_tables()?.map_or(&[][..], |f| &f.unreachable[..]);
    Rows::new(u.len())
        .u32("class_id", u.iter().map(|c| c.class).collect())
        .u64("objects", u.iter().map(|c| c.objects).collect())
        .u64("shallow_bytes", u.iter().map(|c| c.shallow_bytes).collect())
        .batch(schema)
}

/// A primitive static value (raw zero-extended big-endian bits) as text, as the functions
/// that read fields write values ([`crate::inside::write_value`]).
fn primitive(ty: BasicType, v: u64) -> Option<String> {
    let value = match ty {
        BasicType::Boolean => verne_hprof::Value::Boolean(v != 0),
        _ => verne_engine::static_value(ty, v),
    };
    let mut s = String::new();
    crate::inside::write_value(&mut s, value).then_some(s)
}

pub(crate) fn static_fields(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let strings = h.index.strings()?;
    let ai = h.address_index()?;
    let (mut class, mut name, mut ty, mut obj, mut val) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (c, info) in (0u32..).zip(&t.classes.classes) {
        for s in &info.statics {
            class.push(c);
            name.push(lossy(strings.get(s.name_id)).unwrap_or_default());
            ty.push(s.ty.name());
            obj.push(if s.ty == BasicType::Object && s.value != 0 {
                ai.raw_id(s.value)
            } else {
                None
            });
            val.push(primitive(s.ty, s.value));
        }
    }
    Rows::new(class.len())
        .u32("class_id", class)
        .str("name", &name)
        .str("type", &ty)
        .u32n("object_id", obj)
        .strn("value", &val)
        .batch(schema)
}

pub(crate) fn instance_fields(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let t = h.tables()?;
    let strings = h.index.strings()?;
    let (mut class, mut pos, mut name, mut ty) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (c, info) in (0u32..).zip(&t.classes.classes) {
        for (p, f) in (0u32..).zip(info.fields.iter()) {
            class.push(c);
            pos.push(p);
            name.push(lossy(strings.get(f.name_id)).unwrap_or_default());
            ty.push(f.ty.name());
        }
    }
    Rows::new(class.len())
        .u32("class_id", class)
        .u32("position", pos)
        .str("name", &name)
        .str("type", &ty)
        .batch(schema)
}

pub(crate) fn system_properties(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let entries = crate::inside::with_objects(h, "system_properties", |objects| {
        Ok(
            crate::inside::soft(verne_engine::system_properties(objects))?
                .map_or_else(Vec::new, |p| p.entries),
        )
    })
    .map_err(|e| Error::from_datafusion(&e, h.stage()))?;
    Rows::new(entries.len())
        .strn(
            "key",
            &entries.iter().map(|e| e.key.as_deref()).collect::<Vec<_>>(),
        )
        .strn(
            "value",
            &entries
                .iter()
                .map(|e| e.value.as_deref())
                .collect::<Vec<_>>(),
        )
        .batch(schema)
}

pub(crate) fn summary(h: &Heap, schema: &SchemaRef) -> Result<RecordBatch, Error> {
    let m = h.index.meta();
    let path = h.index.files().meta().dump.path.clone();
    let roots = m.graph.gc_roots + m.graph.thread_local_roots;
    let mut rows = Rows::new(1)
        .str("stage", &[h.stage().name()])
        .str("dump_path", &[path])
        .u64("objects", vec![m.graph.objects])
        .u64("classes", vec![m.graph.classes])
        .u64("refs", vec![m.graph.outbound_edges])
        .u64("gc_roots", vec![roots])
        .u32("id_size", vec![m.dump.id_size])
        .u64("timestamp_ms", vec![m.dump.timestamp_ms]);
    let f = m.full.as_ref();
    if h.full.is_some() {
        rows = rows
            .u64n("reachable_objects", vec![f.map(|f| f.reachable_objects)])
            .u64n("reachable_bytes", vec![f.map(|f| f.reachable_bytes)])
            .u64n(
                "unreachable_objects",
                vec![f.map(|f| f.unreachable_objects)],
            )
            .u64n("unreachable_bytes", vec![f.map(|f| f.unreachable_bytes)]);
    }
    rows.batch(schema)
}

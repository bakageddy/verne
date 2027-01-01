//! What objects hold, as scalar functions: `string_value`, `label`, `field_ref`,
//! `field_value`, `field_long`, `array_length` (and `ratio_bucket`, MAT's bucket of a ratio).
//! They read each object's record from the dump through the engine ([`verne_engine::Objects`]),
//! one call per batch of rows: no table of values is built.
//!
//! Copies: texts are written into the Arrow string buffer as they are decoded from the
//! record (no `String` in between), except labels, which the engine's `Labeler` builds as a
//! `String` of their own (a label is made of several fields and objects), then appended.

use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use datafusion::arrow::array::{
    Array, ArrayRef, AsArray, Float64Array, Int64Array, StringArray, StringBuilder, UInt32Array,
    UInt64Array,
};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Float64Type};
use datafusion::common::Result;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use verne_engine::{Body, DumpReader, Labeler, Objects, QueryError, StringReader, static_value};
use verne_hprof::Value;

use crate::error::Error;
use crate::heap::Heap;

/// Characters of `string_value` when no cut is given (`verne inspect`'s).
pub(crate) const STRING_CHARS: usize = 200;

/// Runs `f` over the dump's objects (an error when the session has no dump).
pub(crate) fn with_objects<R>(
    h: &Heap,
    what: &str,
    f: impl FnOnce(&Objects<'_, '_>) -> Result<R>,
) -> Result<R> {
    let Some(src) = &h.dump else {
        return Err(Error::Sql {
            message: format!(
                "{what} reads objects from the dump, and this session was opened without it"
            ),
        }
        .into_datafusion());
    };
    let view = h
        .index
        .view()
        .map_err(|e| Error::Index(e).into_datafusion())?;
    let reader = DumpReader::new(&view, &**src);
    let objects = Objects::new(&view, &reader);
    f(&objects)
}

/// A failed read as the functions see it: `None` for an object that is not there or cannot
/// be decoded (the function's NULL), the error otherwise (the dump cannot be read).
pub(crate) fn soft<T>(r: Result<Option<T>, QueryError>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(v),
        Err(QueryError::NoObject(_) | QueryError::Undecodable(_)) => Ok(None),
        Err(e) => Err(Error::Sql {
            message: e.to_string(),
        }
        .into_datafusion()),
    }
}

/// Writes a primitive value as `static_fields.value` does: `42`, `true`, `1.25`, a char as
/// itself (`\uXXXX` for a lone surrogate). `false` for a reference (nothing written).
pub(crate) fn write_value(out: &mut dyn std::fmt::Write, v: Value) -> bool {
    let r = match v {
        Value::Object(_) => return false,
        Value::Boolean(b) => write!(out, "{b}"),
        Value::Char(c) => match char::from_u32(u32::from(c)) {
            Some(ch) => out.write_char(ch),
            None => write!(out, "\\u{c:04x}"),
        },
        Value::Float(f) => write!(out, "{f}"),
        Value::Double(d) => write!(out, "{d}"),
        Value::Byte(b) => write!(out, "{b}"),
        Value::Short(s) => write!(out, "{s}"),
        Value::Int(i) => write!(out, "{i}"),
        Value::Long(l) => write!(out, "{l}"),
    };
    r.is_ok()
}

/// The value of field `name` of object `id`: the first instance field of that name in HPROF
/// order (the object's class first, so the nearest declaration), or for a class object its
/// static field of that name.
fn field_of(
    objects: &Objects<'_, '_>,
    id: u32,
    name: &[u8],
    buf: &mut Vec<u8>,
) -> Result<Option<Value>, QueryError> {
    let o = objects.read(id, 0, buf)?;
    Ok(match o.body {
        Body::Instance(mut fields) => fields.find(|f| f.name == name).map(|f| f.value),
        Body::Class(info) => info
            .statics
            .iter()
            .find(|s| objects.view.strings.get(s.name_id) == Some(name))
            .map(|s| static_value(s.ty, s.value)),
        _ => None,
    })
}

/// The value at `path` from object `id`: a field name, or names joined by dots, each but the
/// last a reference followed to the next object. `None` when a field is missing, or a
/// reference on the way is null, primitive or not in the dump.
pub(crate) fn resolve(
    objects: &Objects<'_, '_>,
    id: u32,
    path: &str,
    buf: &mut Vec<u8>,
) -> Result<Option<Value>, QueryError> {
    let mut cur = id;
    let mut segs = path.split('.').peekable();
    while let Some(seg) = segs.next() {
        let Some(v) = field_of(objects, cur, seg.trim().as_bytes(), buf)? else {
            return Ok(None);
        };
        if segs.peek().is_none() {
            return Ok(Some(v));
        }
        match v {
            Value::Object(a) if a != 0 => match objects.id_at(a) {
                Some(next) => cur = next,
                None => return Ok(None),
            },
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// A function's body: the heap and its arguments as arrays of one length.
type Invoke = fn(&Heap, &[ArrayRef]) -> Result<ArrayRef>;

/// A scalar function of the dump's objects.
struct ContentFn {
    name: &'static str,
    signature: Signature,
    ret: DataType,
    heap: Arc<Heap>,
    f: Invoke,
}

impl std::fmt::Debug for ContentFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentFn")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ContentFn {
    fn eq(&self, o: &Self) -> bool {
        self.name == o.name && Arc::ptr_eq(&self.heap, &o.heap)
    }
}

impl Eq for ContentFn {}

impl Hash for ContentFn {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl ScalarUDFImpl for ContentFn {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(self.ret.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = args
            .args
            .iter()
            .map(|a| a.to_array(args.number_rows))
            .collect::<Result<Vec<_>>>()?;
        Ok(ColumnarValue::Array((self.f)(&self.heap, &arrays)?))
    }
}

/// Argument `i` as `u64`s (NULL where missing, negative or NULL).
fn u64_arg(args: &[ArrayRef], i: usize, rows: usize) -> Result<UInt64Array> {
    match args.get(i) {
        Some(a) => crate::functions::as_u64(a),
        None => Ok(UInt64Array::new_null(rows)),
    }
}

/// Argument `i` as text.
fn str_arg(args: &[ArrayRef], i: usize) -> Result<StringArray> {
    let a = args.get(i).ok_or_else(|| {
        Error::Sql {
            message: "missing argument".to_owned(),
        }
        .into_datafusion()
    })?;
    Ok(cast(a, &DataType::Utf8)?.as_string::<i32>().clone())
}

fn rows_of(args: &[ArrayRef]) -> usize {
    args.first().map_or(0, Array::len)
}

/// An object id of the heap from a `u64`.
fn object(h: &Heap, v: Option<u64>) -> Option<u32> {
    v.and_then(|x| u32::try_from(x).ok())
        .filter(|&x| x < h.objects)
}

/// A character limit argument: the default when NULL or absent, everything for 0.
fn chars(v: Option<u64>, default: usize) -> usize {
    match v {
        None => default,
        Some(0) => usize::MAX,
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
    }
}

fn string_value(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let rows = rows_of(args);
    let ids = u64_arg(args, 0, rows)?;
    let max = u64_arg(args, 1, rows)?;
    with_objects(h, "string_value", |objects| {
        let reader = StringReader::new(objects);
        let mut out = StringBuilder::with_capacity(rows, rows * 16);
        for (id, max) in ids.iter().zip(max.iter()) {
            let id = object(h, id);
            let wrote = match (id, &reader) {
                (Some(id), Some(r)) if objects.view.class_of(id) == Some(r.class()) => {
                    soft(r.write_text(objects, id, chars(max, STRING_CHARS), &mut out))?.is_some()
                }
                _ => false,
            };
            if wrote {
                out.append_value("");
            } else {
                out.append_null();
            }
        }
        Ok(Arc::new(out.finish()) as ArrayRef)
    })
}

fn label(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let rows = rows_of(args);
    let ids = u64_arg(args, 0, rows)?;
    let max = u64_arg(args, 1, rows)?;
    with_objects(h, "label", |objects| {
        let mut labels = Labeler::new(objects);
        let mut out = StringBuilder::with_capacity(rows, rows * 16);
        for (id, max) in ids.iter().zip(max.iter()) {
            let Some(id) = object(h, id) else {
                out.append_null();
                continue;
            };
            match soft(labels.label(id))? {
                Some(l) => {
                    let max = chars(max, usize::MAX);
                    match l.char_indices().nth(max) {
                        Some((cut, _)) => {
                            out.write_str(l.get(..cut).unwrap_or_default())
                                .and_then(|()| out.write_str("..."))
                                .map_err(|e| {
                                    Error::Sql {
                                        message: e.to_string(),
                                    }
                                    .into_datafusion()
                                })?;
                            out.append_value("");
                        }
                        None => out.append_value(&l),
                    }
                }
                None => out.append_null(),
            }
        }
        Ok(Arc::new(out.finish()) as ArrayRef)
    })
}

/// Calls `f` with the value at each row's path.
fn each_path(
    h: &Heap,
    args: &[ArrayRef],
    what: &str,
    mut f: impl FnMut(&Objects<'_, '_>, Option<Value>) -> Result<()>,
) -> Result<()> {
    let rows = rows_of(args);
    let ids = u64_arg(args, 0, rows)?;
    let paths = str_arg(args, 1)?;
    with_objects(h, what, |objects| {
        let mut buf = Vec::new();
        for (id, path) in ids.iter().zip(paths.iter()) {
            let v = match (object(h, id), path) {
                (Some(id), Some(p)) => soft(resolve(objects, id, p, &mut buf))?,
                _ => None,
            };
            f(objects, v)?;
        }
        Ok(())
    })
}

fn field_ref(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let mut out = Vec::with_capacity(rows_of(args));
    each_path(h, args, "field_ref", |objects, v| {
        out.push(match v {
            Some(Value::Object(a)) if a != 0 => objects.id_at(a),
            _ => None,
        });
        Ok(())
    })?;
    Ok(Arc::new(UInt32Array::from(out)))
}

fn field_value(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let rows = rows_of(args);
    let mut out = StringBuilder::with_capacity(rows, rows * 8);
    each_path(h, args, "field_value", |_, v| {
        match v {
            Some(v) if write_value(&mut out, v) => out.append_value(""),
            _ => out.append_null(),
        }
        Ok(())
    })?;
    Ok(Arc::new(out.finish()))
}

fn field_long(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let mut out = Vec::with_capacity(rows_of(args));
    each_path(h, args, "field_long", |_, v| {
        out.push(match v {
            Some(Value::Boolean(b)) => Some(i64::from(b)),
            Some(Value::Char(c)) => Some(i64::from(c)),
            Some(Value::Byte(b)) => Some(i64::from(b)),
            Some(Value::Short(s)) => Some(i64::from(s)),
            Some(Value::Int(i)) => Some(i64::from(i)),
            Some(Value::Long(l)) => Some(l),
            _ => None,
        });
        Ok(())
    })?;
    Ok(Arc::new(Int64Array::from(out)))
}

fn array_length(h: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let rows = rows_of(args);
    let ids = u64_arg(args, 0, rows)?;
    with_objects(h, "array_length", |objects| {
        let view = objects.view;
        let mut buf = Vec::new();
        let mut out = Vec::with_capacity(rows);
        for id in &ids {
            let id = object(h, id).filter(|&id| {
                id >= view.address_index.class_count()
                    && view
                        .class_of(id)
                        .and_then(|c| view.classes.get(c))
                        .is_some_and(|c| c.is_array)
            });
            out.push(match id {
                Some(id) => soft(objects.array_range(id, 0, 0, &mut buf))?.map(|r| r.length),
                None => None,
            });
        }
        Ok(Arc::new(UInt64Array::from(out)) as ArrayRef)
    })
}

fn ratio_bucket(_: &Heap, args: &[ArrayRef]) -> Result<ArrayRef> {
    let rows = rows_of(args);
    let f64_arg = |i: usize| -> Result<Float64Array> {
        match args.get(i) {
            Some(a) => Ok(cast(a, &DataType::Float64)?
                .as_primitive::<Float64Type>()
                .clone()),
            None => Ok(Float64Array::new_null(rows)),
        }
    };
    let (v, upper) = (f64_arg(0)?, f64_arg(1)?);
    let segments = u64_arg(args, 2, rows)?;
    let out: Float64Array = v
        .iter()
        .zip(upper.iter())
        .zip(segments.iter())
        .map(|((v, u), s)| {
            let s = u32::try_from(s?).ok().filter(|&s| s > 0)?;
            Some(verne_engine::ratio_bucket(v?, u?, s))
        })
        .collect();
    Ok(Arc::new(out))
}

/// Registers the functions on `ctx`.
pub(crate) fn register(ctx: &SessionContext, heap: &Arc<Heap>) {
    let any = |n: &[usize]| {
        Signature::one_of(
            n.iter().map(|&k| TypeSignature::Any(k)).collect(),
            Volatility::Immutable,
        )
    };
    let fns: [(&'static str, Signature, DataType, Invoke); 7] = [
        ("string_value", any(&[1, 2]), DataType::Utf8, string_value),
        ("label", any(&[1, 2]), DataType::Utf8, label),
        ("field_ref", any(&[2]), DataType::UInt32, field_ref),
        ("field_value", any(&[2]), DataType::Utf8, field_value),
        ("field_long", any(&[2]), DataType::Int64, field_long),
        ("array_length", any(&[1]), DataType::UInt64, array_length),
        ("ratio_bucket", any(&[3]), DataType::Float64, ratio_bucket),
    ];
    for (name, signature, ret, f) in fns {
        ctx.register_udf(ScalarUDF::from(ContentFn {
            name,
            signature,
            ret,
            heap: Arc::clone(heap),
            f,
        }));
    }
}

//! Labels: a short text that says what an object holds, for the classes whose fields make
//! one obvious (Eclipse MAT's "class specific name"): a string's text, a boxed or atomic
//! value, an enum constant's, thread's or thread group's name, a URL, a stack frame, the
//! printable characters of a `char[]` or `byte[]`, a file's path.
//!
//! The rules follow MAT's resolvers, described here in verne's words:
//!
//! - `String`, `StringBuilder`, `StringBuffer`, `char[]`: the first 1,024 characters, those
//!   outside ASCII 32 to 126 written `\uXXXX`, and `...` after a cut text. A `char[]` of
//!   zeros only (in its first 1,024) has no label.
//! - `byte[]`: the first 1,024 bytes, those outside ASCII 32 to 126 written `.`; none when
//!   they are all zero.
//! - `Byte`, `Short`, `Integer`, `Long`, `Float`, `Double`, `Character`, `Boolean`,
//!   `AtomicInteger`, `AtomicLong`: the `value` as Java prints it; `AtomicBoolean`: `true`
//!   or `false`.
//! - Subclasses of `Enum`, `Thread` and `ThreadGroup`: the label of their `name`.
//! - `URL`: `protocol:` then `//authority`, the path, `?query` and `#ref`, those present.
//! - `StackTraceElement`: `class.method()`, then ` (file:line)`, ` (file)` or ` line`, as
//!   the file and a positive line number are present.
//! - `File` (no MAT resolver): its `path`.
//! - A class object: the name of the class it is.
//!
//! A rule applies to a class and its subclasses; each class's fields are found once.

use std::collections::HashMap;

use verne_hprof::{BasicType, Value};

use crate::fields::{FieldAt, nearest_field};
use crate::objects::{Body, Objects, QueryError};
use crate::strings::{StringLayout, string_text};

/// Characters (or bytes) of a label, at most, as MAT.
pub const LABEL_CHARS: usize = 1024;

/// How the label of a class's instances is made, with its fields resolved.
#[derive(Debug, Clone, Copy)]
enum Rule {
    String,
    Builder {
        value: FieldAt,
        count: FieldAt,
        coder: Option<FieldAt>,
    },
    Value(FieldAt),
    AtomicBoolean(FieldAt),
    /// The label of the object in this field (`Enum.name`, `Thread.name`, `File.path`).
    Named(FieldAt),
    Url([Option<FieldAt>; 5]),
    Frame {
        class: FieldAt,
        method: FieldAt,
        line: Option<FieldAt>,
        file: Option<FieldAt>,
    },
    None,
}

/// Labels objects, remembering each class's rule.
pub struct Labeler<'o, 'v, 'a> {
    objects: &'o Objects<'v, 'a>,
    strings: Option<StringLayout>,
    rules: HashMap<u32, Rule>,
    buf: Vec<u8>,
}

impl std::fmt::Debug for Labeler<'_, '_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Labeler")
            .field("classes", &self.rules.len())
            .finish_non_exhaustive()
    }
}

impl<'o, 'v, 'a> Labeler<'o, 'v, 'a> {
    pub fn new(objects: &'o Objects<'v, 'a>) -> Self {
        Self {
            objects,
            strings: StringLayout::of(objects.view),
            rules: HashMap::new(),
            buf: Vec::new(),
        }
    }

    /// The label of object `id`, `None` when its class has no rule or the fields it needs are
    /// null or unreadable.
    pub fn label(&mut self, id: u32) -> Result<Option<String>, QueryError> {
        self.label_at(id, 2)
    }

    fn label_at(&mut self, id: u32, depth: u8) -> Result<Option<String>, QueryError> {
        let view = self.objects.view;
        let Some(class) = view.class_of(id) else {
            return Ok(None);
        };
        // A class object is an instance of java.lang.Class: its label is the class it is.
        if id < view.address_index.class_count() {
            return Ok(Some(self.objects.class_name(id).to_owned()));
        }
        if let Some(r) = self.array(id)? {
            return Ok(r);
        }
        let objects = self.objects;
        let rule = *self
            .rules
            .entry(class)
            .or_insert_with(|| rule_of(objects, class));
        let id_size = view.layout.id_size;
        let value = |buf: &mut Vec<u8>, f: FieldAt| -> Result<Option<Value>, QueryError> {
            let o = self.objects.read(id, 0, buf)?;
            Ok(match o.body {
                Body::Instance(fields) => f.value(fields.data(), id_size),
                _ => None,
            })
        };
        let mut buf = std::mem::take(&mut self.buf);
        let out = match rule {
            Rule::None => None,
            Rule::String => match &self.strings {
                Some(l) => string_text(self.objects, l, id, LABEL_CHARS)?
                    .map(|(t, _, complete)| escape(t.encode_utf16(), complete)),
                None => None,
            },
            Rule::Value(f) => value(&mut buf, f)?.map(java_value),
            Rule::AtomicBoolean(f) => match value(&mut buf, f)? {
                Some(Value::Int(v)) => Some((v != 0).to_string()),
                Some(Value::Boolean(v)) => Some(v.to_string()),
                _ => None,
            },
            Rule::Named(f) => match value(&mut buf, f)? {
                Some(Value::Object(a)) if depth > 0 => match self.objects.id_at(a) {
                    Some(t) if a != 0 => {
                        self.buf = buf;
                        return self.label_at(t, depth - 1);
                    }
                    _ => None,
                },
                _ => None,
            },
            Rule::Builder {
                value,
                count,
                coder,
            } => {
                let o = self.objects.read(id, 0, &mut buf)?;
                let Body::Instance(fields) = o.body else {
                    self.buf = buf;
                    return Ok(None);
                };
                let data = fields.data();
                let int = |f: FieldAt| match f.value(data, id_size) {
                    Some(Value::Int(v)) => u64::try_from(v).ok(),
                    Some(Value::Byte(v)) => u64::try_from(v).ok(),
                    _ => None,
                };
                let count = int(count).unwrap_or(0);
                let utf16 = coder.and_then(int).unwrap_or(0) == 1;
                let array = match value.value(data, id_size) {
                    Some(Value::Object(a)) if a != 0 => self.objects.id_at(a),
                    _ => None,
                };
                match array {
                    None => None,
                    Some(_) if count == 0 => Some(String::new()),
                    Some(a) => self.builder_text(a, count, utf16)?,
                }
            }
            Rule::Url(fields) => self.url(id, fields, depth)?,
            Rule::Frame {
                class,
                method,
                line,
                file,
            } => self.frame(id, class, method, line, file, depth)?,
        };
        self.buf = buf;
        Ok(out)
    }

    /// `Some(label)` for a primitive array (`char[]`, `byte[]`; other arrays have none),
    /// `None` for an instance.
    #[allow(clippy::option_option)] // not an array, or an array without a label
    fn array(&mut self, id: u32) -> Result<Option<Option<String>>, QueryError> {
        let Some(r) = self
            .objects
            .array_range(id, 0, LABEL_CHARS as u64, &mut self.buf)?
        else {
            return Ok(None);
        };
        let complete = r.length <= LABEL_CHARS as u64;
        Ok(Some(match r.element {
            BasicType::Char => {
                let (units, _) = r.data.as_chunks::<2>();
                if units.iter().all(|u| *u == [0, 0]) {
                    None
                } else {
                    Some(escape(
                        units.iter().map(|&u| u16::from_be_bytes(u)),
                        complete,
                    ))
                }
            }
            BasicType::Byte => {
                if r.data.iter().all(|&b| b == 0) {
                    None
                } else {
                    let mut s: String = r
                        .data
                        .iter()
                        .map(|&b| {
                            if (32..=126).contains(&b) {
                                char::from(b)
                            } else {
                                '.'
                            }
                        })
                        .collect();
                    if !complete {
                        s.push_str("...");
                    }
                    Some(s)
                }
            }
            _ => None,
        }))
    }

    /// The first `count` characters of a builder's `value` array.
    fn builder_text(
        &mut self,
        array: u32,
        count: u64,
        utf16: bool,
    ) -> Result<Option<String>, QueryError> {
        let units = count.min(LABEL_CHARS as u64);
        let complete = count <= LABEL_CHARS as u64;
        // Bytes per unit: a char[], or a byte[] holding UTF-16 units.
        let Some(r) = self.objects.array_range(array, 0, units, &mut self.buf)? else {
            return Ok(None);
        };
        Ok(match r.element {
            BasicType::Char => {
                let (u, _) = r.data.as_chunks::<2>();
                Some(escape(u.iter().map(|&u| u16::from_be_bytes(u)), complete))
            }
            BasicType::Byte if !utf16 => {
                Some(escape(r.data.iter().map(|&b| u16::from(b)), complete))
            }
            BasicType::Byte => {
                // Two bytes a unit: read twice as many.
                let Some(r) = self
                    .objects
                    .array_range(array, 0, units * 2, &mut self.buf)?
                else {
                    return Ok(None);
                };
                let (u, _) = r.data.as_chunks::<2>();
                Some(escape(u.iter().map(|&u| u16::from_le_bytes(u)), complete))
            }
            _ => None,
        })
    }

    /// The label of the object field `f` of instance `id` holds.
    fn field_label(
        &mut self,
        id: u32,
        f: Option<FieldAt>,
        depth: u8,
    ) -> Result<Option<String>, QueryError> {
        let Some(f) = f else { return Ok(None) };
        let target = match self.field(id, f)? {
            Some(Value::Object(a)) if a != 0 => self.objects.id_at(a),
            _ => None,
        };
        match target {
            Some(t) if depth > 0 => self.label_at(t, depth - 1),
            _ => Ok(None),
        }
    }

    fn field(&mut self, id: u32, f: FieldAt) -> Result<Option<Value>, QueryError> {
        let o = self.objects.read(id, 0, &mut self.buf)?;
        Ok(match o.body {
            Body::Instance(fields) => f.value(fields.data(), self.objects.view.layout.id_size),
            _ => None,
        })
    }

    fn url(
        &mut self,
        id: u32,
        [protocol, authority, path, query, fragment]: [Option<FieldAt>; 5],
        depth: u8,
    ) -> Result<Option<String>, QueryError> {
        let mut s = String::new();
        let mut any = false;
        for (f, before, after) in [
            (protocol, "", ":"),
            (authority, "//", ""),
            (path, "", ""),
            (query, "?", ""),
            (fragment, "#", ""),
        ] {
            if let Some(t) = self.field_label(id, f, depth)? {
                s.push_str(before);
                s.push_str(&t);
                s.push_str(after);
                any = true;
            }
        }
        Ok(any.then_some(s))
    }

    fn frame(
        &mut self,
        id: u32,
        class: FieldAt,
        method: FieldAt,
        line: Option<FieldAt>,
        file: Option<FieldAt>,
        depth: u8,
    ) -> Result<Option<String>, QueryError> {
        let (Some(c), Some(m)) = (
            self.field_label(id, Some(class), depth)?,
            self.field_label(id, Some(method), depth)?,
        ) else {
            return Ok(None);
        };
        let line = match line {
            Some(f) => match self.field(id, f)? {
                Some(Value::Int(v)) => v,
                _ => 0,
            },
            None => 0,
        };
        let file = self.field_label(id, file, depth)?;
        Ok(Some(match (file, line > 0) {
            (Some(f), true) => format!("{c}.{m}() ({f}:{line})"),
            (Some(f), false) => format!("{c}.{m}() ({f})"),
            (None, true) => format!("{c}.{m}() {line}"),
            (None, false) => format!("{c}.{m}()"),
        }))
    }
}

/// The rule of `class`: the first of its class and superclasses that has one.
fn rule_of(objects: &Objects<'_, '_>, class: u32) -> Rule {
    let view = objects.view;
    let field = |name| nearest_field(view, class, name);
    let mut c = Some(class);
    while let Some(k) = c {
        let Some(info) = view.classes.get(k) else {
            break;
        };
        let rule = match objects.class_name(k) {
            "java.lang.String" => Some(Rule::String),
            "java.lang.StringBuilder" | "java.lang.StringBuffer" => {
                // The fields are in AbstractStringBuilder.
                field("value")
                    .zip(field("count"))
                    .map(|(value, count)| Rule::Builder {
                        value,
                        count,
                        coder: field("coder"),
                    })
            }
            "java.lang.Byte"
            | "java.lang.Character"
            | "java.lang.Short"
            | "java.lang.Integer"
            | "java.lang.Long"
            | "java.lang.Float"
            | "java.lang.Double"
            | "java.lang.Boolean"
            | "java.util.concurrent.atomic.AtomicInteger"
            | "java.util.concurrent.atomic.AtomicLong" => field("value").map(Rule::Value),
            "java.util.concurrent.atomic.AtomicBoolean" => field("value").map(Rule::AtomicBoolean),
            "java.lang.Enum" | "java.lang.Thread" | "java.lang.ThreadGroup" => {
                field("name").map(Rule::Named)
            }
            "java.io.File" => field("path").map(Rule::Named),
            "java.net.URL" => Some(Rule::Url([
                field("protocol"),
                field("authority"),
                field("path"),
                field("query"),
                field("ref"),
            ])),
            "java.lang.StackTraceElement" => {
                field("declaringClass")
                    .zip(field("methodName"))
                    .map(|(class, method)| Rule::Frame {
                        class,
                        method,
                        line: field("lineNumber"),
                        file: field("fileName"),
                    })
            }
            _ => None,
        };
        if let Some(r) = rule {
            return r;
        }
        c = info.super_index;
    }
    Rule::None
}

/// UTF-16 units as MAT prints them: ASCII 32 to 126 as is, the others `\uXXXX`; `...` after
/// an incomplete text.
fn escape(units: impl Iterator<Item = u16>, complete: bool) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for u in units {
        if (32..127).contains(&u) {
            s.push(char::from(u8::try_from(u).unwrap_or(b'?')));
        } else {
            let _ = write!(s, "\\u{u:04x}");
        }
    }
    if !complete {
        s.push_str("...");
    }
    s
}

/// A primitive as Java's `String.valueOf` prints it.
fn java_value(v: Value) -> String {
    match v {
        Value::Boolean(b) => b.to_string(),
        Value::Char(c) => {
            char::from_u32(u32::from(c)).map_or_else(|| "\u{fffd}".to_owned(), String::from)
        }
        Value::Byte(b) => b.to_string(),
        Value::Short(s) => s.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Long(l) => l.to_string(),
        Value::Float(f) => java_float(f64::from(f), &f.to_string(), &format!("{f:e}")),
        Value::Double(d) => java_float(d, &d.to_string(), &format!("{d:e}")),
        Value::Object(a) => format!("{a:#x}"),
    }
}

/// Java's `Double.toString` (and `Float.toString`) from the shortest digits Rust prints:
/// plain between 10^-3 and 10^7, else `d.dddE±n`; always a digit after the point.
fn java_float(v: f64, plain: &str, sci: &str) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let a = v.abs();
    if a == 0.0 || (1e-3..1e7).contains(&a) {
        let mut s = plain.to_owned();
        if !s.contains('.') {
            s.push_str(".0");
        }
        return s;
    }
    let (m, e) = sci.split_once('e').unwrap_or((sci, "0"));
    let mut s = m.to_owned();
    if !s.contains('.') {
        s.push_str(".0");
    }
    s.push('E');
    s.push_str(e);
    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::{BasicType, Value};

    use super::{Labeler, escape, java_value};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, C_STRING, TestHeap};

    #[test]
    fn java_prints_values() {
        assert_eq!(java_value(Value::Double(1e10)), "1.0E10");
        assert_eq!(java_value(Value::Double(1.5)), "1.5");
        assert_eq!(java_value(Value::Double(100.0)), "100.0");
        assert_eq!(java_value(Value::Double(1.25e-5)), "1.25E-5");
        assert_eq!(java_value(Value::Float(0.1)), "0.1");
        assert_eq!(java_value(Value::Double(-0.0)), "-0.0");
        assert_eq!(java_value(Value::Double(f64::NAN)), "NaN");
        assert_eq!(java_value(Value::Int(-7)), "-7");
        assert_eq!(java_value(Value::Char(u16::from(b'x'))), "x");
        assert_eq!(java_value(Value::Boolean(true)), "true");
        assert_eq!(
            escape("a\u{e9}\n".encode_utf16(), false),
            "a\\u00e9\\u000a..."
        );
    }

    #[test]
    fn labels_follow_the_class_rules() {
        let mut h = TestHeap::new();
        h.set_fields(
            C_STRING,
            &[("value", BasicType::Object), ("coder", BasicType::Byte)],
        );
        let text = h.byte_array(b"main");
        let name = h.typed_object(C_STRING, &[Value::Object(text), Value::Byte(0)]);
        let int = h.typed_class("java.lang.Integer", C_OBJECT, &[("value", BasicType::Int)]);
        let seven = h.typed_object(int, &[Value::Int(7)]);
        let en = h.typed_class("java.lang.Enum", C_OBJECT, &[("name", BasicType::Object)]);
        let color = h.typed_class("com.example.Color", en, &[]);
        let red = h.typed_object(color, &[Value::Object(name)]);
        let ab = h.typed_class(
            "java.util.concurrent.atomic.AtomicBoolean",
            C_OBJECT,
            &[("value", BasicType::Int)],
        );
        let yes = h.typed_object(ab, &[Value::Int(1)]);
        let asb = h.typed_class(
            "java.lang.AbstractStringBuilder",
            C_OBJECT,
            &[
                ("value", BasicType::Object),
                ("coder", BasicType::Byte),
                ("count", BasicType::Int),
            ],
        );
        let sb = h.typed_class("java.lang.StringBuilder", asb, &[]);
        let room = h.byte_array(b"ab\0\0\0\0");
        let builder = h.typed_object(sb, &[Value::Object(room), Value::Byte(0), Value::Int(2)]);
        let ste = h.typed_class(
            "java.lang.StackTraceElement",
            C_OBJECT,
            &[
                ("declaringClass", BasicType::Object),
                ("methodName", BasicType::Object),
                ("fileName", BasicType::Object),
                ("lineNumber", BasicType::Int),
            ],
        );
        let frame = h.typed_object(
            ste,
            &[
                Value::Object(name),
                Value::Object(name),
                Value::Object(0),
                Value::Int(12),
            ],
        );
        let chars = h.chars("x\ty");
        let zeros = h.chars("\0\0");
        let bytes = h.byte_array(b"ok\x01");
        let plain = h.object(C_OBJECT, &[]);
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let mut l = Labeler::new(&objects);
        let mut label = |a| l.label(built.id(a)).unwrap();
        assert_eq!(label(name).as_deref(), Some("main"));
        assert_eq!(label(seven).as_deref(), Some("7"));
        assert_eq!(label(red).as_deref(), Some("main"));
        assert_eq!(label(yes).as_deref(), Some("true"));
        assert_eq!(label(builder).as_deref(), Some("ab"));
        assert_eq!(label(frame).as_deref(), Some("main.main() 12"));
        assert_eq!(label(chars).as_deref(), Some("x\\u0009y"));
        assert_eq!(label(zeros), None);
        assert_eq!(label(bytes).as_deref(), Some("ok."));
        assert_eq!(label(plain), None);
        assert_eq!(label(int).as_deref(), Some("java.lang.Integer"));
    }
}

//! Objects read back from the dump and decoded: the seam every per-object query reads through.
//!
//! The index holds each object's class, size and references, not its field values. Those live
//! in the dump, so the engine reads an object's sub-record through an [`ObjectReader`] (the
//! CLI's and the app's is [`DumpReader`], over the dump file; a test or the browser build can
//! supply its own) and decodes it with the index's class table ([`Objects`]).
//!
//! Nothing is copied: a decoded [`Object`] borrows the buffer the record was read into, its
//! field names borrow the index's string table, and values are decoded as they are iterated.
//! The one exception is [`JavaString`], the text of a `java.lang.String`, which is built from two
//! records (the string and its array) and so has to be its own value.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;

use verne_hprof::{BasicType, IdSize, IdSlice, ObjectHeaderKind, Value, parse_object_header};
use verne_index::{
    ClassInfo, ClassTable, HeapView as IndexView, IndexError, MAX_OBJECT_READ, ObjectLocator,
};
use verne_store::DumpSource;

use crate::report::Text;
use crate::view::Strings;

/// Errors of the per-object queries.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueryError {
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Engine(#[from] crate::EngineError),
    /// No object has this id.
    #[error("there is no object {0}")]
    NoObject(u32),
    /// No object is at this address.
    #[error("there is no object at 0x{0:x}")]
    NoAddress(u64),
    /// The object's record is not an instance or array this decoder knows.
    #[error("the record of object {0} cannot be decoded")]
    Undecodable(u32),
    /// The query needs dominators, retained sizes or inbound references.
    #[error("the index has no full stage (dominators and retained sizes)")]
    NoFullStage,
    /// No class has this name.
    #[error("there is no class named {0:?}")]
    NoClass(String),
    /// A regular expression that does not compile.
    #[error("not a valid regular expression: {pattern:?} ({reason})")]
    BadPattern { pattern: String, reason: String },
}

/// Where the engine reads object records from.
pub trait ObjectReader {
    /// Reads the bytes `range` (clamped to the record) of the sub-record of object `id` into
    /// `buf`, replacing its contents, and returns the record's full length. `None` when `id`
    /// has no record of its own: class objects (their data is in the class table), the
    /// synthetic system class loader, and ids past the end.
    fn read_record(
        &self,
        id: u32,
        range: Range<u64>,
        buf: &mut Vec<u8>,
    ) -> Result<Option<u64>, QueryError>;
}

/// An [`ObjectReader`] over the dump itself, through the index's units (an
/// [`ObjectLocator`], which remembers offsets inside the units it walked). Remembers the last
/// record it found, so reading a large array in pieces finds it once.
pub struct DumpReader<'v, 'a, S: ?Sized> {
    view: &'v IndexView<'a>,
    src: &'v S,
    locator: RefCell<ObjectLocator>,
    /// `(id, file offset, length)` of the last record located.
    last: Cell<Option<(u32, u64, u64)>>,
}

impl<S: ?Sized> fmt::Debug for DumpReader<'_, '_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DumpReader").finish_non_exhaustive()
    }
}

impl<'v, 'a, S: DumpSource + ?Sized> DumpReader<'v, 'a, S> {
    pub fn new(view: &'v IndexView<'a>, src: &'v S) -> Self {
        Self {
            view,
            src,
            locator: RefCell::new(ObjectLocator::new()),
            last: Cell::new(None),
        }
    }
}

impl<S: DumpSource + ?Sized> ObjectReader for DumpReader<'_, '_, S> {
    fn read_record(
        &self,
        id: u32,
        range: Range<u64>,
        buf: &mut Vec<u8>,
    ) -> Result<Option<u64>, QueryError> {
        let (pos, len) = match self.last.get() {
            Some((i, pos, len)) if i == id => (pos, len),
            _ => {
                let found = self.locator.borrow_mut().locate(self.view, self.src, id)?;
                let Some((pos, len)) = found else {
                    return Ok(None);
                };
                self.last.set(Some((id, pos, len)));
                (pos, len)
            }
        };
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        let n = usize::try_from(end - start).map_err(|_| IndexError::Internal("read length"))?;
        buf.clear();
        buf.resize(n, 0);
        self.src
            .read_exact_at(pos + start, buf)
            .map_err(IndexError::from)?;
        Ok(Some(len))
    }
}

/// The longest header of an instance or array sub-record (8-byte ids).
const MAX_HEADER: u64 = 1 + 8 + 4 + 4 + 8;

/// One instance field, decoded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Field<'v> {
    /// The class that declares it.
    pub declared_in: u32,
    /// Its name (modified UTF-8 from the dump; empty for placeholder classes' fields).
    pub name: &'v [u8],
    pub value: Value,
}

impl Field<'_> {
    pub fn name(&self) -> Text<'_> {
        Text(self.name)
    }
}

/// The fields of an instance in HPROF order: its class's own fields first, then each
/// superclass's. Decoded from the record's bytes as they are iterated.
#[derive(Clone)]
pub struct Fields<'v, 'b> {
    classes: &'v ClassTable,
    strings: &'v dyn Strings,
    id_size: IdSize,
    class: Option<u32>,
    /// Position in the current class's declared fields.
    next: usize,
    data: &'b [u8],
    /// Classes left to visit (guards against a superclass cycle).
    guard: usize,
}

impl fmt::Debug for Fields<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fields")
            .field("class", &self.class)
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl<'v> Iterator for Fields<'v, '_> {
    type Item = Field<'v>;

    fn next(&mut self) -> Option<Field<'v>> {
        let id_size = self.id_size;
        loop {
            let class = self.class?;
            let info = self.classes.get(class)?;
            if let Some(fd) = info.fields.get(self.next) {
                self.next += 1;
                let (value, rest) = Value::decode(fd.ty, self.data, id_size).ok()?;
                self.data = rest;
                return Some(Field {
                    declared_in: class,
                    name: self.strings.get(fd.name_id).unwrap_or_default(),
                    value,
                });
            }
            self.next = 0;
            self.class = info
                .super_index
                .filter(|_| info.super_address != 0 && self.guard > 0);
            self.guard = self.guard.saturating_sub(1);
        }
    }
}

/// A decoded object.
#[derive(Debug, Clone)]
pub struct Object<'v, 'b> {
    pub id: u32,
    pub address: u64,
    /// Its class (`java.lang.Class` for class objects).
    pub class: u32,
    pub body: Body<'v, 'b>,
}

/// What an object holds.
#[derive(Debug, Clone)]
pub enum Body<'v, 'b> {
    Instance(Fields<'v, 'b>),
    /// `elements` holds the first elements read (all of them unless a limit was given).
    ObjectArray {
        length: u64,
        elements: IdSlice<'b>,
    },
    /// `data` holds the first elements read, big-endian.
    PrimitiveArray {
        element: BasicType,
        length: u64,
        data: &'b [u8],
    },
    /// A class object: its statics, loader and layout are in the class table.
    Class(&'v ClassInfo),
    /// The synthetic system class loader (no record in the dump).
    SystemLoader,
}

/// One element of a primitive array.
pub fn primitive_element(element: BasicType, data: &[u8], i: usize) -> Option<Value> {
    let size = usize::from(element.size(IdSize::U4));
    let at = i.checked_mul(size)?;
    Value::decode(element, data.get(at..)?, IdSize::U4)
        .ok()
        .map(|(v, _)| v)
}

/// The text of a `java.lang.String`, the one value decoding has to build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JavaString {
    /// The characters read, at most the limit asked for.
    pub text: String,
    /// The string's length in UTF-16 units.
    pub length: u64,
    /// Whether `text` is the whole string.
    pub complete: bool,
}

/// Decodes objects of one index through an [`ObjectReader`].
#[derive(Clone, Copy)]
pub struct Objects<'v, 'a> {
    pub view: &'v IndexView<'a>,
    reader: &'v dyn ObjectReader,
    string_class: Option<u32>,
}

impl fmt::Debug for Objects<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Objects").finish_non_exhaustive()
    }
}

impl<'v, 'a> Objects<'v, 'a> {
    pub fn new(view: &'v IndexView<'a>, reader: &'v dyn ObjectReader) -> Self {
        Self {
            view,
            reader,
            string_class: view.classes.by_name("java.lang.String").next(),
        }
    }

    /// Display name of class `class` (`?` if there is none).
    pub fn class_name(&self, class: u32) -> &'v str {
        self.view
            .classes
            .get(class)
            .map_or("?", |c| c.name.as_str())
    }

    /// Whether `class` is `java.lang.String`.
    pub fn is_string_class(&self, class: u32) -> bool {
        self.string_class == Some(class)
    }

    /// Whether `class` is `ancestor` or one of its subclasses.
    pub fn is_subclass(&self, class: u32, ancestor: u32) -> bool {
        let classes = self.view.classes;
        let mut c = Some(class);
        for _ in 0..=classes.len() {
            match c {
                Some(x) if x == ancestor => return true,
                Some(x) => {
                    c = classes
                        .get(x)
                        .and_then(|i| i.super_index.filter(|_| i.super_address != 0));
                }
                None => return false,
            }
        }
        false
    }

    /// The object at `address`, if there is one.
    pub fn id_at(&self, address: u64) -> Option<u32> {
        self.view.address_index.raw_id(address)
    }

    /// The fields of an instance of `class` whose field bytes are `data`.
    pub fn fields<'b>(&self, class: u32, data: &'b [u8]) -> Fields<'v, 'b> {
        Fields {
            classes: self.view.classes,
            strings: &self.view.strings,
            id_size: self.view.layout.id_size,
            class: Some(class),
            next: 0,
            data,
            guard: self.view.classes.len(),
        }
    }

    /// Reads and decodes object `id`. For arrays, reads at most `elements` elements (the rest
    /// of the record is not read). `buf` holds the record afterwards.
    pub fn read<'b>(
        &self,
        id: u32,
        elements: u64,
        buf: &'b mut Vec<u8>,
    ) -> Result<Object<'v, 'b>, QueryError> {
        let view = self.view;
        if id >= view.objects {
            return Err(QueryError::NoObject(id));
        }
        let class = view.class_of(id).ok_or(QueryError::NoObject(id))?;
        let address = view.address_of(id).unwrap_or(0);
        if id < view.address_index.class_count() {
            let info = view.classes.get(id).ok_or(QueryError::NoObject(id))?;
            return Ok(Object {
                id,
                address,
                class,
                body: Body::Class(info),
            });
        }
        if id == view.address_index.system_loader() {
            return Ok(Object {
                id,
                address,
                class,
                body: Body::SystemLoader,
            });
        }
        let id_size = view.layout.id_size;
        let limit = MAX_HEADER.saturating_add(elements.saturating_mul(8));
        let Some(len) = self
            .reader
            .read_record(id, 0..limit.min(MAX_OBJECT_READ), buf)?
        else {
            return Err(QueryError::Undecodable(id));
        };
        let header = parse_object_header(buf, id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        let payload_end = header.total_len().min(len);
        let start = usize::try_from(header.header_len).unwrap_or(usize::MAX);
        let body = match header.kind {
            ObjectHeaderKind::Instance { .. } => {
                // Instance records are small (the fields of one class chain); read all of it.
                if (buf.len() as u64) < payload_end {
                    self.reader
                        .read_record(id, 0..payload_end.min(MAX_OBJECT_READ), buf)?;
                }
                let data = buf.get(start..).unwrap_or_default();
                Body::Instance(self.fields(class, data))
            }
            ObjectHeaderKind::ObjectArray { length, .. } => {
                let size = usize::from(BasicType::Object.size(id_size));
                let data = buf.get(start..).unwrap_or_default();
                let n = data.len() / size;
                let n = n.min(usize::try_from(elements).unwrap_or(usize::MAX));
                Body::ObjectArray {
                    length: u64::from(length),
                    elements: IdSlice::new(data.get(..n * size).unwrap_or_default(), id_size),
                }
            }
            ObjectHeaderKind::PrimitiveArray {
                element_type: element,
                length,
            } => {
                let size = usize::from(element.size(id_size));
                let data = buf.get(start..).unwrap_or_default();
                let n = (data.len() / size).min(usize::try_from(elements).unwrap_or(usize::MAX));
                Body::PrimitiveArray {
                    element,
                    length: u64::from(length),
                    data: data.get(..n * size).unwrap_or_default(),
                }
            }
        };
        Ok(Object {
            id,
            address,
            class,
            body,
        })
    }

    /// Calls `f(index, element address)` for every element of object array `id` from index
    /// `from` on, reading the record in pieces, until `f` returns `false`.
    pub fn for_each_element(
        &self,
        id: u32,
        from: u64,
        mut f: impl FnMut(u64, u64) -> bool,
    ) -> Result<(), QueryError> {
        const PIECE: u64 = 1 << 20;
        let id_size = self.view.layout.id_size;
        let size = u64::from(BasicType::Object.size(id_size));
        let mut buf = Vec::new();
        let Some(_) = self.reader.read_record(id, 0..MAX_HEADER, &mut buf)? else {
            return Err(QueryError::Undecodable(id));
        };
        let header = parse_object_header(&buf, id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        let ObjectHeaderKind::ObjectArray { length, .. } = header.kind else {
            return Err(QueryError::Undecodable(id));
        };
        let length = u64::from(length);
        let mut i = from;
        while i < length {
            let n = (length - i).min(PIECE / size);
            let at = header.header_len + i * size;
            self.reader.read_record(id, at..at + n * size, &mut buf)?;
            let piece = IdSlice::new(&buf, id_size);
            if piece.is_empty() {
                break;
            }
            for a in &piece {
                if !f(i, a) {
                    return Ok(());
                }
                i += 1;
            }
        }
        Ok(())
    }

    /// The text of the `java.lang.String` `id` (JDK 8 `char[]`, or JDK 9+ `byte[]` with its
    /// `coder`), at most `max_chars` UTF-16 units of it. `None` if `id` is not a string or its
    /// value cannot be read.
    pub fn string(&self, id: u32, max_chars: usize) -> Result<Option<JavaString>, QueryError> {
        if !self
            .view
            .class_of(id)
            .is_some_and(|c| self.is_string_class(c))
        {
            return Ok(None);
        }
        let mut buf = Vec::new();
        let o = self.read(id, 0, &mut buf)?;
        let Body::Instance(fields) = o.body else {
            return Ok(None);
        };
        let (mut value, mut utf16) = (0u64, false);
        for f in fields {
            if !self.is_string_class(f.declared_in) {
                continue;
            }
            match (f.name, f.value) {
                (b"value", Value::Object(a)) => value = a,
                (b"coder", Value::Byte(c)) => utf16 = c == 1,
                _ => {}
            }
        }
        let Some(array) = self.id_at(value) else {
            return Ok(None);
        };
        let mut abuf = Vec::new();
        let limit = max_chars as u64 * if utf16 { 2 } else { 1 };
        let a = self.read(array, limit, &mut abuf)?;
        let Body::PrimitiveArray {
            element,
            length,
            data,
        } = a.body
        else {
            return Ok(None);
        };
        let (text, units) = match element {
            // JDK 8: big-endian UTF-16 like every HPROF array.
            BasicType::Char => (decode_utf16(data, u16::from_be_bytes), length),
            // JDK 9+ UTF16 coder: the JVM's native order (little-endian on x86_64 and aarch64).
            BasicType::Byte if utf16 => (decode_utf16(data, u16::from_le_bytes), length / 2),
            BasicType::Byte => (data.iter().map(|&b| char::from(b)).collect(), length),
            _ => return Ok(None),
        };
        let read = match element {
            BasicType::Char => data.len() as u64 / 2,
            _ if utf16 => data.len() as u64 / 2,
            _ => data.len() as u64,
        };
        Ok(Some(JavaString {
            text,
            length: units,
            complete: read >= units,
        }))
    }
}

fn decode_utf16(data: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = data.as_chunks::<2>().0.iter().map(|&c| unit(c));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

//! Objects read back from the dump and decoded: the seam every per-object query reads through.
//!
//! The index holds each object's class, size and references, not its field values. Those live
//! in the dump, so the engine reads an object's sub-record through an [`ObjectReader`] (the
//! CLI's and the app's is [`DumpReader`], over the dump file; a test or the browser build can
//! supply its own) and decodes it with the index's class table ([`Objects`]).
//!
//! Nothing is copied: a decoded [`Object`] borrows the record's bytes where the reader has them
//! (the mapped dump, or a dump in memory: [`ObjectReader::lend_record`]), else the buffer the
//! record was read into (positional reads, `--no-mmap`); its field names borrow the index's
//! string table, and values are decoded as they are iterated. The one exception is
//! [`JavaString`], the text of a `java.lang.String`, which is built from two records (the string
//! and its array) and so has to be its own value.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;

use verne_hprof::{BasicType, IdSize, IdSlice, ObjectHeaderKind, Value, parse_object_header};
use verne_index::{
    ClassInfo, ClassTable, HeapView as IndexView, IndexError, MAX_OBJECT_READ, ObjectLocator,
    ObjectRecord, RecordOptions, for_each_record,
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
    /// The reader cannot walk the dump ([`ObjectReader::dump_source`] is `None`).
    #[error("the object reader has no dump to walk")]
    NoDump,
}

/// Where [`ObjectReader::lend_record`] put a record's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordBytes<'r> {
    /// Borrowed from where the reader holds the dump (mapped, or in memory): nothing copied.
    Lent(&'r [u8]),
    /// Read into the caller's buffer, which holds exactly them.
    InBuffer,
}

impl<'r> RecordBytes<'r> {
    /// The bytes: lent, or those of `buf` (the buffer passed to the call).
    pub fn bytes<'b>(self, buf: &'b [u8]) -> &'b [u8]
    where
        'r: 'b,
    {
        match self {
            Self::Lent(b) => b,
            Self::InBuffer => buf,
        }
    }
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

    /// The bytes `range` (clamped to the record) of the sub-record of object `id`, and the
    /// record's full length, as [`read_record`](Self::read_record) gives them: lent from the
    /// reader's own copy of the dump when it has one (a mapping, memory), else read into `buf`
    /// ([`RecordBytes::InBuffer`]). The default reads into `buf`.
    fn lend_record<'r>(
        &'r self,
        id: u32,
        range: Range<u64>,
        buf: &mut Vec<u8>,
    ) -> Result<Option<(RecordBytes<'r>, u64)>, QueryError> {
        Ok(self
            .read_record(id, range, buf)?
            .map(|len| (RecordBytes::InBuffer, len)))
    }

    /// The dump the records are read from, for passes over all of them
    /// ([`Objects::for_each_record`]). `None` (the default) when the reader has no dump of its
    /// own to walk.
    fn dump_source(&self) -> Option<&dyn DumpSource> {
        None
    }
}

/// An [`ObjectReader`] over the dump itself: finds records through the index's checkpoints (an
/// [`ObjectLocator`]) and lends their bytes from the dump when the source is mapped or in
/// memory ([`DumpSource::as_slice`]), else reads them. Remembers the last record it found, so
/// reading a large array in pieces finds it once.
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
        Self::with_locator(view, src, ObjectLocator::new())
    }

    /// A reader that goes on from what `locator` learned (offsets inside the units it walked,
    /// for the same dump and index): a [`crate::Session`] keeps locators between queries.
    pub fn with_locator(view: &'v IndexView<'a>, src: &'v S, locator: ObjectLocator) -> Self {
        Self {
            view,
            src,
            locator: RefCell::new(locator),
            last: Cell::new(None),
        }
    }

    /// The locator, with what it learned, for the next reader.
    pub fn into_locator(self) -> ObjectLocator {
        self.locator.into_inner()
    }
}

impl<S: DumpSource + ?Sized> DumpReader<'_, '_, S> {
    /// File offset and length of `id`'s record, and the part `range` of it (clamped), as file
    /// offsets.
    fn locate(&self, id: u32, range: &Range<u64>) -> Result<Option<(u64, u64, u64)>, QueryError> {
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
        Ok(Some((pos + start, pos + end, len)))
    }
}

impl<S: DumpSource + ?Sized> ObjectReader for DumpReader<'_, '_, S> {
    fn read_record(
        &self,
        id: u32,
        range: Range<u64>,
        buf: &mut Vec<u8>,
    ) -> Result<Option<u64>, QueryError> {
        let Some((start, end, len)) = self.locate(id, &range)? else {
            return Ok(None);
        };
        let n = usize::try_from(end - start).map_err(|_| IndexError::Internal("read length"))?;
        buf.clear();
        buf.resize(n, 0);
        self.src
            .read_exact_at(start, buf)
            .map_err(IndexError::from)?;
        Ok(Some(len))
    }

    fn lend_record<'r>(
        &'r self,
        id: u32,
        range: Range<u64>,
        buf: &mut Vec<u8>,
    ) -> Result<Option<(RecordBytes<'r>, u64)>, QueryError> {
        let Some(all) = self.src.as_slice() else {
            return Ok(self
                .read_record(id, range, buf)?
                .map(|len| (RecordBytes::InBuffer, len)));
        };
        let Some((start, end, len)) = self.locate(id, &range)? else {
            return Ok(None);
        };
        let bytes = usize::try_from(start)
            .ok()
            .zip(usize::try_from(end).ok())
            .and_then(|(s, e)| all.get(s..e))
            .ok_or(IndexError::DumpChanged)?;
        Ok(Some((RecordBytes::Lent(bytes), len)))
    }

    fn dump_source(&self) -> Option<&dyn DumpSource> {
        Some(&self.src)
    }
}

/// The longest header of an instance or array sub-record (8-byte ids).
const MAX_HEADER: u64 = 1 + 8 + 4 + 4 + 8;
/// Bytes of a record asked for at least, before its kind is known: a whole instance, nearly
/// always, so a positional read is one call, not two (costs nothing when the bytes are lent).
const FIRST_READ: u64 = 512;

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

impl<'b> Fields<'_, 'b> {
    /// The field bytes not yet decoded: all of the instance's field data before iterating.
    pub fn data(&self) -> &'b [u8] {
        self.data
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

/// Some elements of an array, as [`Objects::array_range`] reads them.
#[derive(Debug, Clone, Copy)]
pub struct ArrayRange<'b> {
    /// `Object` for an object array.
    pub element: BasicType,
    /// The array's length.
    pub length: u64,
    /// The elements read, as in the dump (big-endian; ids of the dump's size).
    pub data: &'b [u8],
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

/// Decodes object records with an index's class table, reading nothing ([`Objects::decoder`]).
#[derive(Clone, Copy)]
pub struct Decoder<'v, 'a> {
    pub view: &'v IndexView<'a>,
}

impl fmt::Debug for Decoder<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl<'v> Decoder<'v, '_> {
    /// The fields of an instance of `class` whose field bytes are `data`.
    pub fn fields<'b>(self, class: u32, data: &'b [u8]) -> Fields<'v, 'b> {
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

    /// The body of an object of `class` whose record (or its first part) is `record`, with at
    /// most `elements` array elements.
    fn body<'b>(
        self,
        class: u32,
        header: &verne_hprof::ObjectHeader,
        record: &'b [u8],
        elements: u64,
    ) -> Body<'v, 'b> {
        let id_size = self.view.layout.id_size;
        let start = usize::try_from(header.header_len).unwrap_or(usize::MAX);
        match header.kind {
            ObjectHeaderKind::Instance { .. } => {
                let data = record.get(start..).unwrap_or_default();
                Body::Instance(self.fields(class, data))
            }
            ObjectHeaderKind::ObjectArray { length, .. } => {
                let size = usize::from(BasicType::Object.size(id_size));
                let data = record.get(start..).unwrap_or_default();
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
                let data = record.get(start..).unwrap_or_default();
                let n = (data.len() / size).min(usize::try_from(elements).unwrap_or(usize::MAX));
                Body::PrimitiveArray {
                    element,
                    length: u64::from(length),
                    data: data.get(..n * size).unwrap_or_default(),
                }
            }
        }
    }

    /// Decodes object `id` from its whole record `record` (as [`Objects::for_each_record`]
    /// hands it over), with at most `elements` array elements. Nothing is read or copied.
    pub fn decode<'b>(
        self,
        id: u32,
        record: &'b [u8],
        elements: u64,
    ) -> Result<Object<'v, 'b>, QueryError> {
        let view = self.view;
        let class = view.class_of(id).ok_or(QueryError::NoObject(id))?;
        let header = parse_object_header(record, view.layout.id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        Ok(Object {
            id,
            address: view.address_of(id).unwrap_or(0),
            class,
            body: self.body(class, &header, record, elements),
        })
    }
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
        self.decoder().fields(class, data)
    }

    /// The decoding half of these objects, which reads nothing: `Copy` and `Sync`, for the
    /// workers of [`Objects::for_each_record`].
    pub fn decoder(&self) -> Decoder<'v, 'a> {
        Decoder { view: self.view }
    }

    /// Reads and decodes object `id`. For arrays, reads at most `elements` elements (the rest
    /// of the record is not read). The object borrows the record's bytes from the reader when
    /// it lends them, else from `buf`, which holds the record afterwards.
    pub fn read<'b>(
        &self,
        id: u32,
        elements: u64,
        buf: &'b mut Vec<u8>,
    ) -> Result<Object<'v, 'b>, QueryError>
    where
        'v: 'b,
    {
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
        let limit = MAX_HEADER
            .saturating_add(elements.saturating_mul(8))
            .clamp(FIRST_READ, MAX_OBJECT_READ);
        let Some((mut got, len)) = self.reader.lend_record(id, 0..limit, buf)? else {
            return Err(QueryError::Undecodable(id));
        };
        let header = parse_object_header(got.bytes(buf), id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        let payload_end = header.total_len().min(len).min(MAX_OBJECT_READ);
        if matches!(header.kind, ObjectHeaderKind::Instance { .. })
            && (got.bytes(buf).len() as u64) < payload_end
        {
            // Instance records are small (the fields of one class chain); read all of it.
            got = self
                .reader
                .lend_record(id, 0..payload_end, buf)?
                .ok_or(QueryError::Undecodable(id))?
                .0;
        }
        let buf: &'b [u8] = buf;
        let record = got.bytes(buf);
        let body = self.decoder().body(class, &header, record, elements);
        Ok(Object {
            id,
            address,
            class,
            body,
        })
    }

    /// Decodes object `id` from its whole record `record` (as [`Objects::for_each_record`]
    /// hands it over), with at most `elements` array elements. Nothing is read or copied.
    pub fn decode<'b>(
        &self,
        id: u32,
        record: &'b [u8],
        elements: u64,
    ) -> Result<Object<'v, 'b>, QueryError> {
        self.decoder().decode(id, record, elements)
    }

    /// Calls `visit(state, record)` for every instance and array of the classes `classes`
    /// flags (by class index; `None`: all), in parallel over the dump's units with
    /// `threads` workers (`0`: one per core), each with its own `state` from `init`; returns
    /// the workers' states for the caller to merge (see [`verne_index::for_each_record`]).
    /// Records are lent from the dump when it is mapped or in memory. Decode one with
    /// [`Objects::decode`].
    pub fn for_each_record<W: Send>(
        &self,
        classes: Option<&[bool]>,
        threads: usize,
        init: impl Fn() -> W + Sync,
        visit: impl Fn(&mut W, ObjectRecord<'_>) -> Result<(), IndexError> + Sync,
    ) -> Result<Vec<W>, QueryError> {
        let src = self.reader.dump_source().ok_or(QueryError::NoDump)?;
        let opts = RecordOptions {
            threads,
            ..RecordOptions::default()
        };
        Ok(for_each_record(
            self.view, src, classes, None, &opts, init, visit,
        )?)
    }

    /// Calls `f(index, element address)` for every element of object array `id` from index
    /// `from` on, until `f` returns `false`. A record lent from a mapped dump is walked in
    /// place; one read into a buffer is read in pieces, the first small and each next twice as
    /// large (up to 1 MiB), so a caller that stops after a few elements reads about as many as
    /// it looked at.
    pub fn for_each_element(
        &self,
        id: u32,
        from: u64,
        mut f: impl FnMut(u64, u64) -> bool,
    ) -> Result<(), QueryError> {
        const FIRST: u64 = 4 << 10;
        const PIECE: u64 = 1 << 20;
        let id_size = self.view.layout.id_size;
        let size = u64::from(BasicType::Object.size(id_size));
        let mut buf = Vec::new();
        let Some((got, _)) = self.reader.lend_record(id, 0..MAX_HEADER, &mut buf)? else {
            return Err(QueryError::Undecodable(id));
        };
        let header = parse_object_header(got.bytes(&buf), id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        let ObjectHeaderKind::ObjectArray { length, .. } = header.kind else {
            return Err(QueryError::Undecodable(id));
        };
        let length = u64::from(length);
        // Lent bytes come in one piece; read ones in pieces growing from `FIRST` to `PIECE`.
        let lent = matches!(got, RecordBytes::Lent(_));
        let mut i = from;
        let mut piece_bytes = FIRST;
        while i < length {
            let n = if lent {
                length - i
            } else {
                (length - i).min(piece_bytes / size).max(1)
            };
            piece_bytes = (piece_bytes * 2).min(PIECE);
            let at = header.header_len + i * size;
            let Some((got, _)) = self.reader.lend_record(id, at..at + n * size, &mut buf)? else {
                break;
            };
            let piece = IdSlice::new(got.bytes(&buf), id_size);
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

    /// Elements `from..from + count` of array `id` (clamped to its length), read on their own
    /// (lent from a mapped dump, else read into `buf`):
    /// the element type (`Object` for an object array), the array's length, and the elements'
    /// bytes as in the dump (big-endian; ids of the dump's size for an object array). `None`
    /// when `id` is not an array with a record.
    pub fn array_range<'b>(
        &self,
        id: u32,
        from: u64,
        count: u64,
        buf: &'b mut Vec<u8>,
    ) -> Result<Option<ArrayRange<'b>>, QueryError>
    where
        'v: 'b,
    {
        let id_size = self.view.layout.id_size;
        if id >= self.view.objects {
            return Err(QueryError::NoObject(id));
        }
        let Some((got, _)) = self.reader.lend_record(id, 0..MAX_HEADER, buf)? else {
            return Ok(None);
        };
        let header = parse_object_header(got.bytes(buf), id_size)
            .ok()
            .flatten()
            .ok_or(QueryError::Undecodable(id))?;
        let (ty, length) = match header.kind {
            ObjectHeaderKind::ObjectArray { length, .. } => (BasicType::Object, length),
            ObjectHeaderKind::PrimitiveArray {
                element_type,
                length,
            } => (element_type, length),
            ObjectHeaderKind::Instance { .. } => return Ok(None),
        };
        let length = u64::from(length);
        let size = u64::from(ty.size(id_size));
        let start = from.min(length);
        let end = start.saturating_add(count).min(length);
        let bytes = (end - start).saturating_mul(size).min(MAX_OBJECT_READ);
        let at = header.header_len + start * size;
        let Some((got, _)) = self.reader.lend_record(id, at..at + bytes, buf)? else {
            return Ok(None);
        };
        Ok(Some(ArrayRange {
            element: ty,
            length,
            data: got.bytes(buf),
        }))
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

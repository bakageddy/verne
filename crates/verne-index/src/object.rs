//! Reading single objects back from the dump: finding an object's sub-record from its raw id,
//! reading a field of an instance, and decoding `java.lang.String` values (thread names).
//!
//! An object is found through the units: raw ids of non-class objects are in file order, and
//! pass 1 counted the objects of every unit, so the unit holding raw id `x` is a binary search
//! away. The unit is then walked one sub-record header at a time (payloads are skipped), so the
//! cost is one read of at most the unit's length, whatever the objects in it. When the source
//! has the dump as a slice (mapped), the walk and the field reads use it directly and nothing is
//! read or copied, except by [`HeapView::read_object`], whose contract is a copy into `buf`.

use verne_hprof::{BasicType, SubRecord, SubRecordLen, SubRecords, Value, sub_record_len, sub_tag};
use verne_store::DumpSource;

use crate::error::IndexError;
use crate::index::HeapIndex;
use crate::scan::Scan;
use crate::view::HeapView;

/// Largest sub-record [`HeapView::read_object`] returns (bigger ones give `None`).
pub const MAX_OBJECT_READ: u64 = 1 << 20;
/// Bytes read at a time while walking a unit.
const WALK_WINDOW: u64 = 1 << 20;
/// Longest string [`HeapView::string_value`] decodes, in characters.
pub const MAX_STRING_CHARS: usize = 1024;

/// The walk position inside a unit, with a window of bytes read ahead (unused when the source
/// has a slice).
struct Window {
    buf: Vec<u8>,
    start: u64,
}

impl Window {
    /// The bytes at `pos..` that are in the window (refilling it at `pos` when fewer than
    /// `need` of them are), at most up to `end`.
    fn at<'s, 'w, S: DumpSource + ?Sized>(
        &'w mut self,
        src: &'s S,
        pos: u64,
        need: u64,
        end: u64,
    ) -> Result<&'s [u8], IndexError>
    where
        'w: 's,
    {
        if let Some(all) = src.as_slice() {
            return usize::try_from(pos)
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(p, e)| all.get(p..e))
                .ok_or(IndexError::DumpChanged);
        }
        let have_end = self.start + self.buf.len() as u64;
        if pos < self.start || pos + need.min(end - pos) > have_end {
            let len = WALK_WINDOW.max(need).min(end - pos);
            self.buf.resize(
                usize::try_from(len).map_err(|_| IndexError::Internal("window"))?,
                0,
            );
            src.read_exact_at(pos, &mut self.buf)?;
            self.start = pos;
        }
        let from = usize::try_from(pos - self.start).map_err(|_| IndexError::Internal("window"))?;
        Ok(self.buf.get(from..).unwrap_or_default())
    }
}

/// Whether a sub-record tag is an instance or array (what pass 1 numbers).
fn is_object(tag: u8) -> bool {
    matches!(
        tag,
        sub_tag::INSTANCE_DUMP
            | sub_tag::OBJECT_ARRAY_DUMP
            | sub_tag::PRIMITIVE_ARRAY_DUMP
            | sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP
    )
}

impl HeapView<'_> {
    /// File offset and length of the sub-record of raw id `raw` (an instance or array; `None`
    /// for class objects and the synthetic system class loader).
    pub fn locate_object<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        raw: u32,
    ) -> Result<Option<(u64, u64)>, IndexError> {
        let index = &self.address_index;
        if raw < index.class_count() || raw >= index.system_loader() {
            return Ok(None);
        }
        let mut ordinal = u64::from(raw - index.class_count());
        let mut unit = None;
        for (u, &count) in self.units.iter().zip(self.unit_objects) {
            if ordinal < u64::from(count) {
                unit = Some(*u);
                break;
            }
            ordinal -= u64::from(count);
        }
        let Some(unit) = unit else {
            return Ok(None);
        };
        let id_size = self.layout.id_size;
        let mut w = Window {
            buf: Vec::new(),
            start: 0,
        };
        let mut pos = unit.start;
        let mut need = 64u64;
        while pos < unit.end {
            let bytes = w.at(src, pos, need, unit.end)?;
            let len = match sub_record_len(bytes, id_size)? {
                SubRecordLen::Known(n) => n,
                SubRecordLen::NeedBytes(n) if n > need && pos + n <= unit.end => {
                    need = n;
                    continue;
                }
                SubRecordLen::NeedBytes(_) => return Err(IndexError::DumpChanged),
            };
            need = 64;
            if bytes.first().copied().is_some_and(is_object) {
                if ordinal == 0 {
                    return Ok(Some((pos, len)));
                }
                ordinal -= 1;
            }
            pos += len;
        }
        Err(IndexError::DumpChanged)
    }

    /// The sub-record of raw id `raw`, if it is an instance or array of at most
    /// [`MAX_OBJECT_READ`] bytes: borrowed from the source's slice, else read into `buf`.
    fn object_bytes<'b, S: DumpSource + ?Sized>(
        &self,
        src: &'b S,
        raw: u32,
        buf: &'b mut Vec<u8>,
    ) -> Result<Option<&'b [u8]>, IndexError> {
        if let Some(all) = src.as_slice() {
            let Some((pos, len)) = self.locate_object(src, raw)? else {
                return Ok(None);
            };
            if len > MAX_OBJECT_READ {
                return Ok(None);
            }
            let bytes = usize::try_from(pos)
                .ok()
                .zip(usize::try_from(pos + len).ok())
                .and_then(|(p, e)| all.get(p..e))
                .ok_or(IndexError::DumpChanged)?;
            return Ok(Some(bytes));
        }
        Ok(self.read_object(src, raw, buf)?.then_some(buf.as_slice()))
    }

    /// Reads the sub-record of raw id `raw` into `buf` (reused across calls), if it is an
    /// instance or array of at most [`MAX_OBJECT_READ`] bytes. Returns whether it did.
    pub fn read_object<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        raw: u32,
        buf: &mut Vec<u8>,
    ) -> Result<bool, IndexError> {
        let Some((pos, len)) = self.locate_object(src, raw)? else {
            return Ok(false);
        };
        if len > MAX_OBJECT_READ {
            return Ok(false);
        }
        buf.resize(
            usize::try_from(len).map_err(|_| IndexError::Internal("len"))?,
            0,
        );
        src.read_exact_at(pos, buf)?;
        Ok(true)
    }

    /// The field `field` declared by the class named `declared_in` (or any class when `None`)
    /// of the instance at `address`, decoded. `buf` is scratch space for the record.
    pub fn instance_field<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        address: u64,
        declared_in: Option<&str>,
        field: &str,
        buf: &mut Vec<u8>,
    ) -> Result<Option<Value>, IndexError> {
        let Some(raw) = self.address_index.raw_id(address) else {
            return Ok(None);
        };
        let Some(bytes) = self.object_bytes(src, raw, buf)? else {
            return Ok(None);
        };
        let id_size = self.layout.id_size;
        let Some(Ok((_, SubRecord::Instance(inst)))) = SubRecords::new(bytes, id_size).next()
        else {
            return Ok(None);
        };
        let Some(mut class) = self.address_index.class_index(inst.class_id) else {
            return Ok(None);
        };
        // HPROF field data: the class's own fields first, then each superclass's.
        let mut offset = 0usize;
        let mut guard = self.classes.len();
        loop {
            let Some(c) = self.classes.get(class) else {
                return Ok(None);
            };
            let here = declared_in.is_none_or(|n| n == c.name);
            for fd in &c.fields {
                if here && self.strings.get(fd.name_id) == Some(field.as_bytes()) {
                    let data = inst.field_bytes.get(offset..).unwrap_or_default();
                    return Ok(Value::decode(fd.ty, data, id_size).ok().map(|(v, _)| v));
                }
                offset += usize::from(fd.ty.size(id_size));
            }
            match c.super_index {
                Some(s) if guard > 0 => {
                    class = s;
                    guard -= 1;
                }
                _ => return Ok(None),
            }
        }
    }

    /// The value of the `java.lang.String` at `address` (JDK 8 `char[]` or JDK 9+ `byte[]`
    /// with `coder`), cut at [`MAX_STRING_CHARS`] characters. `buf` is scratch space.
    pub fn string_value<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        address: u64,
        buf: &mut Vec<u8>,
    ) -> Result<Option<String>, IndexError> {
        let string = Some("java.lang.String");
        let Some(Value::Object(array)) = self.instance_field(src, address, string, "value", buf)?
        else {
            return Ok(None);
        };
        let utf16 = matches!(
            self.instance_field(src, address, string, "coder", buf)?,
            Some(Value::Byte(1))
        );
        let Some(raw) = self.address_index.raw_id(array) else {
            return Ok(None);
        };
        let Some(bytes) = self.object_bytes(src, raw, buf)? else {
            return Ok(None);
        };
        let Some(Ok((_, SubRecord::PrimitiveArray(a)))) =
            SubRecords::new(bytes, self.layout.id_size).next()
        else {
            return Ok(None);
        };
        let text = match a.element_type {
            // JDK 8: big-endian UTF-16 like every HPROF array.
            BasicType::Char => decode_utf16(a.data, u16::from_be_bytes),
            // JDK 9+ UTF16 coder: the JVM's native order (little-endian on x86_64 and aarch64).
            BasicType::Byte if utf16 => decode_utf16(a.data, u16::from_le_bytes),
            BasicType::Byte => a
                .data
                .iter()
                .take(MAX_STRING_CHARS)
                .map(|&b| char::from(b))
                .collect(),
            _ => return Ok(None),
        };
        Ok(Some(text))
    }

    /// The name of the `java.lang.Thread` at `address`, if it can be read. `buf` is scratch
    /// space.
    pub fn thread_name<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        address: u64,
        buf: &mut Vec<u8>,
    ) -> Result<Option<String>, IndexError> {
        match self.instance_field(src, address, Some("java.lang.Thread"), "name", buf)? {
            Some(Value::Object(addr)) if addr != 0 => self.string_value(src, addr, buf),
            _ => Ok(None),
        }
    }
}

/// The same reads on an in-memory index, with the string table of its scan.
impl HeapIndex {
    /// See [`HeapView::locate_object`].
    pub fn locate_object<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        scan: &Scan,
        raw: u32,
    ) -> Result<Option<(u64, u64)>, IndexError> {
        self.view(&scan.strings)?.locate_object(src, raw)
    }

    /// See [`HeapView::read_object`].
    pub fn read_object<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        scan: &Scan,
        raw: u32,
        buf: &mut Vec<u8>,
    ) -> Result<bool, IndexError> {
        self.view(&scan.strings)?.read_object(src, raw, buf)
    }

    /// See [`HeapView::instance_field`].
    pub fn instance_field<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        scan: &Scan,
        address: u64,
        declared_in: Option<&str>,
        field: &str,
        buf: &mut Vec<u8>,
    ) -> Result<Option<Value>, IndexError> {
        self.view(&scan.strings)?
            .instance_field(src, address, declared_in, field, buf)
    }

    /// See [`HeapView::string_value`].
    pub fn string_value<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        scan: &Scan,
        address: u64,
        buf: &mut Vec<u8>,
    ) -> Result<Option<String>, IndexError> {
        self.view(&scan.strings)?.string_value(src, address, buf)
    }

    /// See [`HeapView::thread_name`].
    pub fn thread_name<S: DumpSource + ?Sized>(
        &self,
        src: &S,
        scan: &Scan,
        address: u64,
        buf: &mut Vec<u8>,
    ) -> Result<Option<String>, IndexError> {
        self.view(&scan.strings)?.thread_name(src, address, buf)
    }
}

fn decode_utf16(data: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = data
        .as_chunks::<2>()
        .0
        .iter()
        .take(MAX_STRING_CHARS)
        .map(|&c| unit(c));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

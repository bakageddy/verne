//! Instance fields found once per class and read many times: a field named by the class that
//! declares it resolves, for every class that inherits it, to a byte offset into the instance's
//! field data ([`FieldAt`]), so a pass over millions of records reads each value at a known
//! place instead of looking names up per object.
//!
//! HPROF lays an instance's field data out as its class's own fields, then its superclass's,
//! and so on up to `java.lang.Object`; references are identifier-sized.

use verne_hprof::{BasicType, IdSize, Value};
use verne_index::HeapView as IndexView;

/// Where a field lives in the field data of instances of one class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldAt {
    pub(crate) offset: u32,
    pub(crate) ty: BasicType,
}

impl FieldAt {
    /// The value in `data` (an instance's field data), if it is long enough.
    pub(crate) fn value(self, data: &[u8], id_size: IdSize) -> Option<Value> {
        let at = data.get(self.offset as usize..)?;
        Value::decode(self.ty, at, id_size).ok().map(|(v, _)| v)
    }
}

/// The field `name` of instances of `class`, as the class named `from` (an ancestor of
/// `class`, or itself) sees it: declared by `from` or by the nearest of its superclasses that
/// declares one of that name. Fields of that name in classes between `class` and `from`
/// (shadowing it) are not it.
pub(crate) fn inherited_field(
    view: &IndexView<'_>,
    class: u32,
    from: &str,
    name: &str,
) -> Option<FieldAt> {
    let id_size = view.layout.id_size;
    let mut offset = 0u32;
    let mut reached = false;
    let mut c = Some(class);
    for _ in 0..=view.classes.len() {
        let info = view.classes.get(c?)?;
        reached |= info.name == from;
        if reached {
            let mut at = offset;
            for f in &info.fields {
                if view.strings.get(f.name_id) == Some(name.as_bytes()) {
                    return Some(FieldAt {
                        offset: at,
                        ty: f.ty,
                    });
                }
                at += u32::from(f.ty.size(id_size));
            }
        }
        offset += own_field_bytes(info, id_size);
        c = info.super_index.filter(|_| info.super_address != 0);
    }
    None
}

/// Bytes of the fields `info` declares itself.
fn own_field_bytes(info: &verne_index::ClassInfo, id_size: IdSize) -> u32 {
    info.fields
        .iter()
        .map(|f| u32::from(f.ty.size(id_size)))
        .sum()
}

/// The field `name` of instances of `class`: the nearest declaration from `class` up.
pub(crate) fn nearest_field(view: &IndexView<'_>, class: u32, name: &str) -> Option<FieldAt> {
    let id_size = view.layout.id_size;
    let mut offset = 0u32;
    let mut c = Some(class);
    for _ in 0..=view.classes.len() {
        let info = view.classes.get(c?)?;
        let mut at = offset;
        for f in &info.fields {
            if view.strings.get(f.name_id) == Some(name.as_bytes()) {
                return Some(FieldAt {
                    offset: at,
                    ty: f.ty,
                });
            }
            at += u32::from(f.ty.size(id_size));
        }
        offset = at;
        c = info.super_index.filter(|_| info.super_address != 0);
    }
    None
}

/// The field data of an instance record (as [`crate::Objects::for_each_record`] lends it:
/// the whole sub-record, tag first); `None` for arrays.
pub(crate) fn instance_data(record: &[u8], id_size: IdSize) -> Option<&[u8]> {
    let id = id_size.bytes_usize();
    if record.first() != Some(&verne_hprof::sub_tag::INSTANCE_DUMP) {
        return None;
    }
    // tag, id, u4 serial, id class, u4 length, data
    record.get(1 + id + 4 + id + 4..)
}

/// An array record's length and the bytes of its elements (from a whole sub-record).
#[derive(Debug, Clone, Copy)]
pub(crate) enum ArrayRecord<'b> {
    /// Element addresses, identifier-sized, big-endian.
    Objects { length: u32, data: &'b [u8] },
    #[allow(dead_code)] // read by the array queries
    Primitive {
        element: BasicType,
        length: u32,
        data: &'b [u8],
    },
}

/// The array in a whole sub-record, or `None` for an instance.
pub(crate) fn array_record(record: &[u8], id_size: IdSize) -> Option<ArrayRecord<'_>> {
    use verne_hprof::sub_tag;
    let id = id_size.bytes_usize();
    let u4 = |at: usize| -> Option<u32> {
        let b: [u8; 4] = record.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(b))
    };
    match *record.first()? {
        // tag, id, u4 serial, u4 length, id class, elements
        sub_tag::OBJECT_ARRAY_DUMP => Some(ArrayRecord::Objects {
            length: u4(1 + id + 4)?,
            data: record.get(1 + id + 4 + 4 + id..)?,
        }),
        // tag, id, u4 serial, u4 length, u1 type, elements
        sub_tag::PRIMITIVE_ARRAY_DUMP => Some(ArrayRecord::Primitive {
            element: BasicType::from_u8(*record.get(1 + id + 8)?)?,
            length: u4(1 + id + 4)?,
            data: record.get(1 + id + 9..)?,
        }),
        sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP => Some(ArrayRecord::Primitive {
            element: BasicType::from_u8(*record.get(1 + id + 8)?)?,
            length: u4(1 + id + 4)?,
            data: &[],
        }),
        _ => None,
    }
}

/// Reads an identifier-sized big-endian address.
pub(crate) fn read_id(b: &[u8], id_size: IdSize) -> u64 {
    b.iter()
        .take(id_size.bytes_usize())
        .fold(0u64, |a, &x| (a << 8) | u64::from(x))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::{BasicType, GcRootKind, IdSize, Value};

    use super::{ArrayRecord, array_record, inherited_field, instance_data, nearest_field};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn fields_resolve_to_offsets_through_subclasses() {
        let mut h = TestHeap::new();
        let base = h.typed_class(
            "com.example.Base",
            C_OBJECT,
            &[("size", BasicType::Int), ("table", BasicType::Object)],
        );
        // The subclass shadows `size`: the base's field is still found at its own place.
        let sub = h.typed_class(
            "com.example.Sub",
            base,
            &[("flag", BasicType::Boolean), ("size", BasicType::Long)],
        );
        let o = h.typed_object(
            sub,
            &[
                Value::Boolean(true),
                Value::Long(-5),
                Value::Int(42),
                Value::Object(0x1234),
            ],
        );
        h.root(GcRootKind::JniGlobal, o);
        let built = h.build();
        let v = built.view();
        let c = built.class(sub);
        let size = inherited_field(&v, c, "com.example.Base", "size").unwrap();
        let table = inherited_field(&v, c, "com.example.Base", "table").unwrap();
        let own = nearest_field(&v, c, "size").unwrap();
        assert_eq!((own.offset, size.offset, table.offset), (1, 9, 13));
        assert_eq!(nearest_field(&v, c, "table"), Some(table));
        assert!(inherited_field(&v, c, "com.example.Base", "missing").is_none());
        assert!(inherited_field(&v, c, "java.util.HashMap", "size").is_none());
        assert!(nearest_field(&v, c, "missing").is_none());

        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let id = built.id(o);
        let parts = objects
            .for_each_record(None, 1, Vec::new, |out, rec| {
                if rec.id == id {
                    out.push(rec.bytes.to_vec());
                }
                Ok(())
            })
            .unwrap();
        let rec = parts.concat().pop().unwrap();
        let data = instance_data(&rec, IdSize::U8).unwrap();
        assert_eq!(size.value(data, IdSize::U8), Some(Value::Int(42)));
        assert_eq!(own.value(data, IdSize::U8), Some(Value::Long(-5)));
        assert_eq!(table.value(data, IdSize::U8), Some(Value::Object(0x1234)));
        assert!(array_record(&rec, IdSize::U8).is_none());
    }

    #[test]
    fn array_records_give_length_and_elements() {
        let mut h = TestHeap::new();
        let a = h.array(&[0, 0x10, 0]);
        let b = h.chars("hi");
        for x in [a, b] {
            h.root(GcRootKind::JniGlobal, x);
        }
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let parts = objects
            .for_each_record(None, 1, Vec::new, |out, rec| {
                out.push((rec.id, rec.bytes.to_vec()));
                Ok(())
            })
            .unwrap();
        let recs = parts.concat();
        let get = |addr| {
            let id = built.id(addr);
            recs.iter().find(|r| r.0 == id).unwrap().1.clone()
        };
        let ra = get(a);
        match array_record(&ra, IdSize::U8).unwrap() {
            ArrayRecord::Objects { length, data } => {
                assert_eq!((length, data.len()), (3, 24));
                assert_eq!(super::read_id(&data[8..], IdSize::U8), 0x10);
            }
            ArrayRecord::Primitive { .. } => panic!("not an object array"),
        }
        let rb = get(b);
        match array_record(&rb, IdSize::U8).unwrap() {
            ArrayRecord::Primitive {
                element,
                length,
                data,
            } => assert_eq!(
                (element, length, data),
                (BasicType::Char, 2, &b"\0h\0i"[..])
            ),
            ArrayRecord::Objects { .. } => panic!("not a primitive array"),
        }
        assert!(instance_data(&rb, IdSize::U8).is_none());
    }
}

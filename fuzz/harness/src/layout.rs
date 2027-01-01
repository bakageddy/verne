//! Where the interesting fields of a dump are: record and sub-record tags, lengths, counts,
//! basic types and identifiers. The structure-aware mutator edits these.
//!
//! Only the well-formed prefix of the dump is described: the walk stops at the first record or
//! sub-record the parser rejects.

use verne_hprof::{
    IdSize, RECORD_HEADER_LEN, Record, Records, SubRecord, SubRecords, parse_header, sub_tag, tag,
};

/// What a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    RecordTag,
    /// Body length of a top-level record (`u4`).
    RecordLen,
    SubTag,
    /// A byte length declared in the file (`u4`: instance field bytes).
    Len,
    /// An element count (`u4`: arrays, stack trace frames).
    Count,
    /// A class dump count (`u2`: constant pool, statics, fields).
    Count16,
    /// A basic type code (`u1`).
    Type,
    /// An identifier (object, class, string), `id_size` bytes.
    Id,
    /// A class dump's declared instance size (`u4`).
    Size,
    /// Any other `u4` (serials, frame numbers).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    pub offset: usize,
    pub width: usize,
    pub kind: Kind,
}

/// A heap dump record and the sub-records of its well-formed prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Offset of the `u4` body length in the record header.
    pub len_at: usize,
    pub body_start: usize,
    pub body_end: usize,
    /// `(start, end)` file offsets of each sub-record.
    pub subs: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub id_size: Option<IdSize>,
    pub header_len: usize,
    pub sites: Vec<Site>,
    pub segments: Vec<Segment>,
    /// `(start, end)` of every top-level record.
    pub records: Vec<(usize, usize)>,
}

struct Out<'a> {
    sites: &'a mut Vec<Site>,
    id: usize,
}

impl Out<'_> {
    fn add(&mut self, offset: usize, width: usize, kind: Kind) {
        self.sites.push(Site {
            offset,
            width,
            kind,
        });
    }
    fn id(&mut self, offset: usize) {
        self.add(offset, self.id, Kind::Id);
    }
    fn u4(&mut self, offset: usize, kind: Kind) {
        self.add(offset, 4, kind);
    }
}

/// Describes `data`.
pub fn layout(data: &[u8]) -> Layout {
    let mut l = Layout::default();
    let Ok((header, header_len)) = parse_header(data) else {
        return l;
    };
    let id_size = header.id_size;
    l.id_size = Some(id_size);
    l.header_len = header_len;
    let id = id_size.bytes_usize();
    let Some(rest) = data.get(header_len..) else {
        return l;
    };
    let mut out = Out {
        sites: &mut l.sites,
        id,
    };
    for item in Records::new(rest, id_size) {
        let Ok((at, h, rec)) = item else { break };
        let at = header_len + usize::try_from(at).unwrap_or(0);
        let body = at + RECORD_HEADER_LEN;
        let end = body + usize::try_from(h.body_len).unwrap_or(0);
        l.records.push((at, end));
        out.add(at, 1, Kind::RecordTag);
        out.u4(at + 5, Kind::RecordLen);
        match rec {
            Record::Utf8(_) => out.id(body),
            Record::LoadClass(_) => {
                out.u4(body, Kind::Other);
                out.id(body + 4);
                out.u4(body + 4 + id, Kind::Other);
                out.id(body + 8 + id);
            }
            Record::StackTrace(t) => {
                out.u4(body + 8, Kind::Count);
                for k in 0..t.frames.len() {
                    out.id(body + 12 + k * id);
                }
            }
            Record::StartThread(_) => {
                out.u4(body, Kind::Other);
                out.id(body + 4);
                out.u4(body + 4 + id, Kind::Other);
                out.id(body + 8 + id);
                out.id(body + 8 + 2 * id);
                out.id(body + 8 + 3 * id);
            }
            Record::HeapDump { body: bytes, .. } => {
                let mut seg = Segment {
                    len_at: at + 5,
                    body_start: body,
                    body_end: end,
                    subs: Vec::new(),
                };
                let mut subs = SubRecords::new(bytes, id_size);
                loop {
                    let start = usize::try_from(subs.offset()).unwrap_or(0);
                    let Some(Ok((_, rec))) = subs.next() else {
                        break;
                    };
                    let stop = usize::try_from(subs.offset()).unwrap_or(0);
                    sub_sites(&mut out, body + start, &rec);
                    seg.subs.push((body + start, body + stop));
                }
                l.segments.push(seg);
            }
            Record::UnloadClass(_)
            | Record::StackFrame(_)
            | Record::EndThread(_)
            | Record::HeapDumpEnd
            | Record::Other { .. } => {}
        }
    }
    l
}

fn sub_sites(out: &mut Out<'_>, at: usize, rec: &SubRecord<'_>) {
    let id = out.id;
    out.add(at, 1, Kind::SubTag);
    match rec {
        SubRecord::GcRoot(r) => {
            out.id(at + 1);
            if r.jni_global_ref_id.is_some() {
                out.id(at + 1 + id);
            }
            if r.thread_serial.is_some() {
                out.u4(at + 1 + id, Kind::Other);
            }
            if r.frame.is_some() || r.stack_trace_serial.is_some() {
                out.u4(at + 5 + id, Kind::Other);
            }
        }
        SubRecord::Instance(i) => {
            out.id(at + 1);
            out.id(at + 5 + id);
            out.u4(at + 5 + 2 * id, Kind::Len);
            // Reference-sized slots of the field data.
            let data = at + 9 + 2 * id;
            for k in 0..i.field_bytes.len() / id {
                out.id(data + k * id);
            }
        }
        SubRecord::ObjectArray(a) => {
            out.id(at + 1);
            out.u4(at + 5 + id, Kind::Count);
            out.id(at + 9 + id);
            for k in 0..a.elements.len() {
                out.id(at + 9 + 2 * id + k * id);
            }
        }
        SubRecord::PrimitiveArray(_) | SubRecord::PrimitiveArrayNoData { .. } => {
            out.id(at + 1);
            out.u4(at + 5 + id, Kind::Count);
            out.add(at + 9 + id, 1, Kind::Type);
        }
        SubRecord::HeapDumpInfo { .. } => {
            out.u4(at + 1, Kind::Other);
            out.id(at + 5);
        }
        SubRecord::ClassDump(cd) => {
            for k in 0..8 {
                // class, serial (u4, skipped), super, loader, signers, domain, reserved x2
                if k == 0 {
                    out.id(at + 1);
                } else if k >= 2 {
                    out.id(at + 5 + (k - 1) * id);
                }
            }
            let mut p = at + 5 + 7 * id;
            out.u4(p, Kind::Size);
            p += 4;
            out.add(p, 2, Kind::Count16);
            p += 2;
            for e in cd.constant_pool() {
                out.add(p + 2, 1, Kind::Type);
                if e.value.basic_type() == verne_hprof::BasicType::Object {
                    out.id(p + 3);
                }
                p += 3 + usize::from(e.value.basic_type().size(cd.id_size()));
            }
            out.add(p, 2, Kind::Count16);
            p += 2;
            for s in cd.static_fields() {
                out.id(p);
                out.add(p + id, 1, Kind::Type);
                if s.value.basic_type() == verne_hprof::BasicType::Object {
                    out.id(p + id + 1);
                }
                p += id + 1 + usize::from(s.value.basic_type().size(cd.id_size()));
            }
            out.add(p, 2, Kind::Count16);
            p += 2;
            for _ in cd.instance_fields() {
                out.id(p);
                out.add(p + id, 1, Kind::Type);
                p += id + 1;
            }
        }
    }
}

/// Top-level tags worth trying when a record tag is mutated.
pub const RECORD_TAGS: &[u8] = &[
    tag::UTF8,
    tag::LOAD_CLASS,
    tag::UNLOAD_CLASS,
    tag::STACK_FRAME,
    tag::STACK_TRACE,
    tag::START_THREAD,
    tag::END_THREAD,
    tag::HEAP_DUMP,
    tag::HEAP_DUMP_SEGMENT,
    tag::HEAP_DUMP_END,
    tag::HEAP_SUMMARY,
    0x00,
    0xff,
];

/// Sub-record tags worth trying.
pub const SUB_TAGS: &[u8] = &[
    sub_tag::ROOT_UNKNOWN,
    sub_tag::ROOT_JNI_GLOBAL,
    sub_tag::ROOT_JNI_LOCAL,
    sub_tag::ROOT_JAVA_FRAME,
    sub_tag::ROOT_NATIVE_STACK,
    sub_tag::ROOT_STICKY_CLASS,
    sub_tag::ROOT_THREAD_BLOCK,
    sub_tag::ROOT_MONITOR_USED,
    sub_tag::ROOT_THREAD_OBJECT,
    sub_tag::CLASS_DUMP,
    sub_tag::INSTANCE_DUMP,
    sub_tag::OBJECT_ARRAY_DUMP,
    sub_tag::PRIMITIVE_ARRAY_DUMP,
    sub_tag::ROOT_INTERNED_STRING,
    sub_tag::ROOT_JNI_MONITOR,
    sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP,
    sub_tag::HEAP_DUMP_INFO,
    0x00,
    0x42,
];

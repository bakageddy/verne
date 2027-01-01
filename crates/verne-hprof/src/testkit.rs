//! `HprofBuilder`: synthesises HPROF bytes for tests here and in downstream crates.
//!
//! The builder never panics. Lengths above `u32::MAX` are clamped, which yields an invalid dump;
//! tests that need one should build it on purpose with [`HprofBuilder::raw`].

use crate::header::{IdSize, Version};
use crate::heap::{GcRoot, GcRootKind, sub_tag};
use crate::record::{LoadClass, StackFrame, StartThread, tag};
use crate::types::{BasicType, Value};

/// Description of a class dump to write.
#[derive(Debug, Clone, Default)]
pub struct ClassDumpSpec<'a> {
    pub class_id: u64,
    pub stack_trace_serial: u32,
    pub super_class_id: u64,
    pub class_loader_id: u64,
    pub signers_id: u64,
    pub protection_domain_id: u64,
    pub instance_size: u32,
    pub constant_pool: &'a [(u16, Value)],
    /// `(name string id, value)`.
    pub static_fields: &'a [(u64, Value)],
    /// `(name string id, type)`.
    pub instance_fields: &'a [(u64, BasicType)],
}

/// Builds an HPROF file in memory.
#[derive(Debug, Clone)]
pub struct HprofBuilder {
    buf: Vec<u8>,
    id_size: IdSize,
    /// Position of the open heap dump record's length field.
    open_segment: Option<usize>,
}

fn clamp_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl HprofBuilder {
    /// A `JAVA PROFILE 1.0.2` file with timestamp 0.
    pub fn new(id_size: IdSize) -> Self {
        Self::with_header(Version::V1_0_2, id_size, 0)
    }

    pub fn with_header(version: Version, id_size: IdSize, timestamp_ms: u64) -> Self {
        let mut buf = Vec::with_capacity(4096);
        buf.extend_from_slice(version.as_str().as_bytes());
        buf.push(0);
        buf.extend_from_slice(&clamp_u32(id_size.bytes_usize()).to_be_bytes());
        buf.extend_from_slice(&timestamp_ms.to_be_bytes());
        Self {
            buf,
            id_size,
            open_segment: None,
        }
    }

    pub const fn id_size(&self) -> IdSize {
        self.id_size
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Appends raw bytes, inside or outside a segment.
    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    fn u1(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u2(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u4(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn id(&mut self, v: u64) {
        match self.id_size {
            IdSize::U4 => self
                .buf
                .extend_from_slice(&u32::try_from(v).unwrap_or(u32::MAX).to_be_bytes()),
            IdSize::U8 => self.buf.extend_from_slice(&v.to_be_bytes()),
        }
    }
    fn value(&mut self, v: &Value) {
        match *v {
            Value::Object(id) => self.id(id),
            Value::Boolean(b) => self.u1(u8::from(b)),
            Value::Char(c) => self.u2(c),
            Value::Float(f) => self.u4(f.to_bits()),
            Value::Double(d) => self.buf.extend_from_slice(&d.to_bits().to_be_bytes()),
            Value::Byte(b) => self.buf.extend_from_slice(&b.to_be_bytes()),
            Value::Short(s) => self.buf.extend_from_slice(&s.to_be_bytes()),
            Value::Int(i) => self.buf.extend_from_slice(&i.to_be_bytes()),
            Value::Long(l) => self.buf.extend_from_slice(&l.to_be_bytes()),
        }
    }

    /// Encodes values back to back, as in an instance's field bytes or a primitive array.
    pub fn encode_values(id_size: IdSize, values: &[Value]) -> Vec<u8> {
        let mut b = Self {
            buf: Vec::new(),
            id_size,
            open_segment: None,
        };
        for v in values {
            b.value(v);
        }
        b.buf
    }

    /// Writes a complete top-level record. Closes an open segment first.
    pub fn record(&mut self, tag: u8, body: &[u8]) -> &mut Self {
        self.end_segment();
        self.u1(tag);
        self.u4(0);
        self.u4(clamp_u32(body.len()));
        self.buf.extend_from_slice(body);
        self
    }

    fn body(&self, f: impl FnOnce(&mut Self)) -> Vec<u8> {
        let mut b = Self {
            buf: Vec::new(),
            id_size: self.id_size,
            open_segment: None,
        };
        f(&mut b);
        b.buf
    }

    pub fn utf8(&mut self, id: u64, s: &str) -> &mut Self {
        self.utf8_bytes(id, s.as_bytes())
    }

    pub fn utf8_bytes(&mut self, id: u64, bytes: &[u8]) -> &mut Self {
        let body = self.body(|b| {
            b.id(id);
            b.buf.extend_from_slice(bytes);
        });
        self.record(tag::UTF8, &body)
    }

    pub fn load_class(&mut self, c: &LoadClass) -> &mut Self {
        let body = self.body(|b| {
            b.u4(c.class_serial);
            b.id(c.class_id);
            b.u4(c.stack_trace_serial);
            b.id(c.name_id);
        });
        self.record(tag::LOAD_CLASS, &body)
    }

    pub fn unload_class(&mut self, class_serial: u32) -> &mut Self {
        self.record(tag::UNLOAD_CLASS, &class_serial.to_be_bytes())
    }

    pub fn stack_frame(&mut self, f: &StackFrame) -> &mut Self {
        let body = self.body(|b| {
            b.id(f.frame_id);
            b.id(f.method_name_id);
            b.id(f.method_signature_id);
            b.id(f.source_file_id);
            b.u4(f.class_serial);
            b.buf.extend_from_slice(&f.line.to_be_bytes());
        });
        self.record(tag::STACK_FRAME, &body)
    }

    pub fn stack_trace(&mut self, serial: u32, thread_serial: u32, frames: &[u64]) -> &mut Self {
        let body = self.body(|b| {
            b.u4(serial);
            b.u4(thread_serial);
            b.u4(clamp_u32(frames.len()));
            for &f in frames {
                b.id(f);
            }
        });
        self.record(tag::STACK_TRACE, &body)
    }

    pub fn start_thread(&mut self, t: &StartThread) -> &mut Self {
        let body = self.body(|b| {
            b.u4(t.thread_serial);
            b.id(t.thread_id);
            b.u4(t.stack_trace_serial);
            b.id(t.name_id);
            b.id(t.group_name_id);
            b.id(t.parent_group_name_id);
        });
        self.record(tag::START_THREAD, &body)
    }

    pub fn end_thread(&mut self, thread_serial: u32) -> &mut Self {
        self.record(tag::END_THREAD, &thread_serial.to_be_bytes())
    }

    pub fn heap_dump_end(&mut self) -> &mut Self {
        self.record(tag::HEAP_DUMP_END, &[])
    }

    /// Opens a `HEAP_DUMP_SEGMENT` record; sub-records go into it until it is closed.
    pub fn begin_segment(&mut self) -> &mut Self {
        self.begin(tag::HEAP_DUMP_SEGMENT)
    }

    /// Opens a legacy single `HEAP_DUMP` record.
    pub fn begin_heap_dump(&mut self) -> &mut Self {
        self.begin(tag::HEAP_DUMP)
    }

    fn begin(&mut self, t: u8) -> &mut Self {
        self.end_segment();
        self.u1(t);
        self.u4(0);
        self.open_segment = Some(self.buf.len());
        self.u4(0);
        self
    }

    /// Closes the open segment, writing its length. No-op when none is open.
    pub fn end_segment(&mut self) -> &mut Self {
        if let Some(at) = self.open_segment.take() {
            let body_start = at.saturating_add(4);
            let len = clamp_u32(self.buf.len().saturating_sub(body_start));
            if let Some(slot) = self.buf.get_mut(at..body_start) {
                slot.copy_from_slice(&len.to_be_bytes());
            }
        }
        self
    }

    /// Writes a GC root sub-record. Fields the kind does not carry are ignored; missing ones
    /// are written as 0.
    pub fn root(&mut self, root: &GcRoot) -> &mut Self {
        self.u1(root.kind.tag());
        self.id(root.object_id);
        let thread = root.thread_serial.unwrap_or(0);
        match root.kind {
            GcRootKind::JniGlobal => self.id(root.jni_global_ref_id.unwrap_or(0)),
            GcRootKind::JniLocal | GcRootKind::JavaFrame | GcRootKind::JniMonitor => {
                self.u4(thread);
                self.u4(root.frame.unwrap_or(0));
            }
            GcRootKind::NativeStack | GcRootKind::ThreadBlock => self.u4(thread),
            GcRootKind::ThreadObject => {
                self.u4(thread);
                self.u4(root.stack_trace_serial.unwrap_or(0));
            }
            GcRootKind::Unknown
            | GcRootKind::StickyClass
            | GcRootKind::MonitorUsed
            | GcRootKind::InternedString
            | GcRootKind::Finalizing
            | GcRootKind::Debugger
            | GcRootKind::ReferenceCleanup
            | GcRootKind::VmInternal
            | GcRootKind::Unreachable => {}
        }
        self
    }

    /// Shorthand for a root that carries only the object id.
    pub fn simple_root(&mut self, kind: GcRootKind, object_id: u64) -> &mut Self {
        self.root(&GcRoot {
            kind,
            object_id,
            thread_serial: None,
            frame: None,
            jni_global_ref_id: None,
            stack_trace_serial: None,
        })
    }

    pub fn class_dump(&mut self, c: &ClassDumpSpec<'_>) -> &mut Self {
        self.u1(sub_tag::CLASS_DUMP);
        self.id(c.class_id);
        self.u4(c.stack_trace_serial);
        self.id(c.super_class_id);
        self.id(c.class_loader_id);
        self.id(c.signers_id);
        self.id(c.protection_domain_id);
        self.id(0);
        self.id(0);
        self.u4(c.instance_size);
        self.u2(u16::try_from(c.constant_pool.len()).unwrap_or(u16::MAX));
        for (index, v) in c.constant_pool {
            self.u2(*index);
            self.u1(v.basic_type().code());
            self.value(v);
        }
        self.u2(u16::try_from(c.static_fields.len()).unwrap_or(u16::MAX));
        for (name, v) in c.static_fields {
            self.id(*name);
            self.u1(v.basic_type().code());
            self.value(v);
        }
        self.u2(u16::try_from(c.instance_fields.len()).unwrap_or(u16::MAX));
        for (name, ty) in c.instance_fields {
            self.id(*name);
            self.u1(ty.code());
        }
        self
    }

    /// Instance whose field bytes are `fields` encoded in order.
    pub fn instance(
        &mut self,
        object_id: u64,
        stack_trace_serial: u32,
        class_id: u64,
        fields: &[Value],
    ) -> &mut Self {
        let bytes = Self::encode_values(self.id_size, fields);
        self.instance_raw(object_id, stack_trace_serial, class_id, &bytes)
    }

    pub fn instance_raw(
        &mut self,
        object_id: u64,
        stack_trace_serial: u32,
        class_id: u64,
        field_bytes: &[u8],
    ) -> &mut Self {
        self.u1(sub_tag::INSTANCE_DUMP);
        self.id(object_id);
        self.u4(stack_trace_serial);
        self.id(class_id);
        self.u4(clamp_u32(field_bytes.len()));
        self.buf.extend_from_slice(field_bytes);
        self
    }

    pub fn object_array(
        &mut self,
        array_id: u64,
        stack_trace_serial: u32,
        array_class_id: u64,
        elements: &[u64],
    ) -> &mut Self {
        self.u1(sub_tag::OBJECT_ARRAY_DUMP);
        self.id(array_id);
        self.u4(stack_trace_serial);
        self.u4(clamp_u32(elements.len()));
        self.id(array_class_id);
        for &e in elements {
            self.id(e);
        }
        self
    }

    /// Primitive array of `values`, which must all be of type `ty`.
    pub fn primitive_array(
        &mut self,
        array_id: u64,
        stack_trace_serial: u32,
        ty: BasicType,
        values: &[Value],
    ) -> &mut Self {
        let data = Self::encode_values(self.id_size, values);
        self.primitive_array_raw(
            array_id,
            stack_trace_serial,
            ty,
            clamp_u32(values.len()),
            &data,
        )
    }

    pub fn primitive_array_raw(
        &mut self,
        array_id: u64,
        stack_trace_serial: u32,
        ty: BasicType,
        length: u32,
        data: &[u8],
    ) -> &mut Self {
        self.u1(sub_tag::PRIMITIVE_ARRAY_DUMP);
        self.id(array_id);
        self.u4(stack_trace_serial);
        self.u4(length);
        self.u1(ty.code());
        self.buf.extend_from_slice(data);
        self
    }

    /// Android `PRIMITIVE_ARRAY_NODATA_DUMP`.
    pub fn primitive_array_nodata(
        &mut self,
        array_id: u64,
        stack_trace_serial: u32,
        ty: BasicType,
        length: u32,
    ) -> &mut Self {
        self.u1(sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP);
        self.id(array_id);
        self.u4(stack_trace_serial);
        self.u4(length);
        self.u1(ty.code());
        self
    }

    /// Android `HEAP_DUMP_INFO`.
    pub fn heap_dump_info(&mut self, heap_id: u32, name_id: u64) -> &mut Self {
        self.u1(sub_tag::HEAP_DUMP_INFO);
        self.u4(heap_id);
        self.id(name_id);
        self
    }

    /// Closes any open segment and returns the bytes.
    pub fn finish(&mut self) -> Vec<u8> {
        self.end_segment();
        core::mem::take(&mut self.buf)
    }
}

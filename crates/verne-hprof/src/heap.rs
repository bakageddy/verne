//! Heap dump sub-records: the contents of `HEAP_DUMP` and `HEAP_DUMP_SEGMENT` bodies.

use crate::error::{Error, ErrorKind, Result};
use crate::header::IdSize;
use crate::reader::Reader;
use crate::types::{BasicType, IdSlice, Value};

/// Heap dump sub-record tags, standard and Android.
pub mod sub_tag {
    pub const ROOT_UNKNOWN: u8 = 0xFF;
    pub const ROOT_JNI_GLOBAL: u8 = 0x01;
    pub const ROOT_JNI_LOCAL: u8 = 0x02;
    pub const ROOT_JAVA_FRAME: u8 = 0x03;
    pub const ROOT_NATIVE_STACK: u8 = 0x04;
    pub const ROOT_STICKY_CLASS: u8 = 0x05;
    pub const ROOT_THREAD_BLOCK: u8 = 0x06;
    pub const ROOT_MONITOR_USED: u8 = 0x07;
    pub const ROOT_THREAD_OBJECT: u8 = 0x08;
    pub const CLASS_DUMP: u8 = 0x20;
    pub const INSTANCE_DUMP: u8 = 0x21;
    pub const OBJECT_ARRAY_DUMP: u8 = 0x22;
    pub const PRIMITIVE_ARRAY_DUMP: u8 = 0x23;
    // Android extensions.
    pub const ROOT_INTERNED_STRING: u8 = 0x89;
    pub const ROOT_FINALIZING: u8 = 0x8A;
    pub const ROOT_DEBUGGER: u8 = 0x8B;
    pub const ROOT_REFERENCE_CLEANUP: u8 = 0x8C;
    pub const ROOT_VM_INTERNAL: u8 = 0x8D;
    pub const ROOT_JNI_MONITOR: u8 = 0x8E;
    pub const ROOT_UNREACHABLE: u8 = 0x90;
    pub const PRIMITIVE_ARRAY_NODATA_DUMP: u8 = 0xC3;
    pub const HEAP_DUMP_INFO: u8 = 0xFE;
}

/// Kind of GC root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GcRootKind {
    Unknown,
    JniGlobal,
    JniLocal,
    JavaFrame,
    NativeStack,
    StickyClass,
    ThreadBlock,
    MonitorUsed,
    ThreadObject,
    /// Android.
    InternedString,
    /// Android.
    Finalizing,
    /// Android.
    Debugger,
    /// Android.
    ReferenceCleanup,
    /// Android.
    VmInternal,
    /// Android.
    JniMonitor,
    /// Android.
    Unreachable,
}

impl GcRootKind {
    /// All kinds, in [`GcRootKind::index`] order.
    pub const ALL: [Self; 16] = [
        Self::Unknown,
        Self::JniGlobal,
        Self::JniLocal,
        Self::JavaFrame,
        Self::NativeStack,
        Self::StickyClass,
        Self::ThreadBlock,
        Self::MonitorUsed,
        Self::ThreadObject,
        Self::InternedString,
        Self::Finalizing,
        Self::Debugger,
        Self::ReferenceCleanup,
        Self::VmInternal,
        Self::JniMonitor,
        Self::Unreachable,
    ];

    pub const fn from_tag(tag: u8) -> Option<Self> {
        use sub_tag as t;
        Some(match tag {
            t::ROOT_UNKNOWN => Self::Unknown,
            t::ROOT_JNI_GLOBAL => Self::JniGlobal,
            t::ROOT_JNI_LOCAL => Self::JniLocal,
            t::ROOT_JAVA_FRAME => Self::JavaFrame,
            t::ROOT_NATIVE_STACK => Self::NativeStack,
            t::ROOT_STICKY_CLASS => Self::StickyClass,
            t::ROOT_THREAD_BLOCK => Self::ThreadBlock,
            t::ROOT_MONITOR_USED => Self::MonitorUsed,
            t::ROOT_THREAD_OBJECT => Self::ThreadObject,
            t::ROOT_INTERNED_STRING => Self::InternedString,
            t::ROOT_FINALIZING => Self::Finalizing,
            t::ROOT_DEBUGGER => Self::Debugger,
            t::ROOT_REFERENCE_CLEANUP => Self::ReferenceCleanup,
            t::ROOT_VM_INTERNAL => Self::VmInternal,
            t::ROOT_JNI_MONITOR => Self::JniMonitor,
            t::ROOT_UNREACHABLE => Self::Unreachable,
            _ => return None,
        })
    }

    pub const fn tag(self) -> u8 {
        use sub_tag as t;
        match self {
            Self::Unknown => t::ROOT_UNKNOWN,
            Self::JniGlobal => t::ROOT_JNI_GLOBAL,
            Self::JniLocal => t::ROOT_JNI_LOCAL,
            Self::JavaFrame => t::ROOT_JAVA_FRAME,
            Self::NativeStack => t::ROOT_NATIVE_STACK,
            Self::StickyClass => t::ROOT_STICKY_CLASS,
            Self::ThreadBlock => t::ROOT_THREAD_BLOCK,
            Self::MonitorUsed => t::ROOT_MONITOR_USED,
            Self::ThreadObject => t::ROOT_THREAD_OBJECT,
            Self::InternedString => t::ROOT_INTERNED_STRING,
            Self::Finalizing => t::ROOT_FINALIZING,
            Self::Debugger => t::ROOT_DEBUGGER,
            Self::ReferenceCleanup => t::ROOT_REFERENCE_CLEANUP,
            Self::VmInternal => t::ROOT_VM_INTERNAL,
            Self::JniMonitor => t::ROOT_JNI_MONITOR,
            Self::Unreachable => t::ROOT_UNREACHABLE,
        }
    }

    /// Dense index 0..16, for per-kind tables.
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::JniGlobal => "jni_global",
            Self::JniLocal => "jni_local",
            Self::JavaFrame => "java_frame",
            Self::NativeStack => "native_stack",
            Self::StickyClass => "sticky_class",
            Self::ThreadBlock => "thread_block",
            Self::MonitorUsed => "monitor_used",
            Self::ThreadObject => "thread_object",
            Self::InternedString => "interned_string",
            Self::Finalizing => "finalizing",
            Self::Debugger => "debugger",
            Self::ReferenceCleanup => "reference_cleanup",
            Self::VmInternal => "vm_internal",
            Self::JniMonitor => "jni_monitor",
            Self::Unreachable => "unreachable",
        }
    }
}

/// A GC root sub-record. Fields a kind does not carry are `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcRoot {
    pub kind: GcRootKind,
    pub object_id: u64,
    /// `JniLocal`, `JavaFrame`, `NativeStack`, `ThreadBlock`, `ThreadObject`, `JniMonitor`.
    pub thread_serial: Option<u32>,
    /// Frame number in the thread's stack trace (`JniLocal`, `JavaFrame`; `-1` is stored as
    /// `u32::MAX`), or the stack depth for `JniMonitor`.
    pub frame: Option<u32>,
    /// `JniGlobal`: the JNI global reference id.
    pub jni_global_ref_id: Option<u64>,
    /// `ThreadObject`: the thread's stack trace serial.
    pub stack_trace_serial: Option<u32>,
}

/// `CLASS_DUMP` (0x20). Constant pool, statics and field declarations are iterated lazily; their
/// layout was validated when the sub-record was parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassDump<'a> {
    pub class_id: u64,
    pub stack_trace_serial: u32,
    pub super_class_id: u64,
    pub class_loader_id: u64,
    pub signers_id: u64,
    pub protection_domain_id: u64,
    pub reserved1: u64,
    pub reserved2: u64,
    /// Instance size in bytes as the JVM reports it (field bytes, no header).
    pub instance_size: u32,
    id_size: IdSize,
    constant_pool_count: u16,
    constant_pool: &'a [u8],
    static_field_count: u16,
    static_fields: &'a [u8],
    instance_field_count: u16,
    instance_fields: &'a [u8],
}

/// One constant pool entry of a class dump.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConstantPoolEntry {
    pub index: u16,
    pub value: Value,
}

/// One static field of a class dump, with its value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticField {
    pub name_id: u64,
    pub value: Value,
}

/// One instance field declaration of a class dump (this class only, not its superclasses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldDecl {
    pub name_id: u64,
    pub ty: BasicType,
}

impl<'a> ClassDump<'a> {
    pub const fn constant_pool_count(&self) -> u16 {
        self.constant_pool_count
    }

    pub const fn static_field_count(&self) -> u16 {
        self.static_field_count
    }

    pub const fn instance_field_count(&self) -> u16 {
        self.instance_field_count
    }

    pub const fn id_size(&self) -> IdSize {
        self.id_size
    }

    pub fn constant_pool(&self) -> ConstantPoolIter<'a> {
        ConstantPoolIter {
            r: Reader::new(self.constant_pool),
            left: self.constant_pool_count,
            id_size: self.id_size,
        }
    }

    pub fn static_fields(&self) -> StaticFieldIter<'a> {
        StaticFieldIter {
            r: Reader::new(self.static_fields),
            left: self.static_field_count,
            id_size: self.id_size,
        }
    }

    pub fn instance_fields(&self) -> InstanceFieldIter<'a> {
        InstanceFieldIter {
            r: Reader::new(self.instance_fields),
            left: self.instance_field_count,
            id_size: self.id_size,
        }
    }

    /// Number of declared instance fields of object type.
    pub fn reference_field_count(&self) -> u16 {
        let mut n: u16 = 0;
        for f in self.instance_fields() {
            if f.ty == BasicType::Object {
                n = n.saturating_add(1);
            }
        }
        n
    }
}

/// Iterator over a class dump's constant pool.
#[derive(Debug, Clone)]
pub struct ConstantPoolIter<'a> {
    r: Reader<'a>,
    left: u16,
    id_size: IdSize,
}

impl Iterator for ConstantPoolIter<'_> {
    type Item = ConstantPoolEntry;
    fn next(&mut self) -> Option<ConstantPoolEntry> {
        self.left = self.left.checked_sub(1)?;
        let index = self.r.u2().ok()?;
        let ty = BasicType::read(&mut self.r).ok()?;
        let value = Value::read(ty, &mut self.r, self.id_size).ok()?;
        Some(ConstantPoolEntry { index, value })
    }
}

/// Iterator over a class dump's static fields.
#[derive(Debug, Clone)]
pub struct StaticFieldIter<'a> {
    r: Reader<'a>,
    left: u16,
    id_size: IdSize,
}

impl Iterator for StaticFieldIter<'_> {
    type Item = StaticField;
    fn next(&mut self) -> Option<StaticField> {
        self.left = self.left.checked_sub(1)?;
        let name_id = self.r.id(self.id_size).ok()?;
        let ty = BasicType::read(&mut self.r).ok()?;
        let value = Value::read(ty, &mut self.r, self.id_size).ok()?;
        Some(StaticField { name_id, value })
    }
}

/// Iterator over a class dump's instance field declarations, in declaration order.
#[derive(Debug, Clone)]
pub struct InstanceFieldIter<'a> {
    r: Reader<'a>,
    left: u16,
    id_size: IdSize,
}

impl Iterator for InstanceFieldIter<'_> {
    type Item = FieldDecl;
    fn next(&mut self) -> Option<FieldDecl> {
        self.left = self.left.checked_sub(1)?;
        let name_id = self.r.id(self.id_size).ok()?;
        let ty = BasicType::read(&mut self.r).ok()?;
        Some(FieldDecl { name_id, ty })
    }
}

/// `INSTANCE_DUMP` (0x21). Field values are in declaration order, this class first, then each
/// superclass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instance<'a> {
    pub object_id: u64,
    pub stack_trace_serial: u32,
    pub class_id: u64,
    pub field_bytes: &'a [u8],
}

/// `OBJECT_ARRAY_DUMP` (0x22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectArray<'a> {
    pub array_id: u64,
    pub stack_trace_serial: u32,
    pub array_class_id: u64,
    pub elements: IdSlice<'a>,
}

/// `PRIMITIVE_ARRAY_DUMP` (0x23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimitiveArray<'a> {
    pub array_id: u64,
    pub stack_trace_serial: u32,
    pub element_type: BasicType,
    pub length: u32,
    /// `length * element_type.size()` big-endian bytes.
    pub data: &'a [u8],
}

/// One heap dump sub-record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubRecord<'a> {
    GcRoot(GcRoot),
    ClassDump(ClassDump<'a>),
    Instance(Instance<'a>),
    ObjectArray(ObjectArray<'a>),
    PrimitiveArray(PrimitiveArray<'a>),
    /// Android `PRIMITIVE_ARRAY_NODATA_DUMP` (0xC3): an array whose contents were omitted.
    PrimitiveArrayNoData {
        array_id: u64,
        stack_trace_serial: u32,
        element_type: BasicType,
        length: u32,
    },
    /// Android `HEAP_DUMP_INFO` (0xFE): the following sub-records belong to this heap.
    HeapDumpInfo {
        heap_id: u32,
        name_id: u64,
    },
}

impl SubRecord<'_> {
    pub const fn tag(&self) -> u8 {
        match self {
            Self::GcRoot(r) => r.kind.tag(),
            Self::ClassDump(_) => sub_tag::CLASS_DUMP,
            Self::Instance(_) => sub_tag::INSTANCE_DUMP,
            Self::ObjectArray(_) => sub_tag::OBJECT_ARRAY_DUMP,
            Self::PrimitiveArray(_) => sub_tag::PRIMITIVE_ARRAY_DUMP,
            Self::PrimitiveArrayNoData { .. } => sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP,
            Self::HeapDumpInfo { .. } => sub_tag::HEAP_DUMP_INFO,
        }
    }
}

/// Iterator over the sub-records of a heap dump (segment) body.
///
/// Yields `(offset of the sub-record within the body, sub-record)`. After an error it yields
/// nothing more. Zero-copy and allocation-free.
#[derive(Debug, Clone)]
pub struct SubRecords<'a> {
    r: Reader<'a>,
    id_size: IdSize,
    failed: bool,
}

impl<'a> SubRecords<'a> {
    pub const fn new(body: &'a [u8], id_size: IdSize) -> Self {
        Self {
            r: Reader::new(body),
            id_size,
            failed: false,
        }
    }

    /// Offset of the next sub-record within the body.
    pub fn offset(&self) -> u64 {
        self.r.pos_u64()
    }

    /// Bytes not yet consumed.
    pub const fn remaining(&self) -> &'a [u8] {
        self.r.remaining()
    }
}

impl<'a> Iterator for SubRecords<'a> {
    type Item = Result<(u64, SubRecord<'a>)>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.r.is_empty() {
            return None;
        }
        let at = self.r.pos_u64();
        match parse_sub_record(&mut self.r, self.id_size) {
            Ok(rec) => Some(Ok((at, rec))),
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}

/// Parses one sub-record (tag included) and advances the reader past it.
#[inline]
fn parse_sub_record<'a>(r: &mut Reader<'a>, id_size: IdSize) -> Result<SubRecord<'a>> {
    use sub_tag as t;
    let tag_at = r.pos_u64();
    let tag = r.u1()?;
    Ok(match tag {
        t::INSTANCE_DUMP => {
            let object_id = r.id(id_size)?;
            let stack_trace_serial = r.u4()?;
            let class_id = r.id(id_size)?;
            let n = r.u4()?;
            let field_bytes = r.bytes(u64::from(n))?;
            SubRecord::Instance(Instance {
                object_id,
                stack_trace_serial,
                class_id,
                field_bytes,
            })
        }
        t::OBJECT_ARRAY_DUMP => {
            let array_id = r.id(id_size)?;
            let stack_trace_serial = r.u4()?;
            let n = r.u4()?;
            let array_class_id = r.id(id_size)?;
            let bytes = r.bytes_times(u64::from(n), id_size.bytes())?;
            SubRecord::ObjectArray(ObjectArray {
                array_id,
                stack_trace_serial,
                array_class_id,
                elements: IdSlice::new(bytes, id_size),
            })
        }
        t::PRIMITIVE_ARRAY_DUMP => {
            let array_id = r.id(id_size)?;
            let stack_trace_serial = r.u4()?;
            let length = r.u4()?;
            let element_type = primitive_type(r)?;
            let data = r.bytes_times(u64::from(length), u64::from(element_type.size(id_size)))?;
            SubRecord::PrimitiveArray(PrimitiveArray {
                array_id,
                stack_trace_serial,
                element_type,
                length,
                data,
            })
        }
        t::CLASS_DUMP => SubRecord::ClassDump(parse_class_dump(r, id_size)?),
        t::PRIMITIVE_ARRAY_NODATA_DUMP => {
            let array_id = r.id(id_size)?;
            let stack_trace_serial = r.u4()?;
            let length = r.u4()?;
            let element_type = primitive_type(r)?;
            SubRecord::PrimitiveArrayNoData {
                array_id,
                stack_trace_serial,
                element_type,
                length,
            }
        }
        t::HEAP_DUMP_INFO => SubRecord::HeapDumpInfo {
            heap_id: r.u4()?,
            name_id: r.id(id_size)?,
        },
        _ => {
            let Some(kind) = GcRootKind::from_tag(tag) else {
                return Err(Error::new(ErrorKind::UnknownSubRecordTag(tag), tag_at));
            };
            SubRecord::GcRoot(parse_root(kind, r, id_size)?)
        }
    })
}

fn primitive_type(r: &mut Reader<'_>) -> Result<BasicType> {
    let at = r.pos_u64();
    let ty = BasicType::read(r)?;
    if ty == BasicType::Object {
        return Err(Error::new(ErrorKind::InvalidBasicType(ty.code()), at));
    }
    Ok(ty)
}

fn parse_root(kind: GcRootKind, r: &mut Reader<'_>, id_size: IdSize) -> Result<GcRoot> {
    let object_id = r.id(id_size)?;
    let mut root = GcRoot {
        kind,
        object_id,
        thread_serial: None,
        frame: None,
        jni_global_ref_id: None,
        stack_trace_serial: None,
    };
    match kind {
        GcRootKind::JniGlobal => root.jni_global_ref_id = Some(r.id(id_size)?),
        GcRootKind::JniLocal | GcRootKind::JavaFrame | GcRootKind::JniMonitor => {
            root.thread_serial = Some(r.u4()?);
            root.frame = Some(r.u4()?);
        }
        GcRootKind::NativeStack | GcRootKind::ThreadBlock => {
            root.thread_serial = Some(r.u4()?);
        }
        GcRootKind::ThreadObject => {
            root.thread_serial = Some(r.u4()?);
            root.stack_trace_serial = Some(r.u4()?);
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
    Ok(root)
}

/// Parses a class dump body (after the tag).
fn parse_class_dump<'a>(r: &mut Reader<'a>, id_size: IdSize) -> Result<ClassDump<'a>> {
    let class_id = r.id(id_size)?;
    let stack_trace_serial = r.u4()?;
    let super_class_id = r.id(id_size)?;
    let class_loader_id = r.id(id_size)?;
    let signers_id = r.id(id_size)?;
    let protection_domain_id = r.id(id_size)?;
    let reserved1 = r.id(id_size)?;
    let reserved2 = r.id(id_size)?;
    let instance_size = r.u4()?;

    let constant_pool_count = r.u2()?;
    let start = r.remaining();
    let mut used: usize = 0;
    for _ in 0..constant_pool_count {
        let before = r.remaining().len();
        r.u2()?;
        let ty = BasicType::read(r)?;
        r.bytes(u64::from(ty.size(id_size)))?;
        used = used.saturating_add(before.wrapping_sub(r.remaining().len()));
    }
    let constant_pool = start.get(..used).unwrap_or_default();

    let static_field_count = r.u2()?;
    let start = r.remaining();
    let mut used: usize = 0;
    for _ in 0..static_field_count {
        let before = r.remaining().len();
        r.id(id_size)?;
        let ty = BasicType::read(r)?;
        r.bytes(u64::from(ty.size(id_size)))?;
        used = used.saturating_add(before.wrapping_sub(r.remaining().len()));
    }
    let static_fields = start.get(..used).unwrap_or_default();

    let instance_field_count = r.u2()?;
    let start = r.remaining();
    let mut used: usize = 0;
    for _ in 0..instance_field_count {
        let before = r.remaining().len();
        r.id(id_size)?;
        BasicType::read(r)?;
        used = used.saturating_add(before.wrapping_sub(r.remaining().len()));
    }
    let instance_fields = start.get(..used).unwrap_or_default();

    Ok(ClassDump {
        class_id,
        stack_trace_serial,
        super_class_id,
        class_loader_id,
        signers_id,
        protection_domain_id,
        reserved1,
        reserved2,
        instance_size,
        id_size,
        constant_pool_count,
        constant_pool,
        static_field_count,
        static_fields,
        instance_field_count,
        instance_fields,
    })
}

/// Result of [`sub_record_len`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubRecordLen {
    /// The sub-record's total length in bytes, tag included.
    Known(u64),
    /// The prefix is too short to tell: supply at least this many bytes (from the tag) and ask
    /// again. Class dumps may need several rounds; every other kind needs at most one.
    NeedBytes(u64),
}

/// Total length of the sub-record starting at `prefix[0]`, without needing its payload.
///
/// Instances and arrays declare their size in a fixed-size header, so a huge array can be
/// skipped after reading only its first bytes.
pub fn sub_record_len(prefix: &[u8], id_size: IdSize) -> Result<SubRecordLen> {
    use sub_tag as t;
    let Some(&tag) = prefix.first() else {
        return Ok(SubRecordLen::NeedBytes(1));
    };
    let id = id_size.bytes();
    // Length of `1 + ids * id + extra`, all small constants.
    let fixed = |ids: u64, extra: u64| {
        ids.saturating_mul(id)
            .saturating_add(extra)
            .saturating_add(1)
    };
    let mut r = Reader::new(prefix);
    let body = |r: &mut Reader<'_>| -> Result<u64> {
        r.u1()?;
        match tag {
            t::INSTANCE_DUMP => {
                r.id(id_size)?;
                r.u4()?;
                r.id(id_size)?;
                let n = r.u4()?;
                fixed(2, 8)
                    .checked_add(u64::from(n))
                    .ok_or(r.err(ErrorKind::LengthOverflow))
            }
            t::OBJECT_ARRAY_DUMP => {
                r.id(id_size)?;
                r.u4()?;
                let n = r.u4()?;
                r.id(id_size)?;
                u64::from(n)
                    .checked_mul(id)
                    .and_then(|b| b.checked_add(fixed(2, 8)))
                    .ok_or(r.err(ErrorKind::LengthOverflow))
            }
            t::PRIMITIVE_ARRAY_DUMP => {
                r.id(id_size)?;
                r.u4()?;
                let n = r.u4()?;
                let ty = primitive_type(r)?;
                u64::from(n)
                    .checked_mul(u64::from(ty.size(id_size)))
                    .and_then(|b| b.checked_add(fixed(1, 9)))
                    .ok_or(r.err(ErrorKind::LengthOverflow))
            }
            t::CLASS_DUMP => {
                parse_class_dump(r, id_size)?;
                Ok(r.pos_u64())
            }
            t::PRIMITIVE_ARRAY_NODATA_DUMP => {
                // The parser rejects a bad element type, so the probe must too.
                r.id(id_size)?;
                r.u4()?;
                r.u4()?;
                primitive_type(r)?;
                Ok(fixed(1, 9))
            }
            t::ROOT_JNI_GLOBAL => Ok(fixed(2, 0)),
            t::ROOT_JNI_LOCAL
            | t::ROOT_JAVA_FRAME
            | t::ROOT_JNI_MONITOR
            | t::ROOT_THREAD_OBJECT => Ok(fixed(1, 8)),
            // HEAP_DUMP_INFO is `u4 heap id, id name`: the same length as these roots.
            t::ROOT_NATIVE_STACK | t::ROOT_THREAD_BLOCK | t::HEAP_DUMP_INFO => Ok(fixed(1, 4)),
            _ => {
                if GcRootKind::from_tag(tag).is_some() {
                    Ok(fixed(1, 0))
                } else {
                    Err(Error::new(ErrorKind::UnknownSubRecordTag(tag), 0))
                }
            }
        }
    };
    match body(&mut r) {
        Ok(n) => Ok(SubRecordLen::Known(n)),
        Err(Error {
            kind: ErrorKind::UnexpectedEof { needed },
            offset,
        }) => offset
            .checked_add(needed)
            .map(SubRecordLen::NeedBytes)
            .ok_or(Error::new(ErrorKind::LengthOverflow, offset)),
        Err(e) => Err(e),
    }
}

/// The fixed-size header of an instance or array sub-record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectHeaderKind {
    Instance {
        class_id: u64,
        /// Declared length of the field bytes.
        field_bytes_len: u32,
    },
    ObjectArray {
        array_class_id: u64,
        length: u32,
    },
    PrimitiveArray {
        element_type: BasicType,
        length: u32,
    },
}

/// Header of an instance or array sub-record, parsed without its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectHeader {
    pub object_id: u64,
    pub stack_trace_serial: u32,
    pub kind: ObjectHeaderKind,
    /// Bytes from the tag to the first payload byte.
    pub header_len: u64,
    /// Payload bytes after the header (field bytes or elements).
    pub payload_len: u64,
}

impl ObjectHeader {
    /// Total length of the sub-record, tag included.
    pub const fn total_len(&self) -> u64 {
        // Both parts come from u4 lengths times at most 8, so this cannot overflow.
        self.header_len.saturating_add(self.payload_len)
    }
}

/// Parses the header of the instance or array sub-record at `prefix[0]`, so that a payload too
/// large to read in one piece can be streamed or skipped.
///
/// Returns `Ok(None)` when the tag is not an instance or array (those sub-records are small and
/// are parsed whole). A prefix shorter than the header is `UnexpectedEof`.
pub fn parse_object_header(prefix: &[u8], id_size: IdSize) -> Result<Option<ObjectHeader>> {
    use sub_tag as t;
    let mut r = Reader::new(prefix);
    let tag = r.u1()?;
    let id = id_size.bytes();
    let (object_id, stack_trace_serial, kind, payload_len) = match tag {
        t::INSTANCE_DUMP => {
            let object_id = r.id(id_size)?;
            let serial = r.u4()?;
            let class_id = r.id(id_size)?;
            let n = r.u4()?;
            let kind = ObjectHeaderKind::Instance {
                class_id,
                field_bytes_len: n,
            };
            (object_id, serial, kind, u64::from(n))
        }
        t::OBJECT_ARRAY_DUMP => {
            let object_id = r.id(id_size)?;
            let serial = r.u4()?;
            let n = r.u4()?;
            let array_class_id = r.id(id_size)?;
            let kind = ObjectHeaderKind::ObjectArray {
                array_class_id,
                length: n,
            };
            (object_id, serial, kind, u64::from(n).saturating_mul(id))
        }
        t::PRIMITIVE_ARRAY_DUMP => {
            let object_id = r.id(id_size)?;
            let serial = r.u4()?;
            let n = r.u4()?;
            let element_type = primitive_type(&mut r)?;
            let kind = ObjectHeaderKind::PrimitiveArray {
                element_type,
                length: n,
            };
            let size = u64::from(element_type.size(id_size));
            (object_id, serial, kind, u64::from(n).saturating_mul(size))
        }
        _ => return Ok(None),
    };
    Ok(Some(ObjectHeader {
        object_id,
        stack_trace_serial,
        kind,
        header_len: r.pos_u64(),
        payload_len,
    }))
}

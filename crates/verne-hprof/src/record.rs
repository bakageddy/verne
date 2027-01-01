//! Top-level records: the 9-byte record header and the metadata record bodies.

use crate::error::{Error, ErrorKind, Result, len_u64};
use crate::header::IdSize;
use crate::reader::Reader;
use crate::types::IdSlice;

/// Top-level record tags.
pub mod tag {
    pub const UTF8: u8 = 0x01;
    pub const LOAD_CLASS: u8 = 0x02;
    pub const UNLOAD_CLASS: u8 = 0x03;
    pub const STACK_FRAME: u8 = 0x04;
    pub const STACK_TRACE: u8 = 0x05;
    pub const ALLOC_SITES: u8 = 0x06;
    pub const HEAP_SUMMARY: u8 = 0x07;
    pub const START_THREAD: u8 = 0x0A;
    pub const END_THREAD: u8 = 0x0B;
    pub const HEAP_DUMP: u8 = 0x0C;
    pub const CPU_SAMPLES: u8 = 0x0D;
    pub const CONTROL_SETTINGS: u8 = 0x0E;
    pub const HEAP_DUMP_SEGMENT: u8 = 0x1C;
    pub const HEAP_DUMP_END: u8 = 0x2C;

    /// Name of a top-level tag, or `None` for an unknown tag.
    pub const fn name(tag: u8) -> Option<&'static str> {
        Some(match tag {
            UTF8 => "UTF8",
            LOAD_CLASS => "LOAD_CLASS",
            UNLOAD_CLASS => "UNLOAD_CLASS",
            STACK_FRAME => "STACK_FRAME",
            STACK_TRACE => "STACK_TRACE",
            ALLOC_SITES => "ALLOC_SITES",
            HEAP_SUMMARY => "HEAP_SUMMARY",
            START_THREAD => "START_THREAD",
            END_THREAD => "END_THREAD",
            HEAP_DUMP => "HEAP_DUMP",
            CPU_SAMPLES => "CPU_SAMPLES",
            CONTROL_SETTINGS => "CONTROL_SETTINGS",
            HEAP_DUMP_SEGMENT => "HEAP_DUMP_SEGMENT",
            HEAP_DUMP_END => "HEAP_DUMP_END",
            _ => return None,
        })
    }

    /// Whether the record body is a sequence of heap dump sub-records.
    pub const fn is_heap_dump(tag: u8) -> bool {
        matches!(tag, HEAP_DUMP | HEAP_DUMP_SEGMENT)
    }
}

/// Length of a top-level record header: `u1` tag, `u4` time offset, `u4` body length.
pub const RECORD_HEADER_LEN: usize = 9;

/// A top-level record header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    pub tag: u8,
    /// Microseconds since the header timestamp.
    pub time_offset_us: u32,
    /// Length of the body that follows the header.
    pub body_len: u64,
}

impl RecordHeader {
    /// Header plus body length.
    pub const fn total_len(&self) -> u64 {
        // body_len comes from a u4, so this cannot overflow.
        self.body_len.saturating_add(9)
    }
}

/// Parses a record header from the first 9 bytes of `data`.
#[inline]
pub fn parse_record_header(data: &[u8]) -> Result<RecordHeader> {
    let Some(h) = data.first_chunk::<RECORD_HEADER_LEN>() else {
        return Err(Error::new(ErrorKind::UnexpectedEof { needed: 9 }, 0));
    };
    let [tag, t0, t1, t2, t3, l0, l1, l2, l3] = *h;
    Ok(RecordHeader {
        tag,
        time_offset_us: u32::from_be_bytes([t0, t1, t2, t3]),
        body_len: u64::from(u32::from_be_bytes([l0, l1, l2, l3])),
    })
}

/// `UTF8` (0x01): a string with its identifier. The bytes are modified UTF-8 as written by the JVM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utf8<'a> {
    pub id: u64,
    pub bytes: &'a [u8],
}

/// `LOAD_CLASS` (0x02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadClass {
    pub class_serial: u32,
    pub class_id: u64,
    pub stack_trace_serial: u32,
    pub name_id: u64,
}

/// `UNLOAD_CLASS` (0x03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnloadClass {
    pub class_serial: u32,
}

/// `STACK_FRAME` (0x04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackFrame {
    pub frame_id: u64,
    pub method_name_id: u64,
    pub method_signature_id: u64,
    pub source_file_id: u64,
    pub class_serial: u32,
    /// `> 0` line number, `0` no line information, `-1` unknown, `-2` compiled, `-3` native.
    pub line: i32,
}

/// `STACK_TRACE` (0x05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackTrace<'a> {
    pub serial: u32,
    pub thread_serial: u32,
    /// Frame identifiers, innermost first.
    pub frames: IdSlice<'a>,
}

/// `START_THREAD` (0x0A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartThread {
    pub thread_serial: u32,
    pub thread_id: u64,
    pub stack_trace_serial: u32,
    pub name_id: u64,
    pub group_name_id: u64,
    pub parent_group_name_id: u64,
}

/// `END_THREAD` (0x0B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndThread {
    pub thread_serial: u32,
}

/// Checks that a fixed-layout body was consumed exactly.
fn finish(r: &Reader<'_>, tag: u8, body: &[u8]) -> Result<()> {
    if r.is_empty() {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::InvalidRecordLength {
                tag,
                len: len_u64(body.len()),
            },
            r.pos_u64(),
        ))
    }
}

pub fn parse_utf8(body: &[u8], id_size: IdSize) -> Result<Utf8<'_>> {
    let mut r = Reader::new(body);
    let id = r.id(id_size)?;
    Ok(Utf8 {
        id,
        bytes: r.remaining(),
    })
}

pub fn parse_load_class(body: &[u8], id_size: IdSize) -> Result<LoadClass> {
    let mut r = Reader::new(body);
    let v = LoadClass {
        class_serial: r.u4()?,
        class_id: r.id(id_size)?,
        stack_trace_serial: r.u4()?,
        name_id: r.id(id_size)?,
    };
    finish(&r, tag::LOAD_CLASS, body)?;
    Ok(v)
}

pub fn parse_unload_class(body: &[u8]) -> Result<UnloadClass> {
    let mut r = Reader::new(body);
    let v = UnloadClass {
        class_serial: r.u4()?,
    };
    finish(&r, tag::UNLOAD_CLASS, body)?;
    Ok(v)
}

pub fn parse_stack_frame(body: &[u8], id_size: IdSize) -> Result<StackFrame> {
    let mut r = Reader::new(body);
    let v = StackFrame {
        frame_id: r.id(id_size)?,
        method_name_id: r.id(id_size)?,
        method_signature_id: r.id(id_size)?,
        source_file_id: r.id(id_size)?,
        class_serial: r.u4()?,
        line: i32::from_be_bytes(*r.array::<4>()?),
    };
    finish(&r, tag::STACK_FRAME, body)?;
    Ok(v)
}

pub fn parse_stack_trace(body: &[u8], id_size: IdSize) -> Result<StackTrace<'_>> {
    let mut r = Reader::new(body);
    let serial = r.u4()?;
    let thread_serial = r.u4()?;
    let count = r.u4()?;
    let frames = r.bytes_times(u64::from(count), id_size.bytes())?;
    finish(&r, tag::STACK_TRACE, body)?;
    Ok(StackTrace {
        serial,
        thread_serial,
        frames: IdSlice::new(frames, id_size),
    })
}

pub fn parse_start_thread(body: &[u8], id_size: IdSize) -> Result<StartThread> {
    let mut r = Reader::new(body);
    let v = StartThread {
        thread_serial: r.u4()?,
        thread_id: r.id(id_size)?,
        stack_trace_serial: r.u4()?,
        name_id: r.id(id_size)?,
        group_name_id: r.id(id_size)?,
        parent_group_name_id: r.id(id_size)?,
    };
    finish(&r, tag::START_THREAD, body)?;
    Ok(v)
}

pub fn parse_end_thread(body: &[u8]) -> Result<EndThread> {
    let mut r = Reader::new(body);
    let v = EndThread {
        thread_serial: r.u4()?,
    };
    finish(&r, tag::END_THREAD, body)?;
    Ok(v)
}

/// A top-level record with its body decoded where verne understands it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    Utf8(Utf8<'a>),
    LoadClass(LoadClass),
    UnloadClass(UnloadClass),
    StackFrame(StackFrame),
    StackTrace(StackTrace<'a>),
    StartThread(StartThread),
    EndThread(EndThread),
    /// `HEAP_DUMP` or `HEAP_DUMP_SEGMENT`: iterate the body with [`crate::SubRecords`].
    HeapDump {
        tag: u8,
        body: &'a [u8],
    },
    HeapDumpEnd,
    /// Any other tag (known but not decoded, or unknown), skipped by length.
    Other {
        tag: u8,
        body: &'a [u8],
    },
}

/// Decodes a record body according to its tag.
pub fn parse_record(tag: u8, body: &[u8], id_size: IdSize) -> Result<Record<'_>> {
    Ok(match tag {
        tag::UTF8 => Record::Utf8(parse_utf8(body, id_size)?),
        tag::LOAD_CLASS => Record::LoadClass(parse_load_class(body, id_size)?),
        tag::UNLOAD_CLASS => Record::UnloadClass(parse_unload_class(body)?),
        tag::STACK_FRAME => Record::StackFrame(parse_stack_frame(body, id_size)?),
        tag::STACK_TRACE => Record::StackTrace(parse_stack_trace(body, id_size)?),
        tag::START_THREAD => Record::StartThread(parse_start_thread(body, id_size)?),
        tag::END_THREAD => Record::EndThread(parse_end_thread(body)?),
        tag::HEAP_DUMP | tag::HEAP_DUMP_SEGMENT => Record::HeapDump { tag, body },
        tag::HEAP_DUMP_END => Record::HeapDumpEnd,
        _ => Record::Other { tag, body },
    })
}

/// Iterator over the top-level records of an in-memory dump (the bytes after the file header).
///
/// Yields the record's offset within `data`, its header, and its decoded body. Stops after the
/// first error. Used by tests and small in-memory dumps; the indexer reads records in chunks.
#[derive(Debug, Clone)]
pub struct Records<'a> {
    r: Reader<'a>,
    id_size: IdSize,
    failed: bool,
}

impl<'a> Records<'a> {
    pub const fn new(data: &'a [u8], id_size: IdSize) -> Self {
        Self {
            r: Reader::new(data),
            id_size,
            failed: false,
        }
    }

    fn step(&mut self) -> Result<(u64, RecordHeader, Record<'a>)> {
        let at = self.r.pos_u64();
        let h = parse_record_header(self.r.remaining()).map_err(|e| e.rebased(at))?;
        self.r.array::<RECORD_HEADER_LEN>()?;
        let body_at = self.r.pos_u64();
        let body = self.r.bytes(h.body_len)?;
        let rec = parse_record(h.tag, body, self.id_size).map_err(|e| e.rebased(body_at))?;
        Ok((at, h, rec))
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = Result<(u64, RecordHeader, Record<'a>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.r.is_empty() {
            return None;
        }
        let item = self.step();
        self.failed = item.is_err();
        Some(item)
    }
}

//! Zero-copy parser for the HPROF heap dump format.
//!
//! Rules for this crate:
//! - Input is untrusted. Every malformed input yields an `Err`; nothing here may panic, and no
//!   allocation may be sized by an unchecked length field.
//! - It parses byte slices only. Reading files is the caller's job (`verne-store`).
//! - Offsets and lengths that describe the dump are `u64`, never `usize` (wasm32 is a target).

#![forbid(unsafe_code)]
#![deny(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod error;
mod header;
mod heap;
mod reader;
mod record;
mod types;

#[cfg(any(test, feature = "testkit"))]
pub mod testkit;

#[cfg(test)]
mod tests;

pub use error::{Error, ErrorKind, Result};
pub use header::{Header, IdSize, Version, parse_header};
pub use heap::{
    ClassDump, ConstantPoolEntry, ConstantPoolIter, FieldDecl, GcRoot, GcRootKind, Instance,
    InstanceFieldIter, ObjectArray, ObjectHeader, ObjectHeaderKind, PrimitiveArray, StaticField,
    StaticFieldIter, SubRecord, SubRecordLen, SubRecords, parse_object_header, sub_record_len,
    sub_tag,
};
pub use record::{
    EndThread, LoadClass, RECORD_HEADER_LEN, Record, RecordHeader, Records, StackFrame, StackTrace,
    StartThread, UnloadClass, Utf8, parse_end_thread, parse_load_class, parse_record,
    parse_record_header, parse_stack_frame, parse_stack_trace, parse_start_thread,
    parse_unload_class, parse_utf8, tag,
};
pub use types::{BasicType, IdIter, IdSlice, Value};

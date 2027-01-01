//! Stage 0: read the header and walk the top-level records.
//!
//! When the source has the dump as a slice (mapped, or in memory), records are parsed where
//! they are. Otherwise metadata records (strings, classes, frames, traces, threads) are read in
//! large sequential chunks. Either way heap dump bodies are only located, never read: after a
//! skip the next record header is fetched with a small read (or, from a slice, touched).

use verne_hprof::{
    EndThread, Header, LoadClass, RECORD_HEADER_LEN, StackFrame, StartThread, UnloadClass,
    parse_end_thread, parse_header, parse_load_class, parse_record_header, parse_stack_frame,
    parse_stack_trace, parse_start_thread, parse_unload_class, parse_utf8, tag,
};
use verne_store::{Borrowed, DumpSource, Owned, Storage};

use crate::cancel::{Cancel, SCAN_EVERY};
use crate::error::IndexError;

/// Read size while walking metadata sequentially.
const SEQUENTIAL_READ: u64 = 8 << 20;
/// Read size after jumping over a heap dump body.
const PROBE_READ: u64 = 4 << 10;
/// Bytes read to find the header (format string is at most 32 bytes, then 12 more).
const HEADER_READ: u64 = 64;

/// A `HEAP_DUMP` or `HEAP_DUMP_SEGMENT` record located by the scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub tag: u8,
    /// File offset of the record header.
    pub record_offset: u64,
    /// File offset of the body (first sub-record).
    pub body_offset: u64,
    pub body_len: u64,
}

/// Count and total body bytes per top-level tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagStats {
    counts: [u64; 256],
    body_bytes: [u64; 256],
}

impl Default for TagStats {
    fn default() -> Self {
        Self {
            counts: [0; 256],
            body_bytes: [0; 256],
        }
    }
}

impl TagStats {
    fn add(&mut self, tag: u8, body_len: u64) {
        let i = usize::from(tag);
        if let Some(c) = self.counts.get_mut(i) {
            *c = c.saturating_add(1);
        }
        if let Some(b) = self.body_bytes.get_mut(i) {
            *b = b.saturating_add(body_len);
        }
    }

    pub fn count(&self, tag: u8) -> u64 {
        self.counts.get(usize::from(tag)).copied().unwrap_or(0)
    }

    pub fn body_bytes(&self, tag: u8) -> u64 {
        self.body_bytes.get(usize::from(tag)).copied().unwrap_or(0)
    }

    /// `(tag, count, body bytes)` for every tag seen, in tag order.
    pub fn iter(&self) -> impl Iterator<Item = (u8, u64, u64)> + '_ {
        (0..=u8::MAX)
            .map(|t| (t, self.count(t), self.body_bytes(t)))
            .filter(|&(_, c, _)| c > 0)
    }
}

/// `UTF8` records: one byte arena plus an id-sorted lookup table.
///
/// Owned when built by the scan, borrowed when read from an index (or through
/// [`view`](StringTable::view)); see [`Storage`].
#[derive(Debug, Clone, Default)]
pub struct StringTable<S: Storage = Owned> {
    arena: S::Arr<u8>,
    /// String ids, ascending and distinct.
    ids: S::Arr<u64>,
    /// `[start, end)` of each id's bytes in `arena`.
    spans: S::Arr<[u64; 2]>,
    duplicates: u64,
}

impl StringTable {
    fn push(&mut self, id: u64, bytes: &[u8]) {
        let start = self.arena.len() as u64;
        self.arena.extend_from_slice(bytes);
        self.ids.push(id);
        self.spans.push([start, self.arena.len() as u64]);
    }

    fn finish(&mut self) {
        // HotSpot writes ids in increasing order, so this is usually a no-op check.
        if !self.ids.is_sorted() {
            // Stable: the first definition of an id stays first.
            let mut order: Vec<usize> = (0..self.ids.len()).collect();
            order.sort_by_key(|&i| self.ids.get(i).copied().unwrap_or(0));
            self.ids = order
                .iter()
                .filter_map(|&i| self.ids.get(i).copied())
                .collect();
            self.spans = order
                .iter()
                .filter_map(|&i| self.spans.get(i).copied())
                .collect();
        }
        // The first definition of an id wins.
        let before = self.ids.len();
        let mut kept = 0usize;
        for i in 0..before {
            let (Some(&id), Some(&span)) = (self.ids.get(i), self.spans.get(i)) else {
                break;
            };
            if kept > 0 && self.ids.get(kept - 1) == Some(&id) {
                continue;
            }
            if let (Some(d), Some(sp)) = (self.ids.get_mut(kept), self.spans.get_mut(kept)) {
                *d = id;
                *sp = span;
            }
            kept += 1;
        }
        self.ids.truncate(kept);
        self.spans.truncate(kept);
        self.duplicates = u64::try_from(before - kept).unwrap_or(0);
        self.arena.shrink_to_fit();
        self.ids.shrink_to_fit();
        self.spans.shrink_to_fit();
    }

    /// The table over borrowed arrays (nothing is copied).
    pub fn view(&self) -> StringTable<Borrowed<'_>> {
        StringTable {
            arena: &self.arena,
            ids: &self.ids,
            spans: &self.spans,
            duplicates: self.duplicates,
        }
    }
}

impl<'a> StringTable<Borrowed<'a>> {
    /// A table over stored arrays: `ids` ascending, one `[start, end)` span per id into
    /// `arena`. Fails if the lengths disagree; spans out of range read as missing strings.
    pub fn from_parts(
        arena: &'a [u8],
        ids: &'a [u64],
        spans: &'a [[u64; 2]],
        duplicates: u64,
    ) -> Result<Self, IndexError> {
        if ids.len() != spans.len() {
            return Err(IndexError::BadIndex("string table"));
        }
        Ok(Self {
            arena,
            ids,
            spans,
            duplicates,
        })
    }
}

impl<S: Storage> StringTable<S> {
    /// The arrays to store: arena, ids, spans.
    pub fn parts(&self) -> (&[u8], &[u64], &[[u64; 2]]) {
        (self.arena.as_ref(), self.ids.as_ref(), self.spans.as_ref())
    }

    /// Raw (modified UTF-8) bytes of string `id`.
    pub fn get(&self, id: u64) -> Option<&[u8]> {
        let i = self.ids.as_ref().binary_search(&id).ok()?;
        let [start, end] = *self.spans.as_ref().get(i)?;
        self.arena
            .as_ref()
            .get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
    }

    /// String `id`, lossily decoded.
    pub fn get_str(&self, id: u64) -> Option<std::borrow::Cow<'_, str>> {
        self.get(id).map(String::from_utf8_lossy)
    }

    /// Number of distinct string ids.
    pub fn len(&self) -> usize {
        self.ids.as_ref().len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.as_ref().is_empty()
    }

    /// Total bytes of string data.
    pub fn arena_bytes(&self) -> u64 {
        u64::try_from(self.arena.as_ref().len()).unwrap_or(u64::MAX)
    }

    /// `UTF8` records whose id had already been defined (ignored).
    pub fn duplicates(&self) -> u64 {
        self.duplicates
    }

    /// Bytes held by the table (arena plus lookup).
    pub fn heap_bytes(&self) -> u64 {
        self.arena_bytes()
            .saturating_add(24u64.saturating_mul(self.len() as u64))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TraceEntry {
    pub(crate) serial: u32,
    pub(crate) thread_serial: u32,
    pub(crate) start: usize,
    pub(crate) len: usize,
}

/// One stack trace, frames innermost first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackTraceRef<'a> {
    pub serial: u32,
    pub thread_serial: u32,
    pub frame_ids: &'a [u64],
}

/// `STACK_TRACE` records with their frame ids in one arena.
#[derive(Debug, Clone, Default)]
pub struct StackTraces {
    pub(crate) frame_ids: Vec<u64>,
    pub(crate) traces: Vec<TraceEntry>,
}

impl StackTraces {
    fn push(&mut self, serial: u32, thread_serial: u32, frames: impl Iterator<Item = u64>) {
        let start = self.frame_ids.len();
        self.frame_ids.extend(frames);
        self.traces.push(TraceEntry {
            serial,
            thread_serial,
            start,
            len: self.frame_ids.len().saturating_sub(start),
        });
    }

    fn finish(&mut self) {
        if !self.traces.is_sorted_by_key(|t| t.serial) {
            self.traces.sort_by_key(|t| t.serial);
        }
    }

    fn entry(&self, e: &TraceEntry) -> StackTraceRef<'_> {
        StackTraceRef {
            serial: e.serial,
            thread_serial: e.thread_serial,
            frame_ids: e
                .start
                .checked_add(e.len)
                .and_then(|end| self.frame_ids.get(e.start..end))
                .unwrap_or_default(),
        }
    }

    pub fn get(&self, serial: u32) -> Option<StackTraceRef<'_>> {
        let i = self
            .traces
            .binary_search_by_key(&serial, |t| t.serial)
            .ok()?;
        self.traces.get(i).map(|e| self.entry(e))
    }

    pub fn iter(&self) -> impl Iterator<Item = StackTraceRef<'_>> + '_ {
        self.traces.iter().map(|e| self.entry(e))
    }

    pub fn len(&self) -> usize {
        self.traces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.traces.is_empty()
    }

    /// Total frame references across all traces.
    pub fn frame_refs(&self) -> usize {
        self.frame_ids.len()
    }
}

/// Everything stage 0 learns from the top-level records.
#[derive(Debug, Clone)]
pub struct Scan {
    pub header: Header,
    /// Length of the file header (offset of the first record).
    pub header_len: u64,
    pub file_len: u64,
    pub strings: StringTable,
    pub classes: Vec<LoadClass>,
    pub unloaded_classes: Vec<UnloadClass>,
    pub frames: Vec<StackFrame>,
    pub traces: StackTraces,
    pub threads: Vec<StartThread>,
    pub ended_threads: Vec<EndThread>,
    /// Heap dump records in file order.
    pub segments: Vec<Segment>,
    pub tags: TagStats,
    pub records: u64,
    pub heap_dump_end_seen: bool,
    /// Offset of a final record that runs past the end of the file, if any. The scan stops there.
    pub truncated_at: Option<u64>,
    /// Bytes read from the source, and in how many reads.
    pub bytes_read: u64,
    pub read_calls: u64,
}

/// Sliding read window over the source, or the source's own bytes.
struct Window<'s, S: ?Sized> {
    src: &'s S,
    /// The whole dump, when the source has it as a slice: no reads, no buffer.
    all: Option<&'s [u8]>,
    file_len: u64,
    buf: Vec<u8>,
    /// File offset of `buf[0]`.
    start: u64,
    bytes_read: u64,
    read_calls: u64,
}

impl<'s, S: DumpSource + ?Sized> Window<'s, S> {
    fn new(src: &'s S) -> Self {
        Self {
            src,
            all: src.as_slice(),
            file_len: src.len(),
            buf: Vec::new(),
            start: 0,
            bytes_read: 0,
            read_calls: 0,
        }
    }

    fn end(&self) -> u64 {
        self.start
            .saturating_add(u64::try_from(self.buf.len()).unwrap_or(u64::MAX))
    }

    /// The bytes `offset..offset + n`. The caller has checked they lie inside the file.
    fn get(&mut self, offset: u64, n: u64) -> Result<&[u8], IndexError> {
        let want_end = offset.saturating_add(n);
        if let Some(all) = self.all {
            return usize::try_from(offset)
                .ok()
                .zip(usize::try_from(want_end).ok())
                .and_then(|(lo, hi)| all.get(lo..hi))
                .ok_or(IndexError::Store(verne_store::StoreError::OutOfRange {
                    offset,
                    len: n,
                    source_len: self.file_len,
                }));
        }
        if offset < self.start || want_end > self.end() {
            // Sequential continuation reads a big chunk; a jump (over a heap dump body) probes.
            let sequential = offset >= self.start && offset <= self.end();
            let chunk = if sequential {
                SEQUENTIAL_READ
            } else {
                PROBE_READ
            };
            let len = n.max(chunk).min(self.file_len.saturating_sub(offset));
            let len = usize::try_from(len).map_err(|_| verne_store::StoreError::OutOfRange {
                offset,
                len,
                source_len: self.file_len,
            })?;
            self.buf.resize(len, 0);
            self.src.read_exact_at(offset, &mut self.buf)?;
            self.start = offset;
            self.bytes_read = self
                .bytes_read
                .saturating_add(u64::try_from(len).unwrap_or(0));
            self.read_calls = self.read_calls.saturating_add(1);
        }
        let lo = usize::try_from(offset.saturating_sub(self.start)).unwrap_or(usize::MAX);
        let hi = usize::try_from(want_end.saturating_sub(self.start)).unwrap_or(usize::MAX);
        self.buf
            .get(lo..hi)
            .ok_or(IndexError::Store(verne_store::StoreError::OutOfRange {
                offset,
                len: n,
                source_len: self.file_len,
            }))
    }
}

/// Stage 0. Reads the header and all metadata records, and locates every heap dump body.
pub fn scan<S: DumpSource + ?Sized>(src: &S) -> Result<Scan, IndexError> {
    scan_cancellable(src, &Cancel::new())
}

/// [`scan`], returning [`IndexError::Cancelled`] soon after `cancel` is set.
pub fn scan_cancellable<S: DumpSource + ?Sized>(
    src: &S,
    cancel: &Cancel,
) -> Result<Scan, IndexError> {
    cancel.check()?;
    let mut w = Window::new(src);
    let file_len = w.file_len;
    let head = w.get(0, HEADER_READ.min(file_len))?;
    let (header, header_len) = parse_header(head)?;
    let header_len = u64::try_from(header_len).unwrap_or(u64::MAX);
    let id_size = header.id_size;

    let mut out = Scan {
        header,
        header_len,
        file_len,
        strings: StringTable::default(),
        classes: Vec::new(),
        unloaded_classes: Vec::new(),
        frames: Vec::new(),
        traces: StackTraces::default(),
        threads: Vec::new(),
        ended_threads: Vec::new(),
        segments: Vec::new(),
        tags: TagStats::default(),
        records: 0,
        heap_dump_end_seen: false,
        truncated_at: None,
        bytes_read: 0,
        read_calls: 0,
    };

    let header_size = u64::try_from(RECORD_HEADER_LEN).unwrap_or(9);
    let mut pos = header_len;
    while pos < file_len {
        if file_len.saturating_sub(pos) < header_size {
            out.truncated_at = Some(pos);
            break;
        }
        let rh = parse_record_header(w.get(pos, header_size)?).map_err(|e| e.rebased(pos))?;
        let body_offset = pos.saturating_add(header_size);
        let end = body_offset.saturating_add(rh.body_len);
        if end > file_len {
            out.truncated_at = Some(pos);
            break;
        }
        out.tags.add(rh.tag, rh.body_len);
        out.records = out.records.saturating_add(1);
        if out.records.is_multiple_of(SCAN_EVERY) {
            cancel.check()?;
        }
        let rebase = |e: verne_hprof::Error| e.rebased(body_offset);
        match rh.tag {
            tag::HEAP_DUMP | tag::HEAP_DUMP_SEGMENT => out.segments.push(Segment {
                tag: rh.tag,
                record_offset: pos,
                body_offset,
                body_len: rh.body_len,
            }),
            tag::HEAP_DUMP_END => out.heap_dump_end_seen = true,
            tag::UTF8 => {
                let s = parse_utf8(w.get(body_offset, rh.body_len)?, id_size).map_err(rebase)?;
                out.strings.push(s.id, s.bytes);
            }
            tag::LOAD_CLASS => {
                let body = w.get(body_offset, rh.body_len)?;
                out.classes
                    .push(parse_load_class(body, id_size).map_err(rebase)?);
            }
            tag::UNLOAD_CLASS => {
                let body = w.get(body_offset, rh.body_len)?;
                out.unloaded_classes
                    .push(parse_unload_class(body).map_err(rebase)?);
            }
            tag::STACK_FRAME => {
                let body = w.get(body_offset, rh.body_len)?;
                out.frames
                    .push(parse_stack_frame(body, id_size).map_err(rebase)?);
            }
            tag::STACK_TRACE => {
                let body = w.get(body_offset, rh.body_len)?;
                let t = parse_stack_trace(body, id_size).map_err(rebase)?;
                out.traces.push(t.serial, t.thread_serial, t.frames.iter());
            }
            tag::START_THREAD => {
                let body = w.get(body_offset, rh.body_len)?;
                out.threads
                    .push(parse_start_thread(body, id_size).map_err(rebase)?);
            }
            tag::END_THREAD => {
                let body = w.get(body_offset, rh.body_len)?;
                out.ended_threads
                    .push(parse_end_thread(body).map_err(rebase)?);
            }
            // Known-but-unused and unknown tags are skipped by length.
            _ => {}
        }
        pos = end;
    }
    out.strings.finish();
    out.traces.finish();
    out.bytes_read = w.bytes_read;
    out.read_calls = w.read_calls;
    Ok(out)
}

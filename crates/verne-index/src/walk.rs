//! Walking heap dump bodies: straight out of the dump's bytes when the source has them as a
//! slice (a mapped file, a dump in memory), else through a bounded read window.
//!
//! With a slice ([`DumpSource::as_slice`]) a unit is walked in one go with the zero-copy
//! parser: every record body the visitors see borrows the dump's own bytes, and nothing is read
//! or copied.
//!
//! Without one, a unit (a whole `HEAP_DUMP_SEGMENT`, or a piece of a large body cut at a sub-record boundary)
//! is read into a reusable buffer of at most `window` bytes and walked with the zero-copy parser.
//! A unit that fits is read with one call. Longer units are walked window by window: the partial
//! sub-record at the end of a window starts the next one. A single sub-record larger than the
//! window is never read whole: primitive array payloads are skipped without reading them, object
//! array elements are streamed window by window, and of an instance only the field bytes that fit
//! in one window are read (a class layout never needs more).

use verne_hprof::{
    BasicType, ClassDump, ErrorKind, GcRoot, IdSize, IdSlice, ObjectHeaderKind, SubRecord,
    SubRecordLen, SubRecords, parse_object_header, sub_record_len,
};
use verne_store::DumpSource;

use crate::cancel::Cancel;
use crate::error::IndexError;
use crate::scan::Segment;

/// Default read window per worker. Larger windows did not read faster on the 2.7 GB dump
/// (4 MiB vs 1 MiB vs 256 KiB, within noise), and each worker holds one.
pub const DEFAULT_WINDOW: u64 = 1 << 20;
/// Smallest accepted window. A class dump larger than the window is an error, so real dumps
/// need the default; small windows exist to test the streaming paths.
pub const MIN_WINDOW: u64 = 256;
/// Bodies longer than this are cut into units of about [`DEFAULT_UNIT_TARGET`] bytes.
pub const DEFAULT_SPLIT_ABOVE: u64 = 64 << 20;
/// Target unit length when a long body is cut.
pub const DEFAULT_UNIT_TARGET: u64 = 4 << 20;

/// A contiguous run of whole sub-records inside one heap dump body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    /// Index of the body in the scan's segment list.
    pub segment: usize,
    /// File offset of the first sub-record.
    pub start: u64,
    /// File offset just past the last sub-record.
    pub end: u64,
}

impl Unit {
    pub const fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// Receives the sub-records of a unit in file order.
pub(crate) trait Visitor {
    fn class_dump(&mut self, cd: &ClassDump<'_>) -> Result<(), IndexError>;
    fn root(&mut self, root: &GcRoot);
    /// `fields` holds all `declared_len` field bytes (instances longer than the read window
    /// are read whole into a temporary buffer).
    fn instance(
        &mut self,
        object_id: u64,
        class_id: u64,
        fields: &[u8],
        declared_len: u32,
    ) -> Result<(), IndexError>;
    /// Starts an object array. Its elements follow in one or more calls to
    /// [`Visitor::object_array_elements`].
    fn object_array(&mut self, array_id: u64, class_id: u64, length: u32)
    -> Result<(), IndexError>;
    fn object_array_elements(&mut self, elements: IdSlice<'_>) -> Result<(), IndexError>;
    /// A primitive array (Android arrays without data included).
    fn primitive_array(
        &mut self,
        array_id: u64,
        element_type: BasicType,
        length: u32,
    ) -> Result<(), IndexError>;
    /// A sub-record starts at file offset `offset`: called about every
    /// [`Walker::with_splits`] bytes, before the sub-record is visited.
    fn split_point(&mut self, _offset: u64) {}
    /// The next instance or array visited starts at file offset `offset`: called once per
    /// instance and array, just before its [`Visitor::instance`], [`Visitor::object_array`]
    /// or [`Visitor::primitive_array`]. `record` is the whole sub-record when the walk has it
    /// in hand (always with a slice; with a read window, unless the record is larger than it).
    #[inline]
    fn object_at(&mut self, _offset: u64, _record: Option<&[u8]>) {}
}

/// Reads units through a reusable buffer.
#[derive(Debug)]
pub(crate) struct Walker {
    buf: Vec<u8>,
    window: usize,
    /// File offset of `buf[0]` and number of valid bytes.
    buf_start: u64,
    buf_len: usize,
    /// Distance between split points (`u64::MAX`: none) and the offset of the next one.
    split_every: u64,
    next_split: u64,
    pub(crate) bytes_read: u64,
    pub(crate) read_calls: u64,
}

fn u64_of(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

impl Walker {
    pub(crate) fn new(window: u64) -> Self {
        let window = usize::try_from(window.max(MIN_WINDOW)).unwrap_or(usize::MAX);
        Self {
            buf: Vec::new(),
            window,
            buf_start: 0,
            buf_len: 0,
            split_every: u64::MAX,
            next_split: u64::MAX,
            bytes_read: 0,
            read_calls: 0,
        }
    }

    /// A walker that reports a [`Visitor::split_point`] at the first sub-record start at least
    /// `every` bytes after the unit start or the previous split point.
    pub(crate) fn with_splits(window: u64, every: u64) -> Self {
        let mut w = Self::new(window);
        w.split_every = every.max(1);
        w
    }

    /// Makes `buf[0..]` hold the bytes from `pos`, as many as the window allows up to `end`.
    /// Bytes already in the buffer are moved rather than read again.
    fn refill<S: DumpSource + ?Sized>(
        &mut self,
        src: &S,
        pos: u64,
        end: u64,
    ) -> Result<(), IndexError> {
        let want = usize::try_from(end.saturating_sub(pos).min(u64_of(self.window)))
            .unwrap_or(self.window);
        if self.buf.len() < want {
            // Grow only; contents are overwritten below.
            self.buf.resize(want, 0);
        }
        let buf_end = self.buf_start.saturating_add(u64_of(self.buf_len));
        let mut have = 0usize;
        if pos >= self.buf_start && pos < buf_end {
            let off = usize::try_from(pos - self.buf_start).unwrap_or(0);
            have = (self.buf_len - off).min(want);
            self.buf.copy_within(off..off + have, 0);
        }
        if have < want {
            let dst = self.buf.get_mut(have..want).unwrap_or_default();
            src.read_exact_at(pos.saturating_add(u64_of(have)), dst)?;
            self.bytes_read = self.bytes_read.saturating_add(u64_of(want - have));
            self.read_calls = self.read_calls.saturating_add(1);
        }
        self.buf_start = pos;
        self.buf_len = want;
        Ok(())
    }

    /// Walks the sub-records in `start..end`.
    pub(crate) fn walk<S: DumpSource + ?Sized, V: Visitor>(
        &mut self,
        src: &S,
        id_size: IdSize,
        start: u64,
        end: u64,
        v: &mut V,
    ) -> Result<(), IndexError> {
        if let Some(all) = src.as_slice() {
            return self.walk_bytes(unit_bytes(all, start, end)?, id_size, start, v);
        }
        // Nothing in the buffer is valid for a new unit (another unit may have been read).
        self.buf_len = 0;
        self.next_split = start.saturating_add(self.split_every);
        let mut pos = start;
        // Position at which the buffer was last refilled because a sub-record crossed its end;
        // a second boundary at the same position means the sub-record cannot be walked.
        let mut refilled_at = None;
        while pos < end {
            let buf_end = self.buf_start.saturating_add(u64_of(self.buf_len));
            if pos < self.buf_start || pos >= buf_end {
                self.refill(src, pos, end)?;
            }
            let off = usize::try_from(pos - self.buf_start).unwrap_or(0);
            let avail_end = usize::try_from(end.saturating_sub(self.buf_start))
                .unwrap_or(usize::MAX)
                .min(self.buf_len);
            let avail = self.buf.get(off..avail_end).unwrap_or_default();
            let mut splits = Splits {
                base: pos,
                every: self.split_every,
                next: &mut self.next_split,
            };
            let walked = match id_size {
                IdSize::U8 => walk_slice::<8, V>(avail, &mut splits, v),
                IdSize::U4 => walk_slice::<4, V>(avail, &mut splits, v),
            };
            let at = match walked {
                Ok(None) => {
                    pos = pos.saturating_add(u64_of(avail.len()));
                    continue;
                }
                Ok(Some(at)) => u64_of(at),
                Err(WalkError::Parse(e)) => return Err(e.rebased(pos).into()),
                Err(WalkError::Visitor(e)) => return Err(e),
            };
            // A sub-record starts at `rec_pos` and runs past the bytes in hand.
            let rec_pos = pos.saturating_add(at);
            let rec_off = usize::try_from(at).unwrap_or(0);
            let head = avail.get(rec_off..).unwrap_or_default();
            let in_hand_to_end = rec_pos.saturating_add(u64_of(head.len())) >= end;
            if in_hand_to_end {
                // Everything up to the end of the unit is in hand, so the body is truncated.
                let e = match SubRecords::new(head, id_size).next() {
                    Some(Err(e)) => e,
                    _ => verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: 1 }, 0),
                };
                return Err(e.rebased(rec_pos).into());
            }
            match parse_object_header(head, id_size) {
                Ok(Some(h)) if h.total_len() > u64_of(self.window) => {
                    let rec_end = rec_pos.saturating_add(h.total_len());
                    if rec_end > end {
                        let e = verne_hprof::Error::new(
                            ErrorKind::UnexpectedEof {
                                needed: h.total_len(),
                            },
                            0,
                        );
                        return Err(e.rebased(rec_pos).into());
                    }
                    let payload_at = rec_pos.saturating_add(h.header_len);
                    v.object_at(rec_pos, None);
                    self.large_object(src, id_size, &h, payload_at, v)?;
                    pos = rec_end;
                }
                _ => {
                    if refilled_at == Some(rec_pos) {
                        return Err(IndexError::SubRecordTooLarge {
                            offset: rec_pos,
                            window: u64_of(self.window),
                        });
                    }
                    refilled_at = Some(rec_pos);
                    self.refill(src, rec_pos, end)?;
                    pos = rec_pos;
                }
            }
        }
        Ok(())
    }

    /// Walks the whole sub-records of `data`, the bytes of a unit that starts at file offset
    /// `start`.
    fn walk_bytes<V: Visitor>(
        &mut self,
        data: &[u8],
        id_size: IdSize,
        start: u64,
        v: &mut V,
    ) -> Result<(), IndexError> {
        self.next_split = start.saturating_add(self.split_every);
        let mut splits = Splits {
            base: start,
            every: self.split_every,
            next: &mut self.next_split,
        };
        let walked = match id_size {
            IdSize::U8 => walk_slice::<8, V>(data, &mut splits, v),
            IdSize::U4 => walk_slice::<4, V>(data, &mut splits, v),
        };
        match walked {
            Ok(None) => Ok(()),
            // A sub-record runs past the end of the unit: the body is truncated.
            Ok(Some(at)) => {
                let head = data.get(at..).unwrap_or_default();
                let e = match SubRecords::new(head, id_size).next() {
                    Some(Err(e)) => e,
                    _ => verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: 1 }, 0),
                };
                Err(e.rebased(start.saturating_add(u64_of(at))).into())
            }
            Err(WalkError::Parse(e)) => Err(e.rebased(start).into()),
            Err(WalkError::Visitor(e)) => Err(e),
        }
    }

    /// An instance or array larger than the window.
    fn large_object<S: DumpSource + ?Sized, V: Visitor>(
        &mut self,
        src: &S,
        id_size: IdSize,
        h: &verne_hprof::ObjectHeader,
        payload_at: u64,
        v: &mut V,
    ) -> Result<(), IndexError> {
        match h.kind {
            ObjectHeaderKind::PrimitiveArray {
                element_type,
                length,
            } => v.primitive_array(h.object_id, element_type, length),
            ObjectHeaderKind::Instance {
                class_id,
                field_bytes_len,
            } => {
                // Reference fields can sit anywhere in the field bytes, so a long instance is
                // read whole into a temporary buffer. The JVM caps a class at 65535 fields of
                // at most 8 bytes, so a real instance is far below the u32 length limit.
                let len = usize::try_from(h.payload_len).map_err(|_| IndexError::TooManyObjects)?;
                let mut fields = vec![0u8; len];
                src.read_exact_at(payload_at, &mut fields)?;
                self.bytes_read = self.bytes_read.saturating_add(h.payload_len);
                self.read_calls = self.read_calls.saturating_add(1);
                self.buf_len = 0;
                v.instance(h.object_id, class_id, &fields, field_bytes_len)
            }
            ObjectHeaderKind::ObjectArray {
                array_class_id,
                length,
            } => {
                v.object_array(h.object_id, array_class_id, length)?;
                let id = id_size.bytes();
                // Whole identifiers per window.
                let step = (u64_of(self.window) / id).max(1) * id;
                let end = payload_at.saturating_add(h.payload_len);
                let mut at = payload_at;
                while at < end {
                    let piece_end = at.saturating_add(step).min(end);
                    self.buf_len = 0;
                    self.refill(src, at, piece_end)?;
                    let bytes = self.buf.get(..self.buf_len).unwrap_or_default();
                    v.object_array_elements(IdSlice::new(bytes, id_size))?;
                    at = piece_end;
                }
                // The buffer now holds array elements, not sub-records.
                self.buf_len = 0;
                Ok(())
            }
        }
    }

    /// Cuts `seg` into units of about `target` bytes at sub-record boundaries. Reads only the
    /// sub-record headers it needs (large array payloads are skipped).
    #[allow(clippy::too_many_arguments)]
    fn split<S: DumpSource + ?Sized>(
        &mut self,
        src: &S,
        id_size: IdSize,
        index: usize,
        seg: &Segment,
        target: u64,
        out: &mut Vec<Unit>,
        cancel: &Cancel,
    ) -> Result<(), IndexError> {
        let end = seg.body_offset.saturating_add(seg.body_len);
        if let Some(all) = src.as_slice() {
            let body = unit_bytes(all, seg.body_offset, end)?;
            return split_bytes(body, id_size, index, seg.body_offset, target, out, cancel);
        }
        self.buf_len = 0;
        let mut pos = seg.body_offset;
        let mut unit_start = pos;
        while pos < end {
            let buf_end = self.buf_start.saturating_add(u64_of(self.buf_len));
            if pos < self.buf_start || pos >= buf_end {
                self.refill(src, pos, end)?;
            }
            let off = usize::try_from(pos - self.buf_start).unwrap_or(0);
            let avail = self.buf.get(off..self.buf_len).unwrap_or_default();
            let n = match sub_record_len(avail, id_size).map_err(|e| e.rebased(pos))? {
                SubRecordLen::Known(n) => n,
                SubRecordLen::NeedBytes(n) => {
                    let can_grow = pos.saturating_add(u64_of(avail.len())) < end;
                    if !can_grow {
                        let e =
                            verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: n }, pos);
                        return Err(e.into());
                    }
                    if off == 0 && avail.len() >= self.window {
                        // More of the dump follows, but the window cannot hold the sub-record's
                        // length fields: as in the walk, the window is too small, not the dump
                        // truncated.
                        return Err(IndexError::SubRecordTooLarge {
                            offset: pos,
                            window: u64_of(self.window),
                        });
                    }
                    self.refill(src, pos, end)?;
                    continue;
                }
            };
            let next = pos.saturating_add(n);
            if next > end {
                let e = verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: n }, pos);
                return Err(e.into());
            }
            pos = next;
            if pos - unit_start >= target {
                out.push(Unit {
                    segment: index,
                    start: unit_start,
                    end: pos,
                });
                unit_start = pos;
                cancel.check()?;
            }
        }
        if pos > unit_start {
            out.push(Unit {
                segment: index,
                start: unit_start,
                end: pos,
            });
        }
        Ok(())
    }
}

/// The bytes `start..end` of the dump `all`.
fn unit_bytes(all: &[u8], start: u64, end: u64) -> Result<&[u8], IndexError> {
    usize::try_from(start)
        .ok()
        .zip(usize::try_from(end).ok())
        .and_then(|(s, e)| all.get(s..e))
        .ok_or(IndexError::Store(verne_store::StoreError::OutOfRange {
            offset: start,
            len: end.saturating_sub(start),
            source_len: u64_of(all.len()),
        }))
}

/// [`Walker::split`] over the bytes of a body that starts at file offset `base`.
fn split_bytes(
    body: &[u8],
    id_size: IdSize,
    index: usize,
    base: u64,
    target: u64,
    out: &mut Vec<Unit>,
    cancel: &Cancel,
) -> Result<(), IndexError> {
    let end = base.saturating_add(u64_of(body.len()));
    let mut pos = base;
    let mut unit_start = pos;
    while pos < end {
        let at = usize::try_from(pos - base).unwrap_or(usize::MAX);
        let avail = body.get(at..).unwrap_or_default();
        let n = match sub_record_len(avail, id_size).map_err(|e| e.rebased(pos))? {
            SubRecordLen::Known(n) => n,
            // Everything up to the end of the body is in hand, so it is truncated.
            SubRecordLen::NeedBytes(n) => {
                let e = verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: n }, pos);
                return Err(e.into());
            }
        };
        let next = pos.saturating_add(n);
        if next > end {
            let e = verne_hprof::Error::new(ErrorKind::UnexpectedEof { needed: n }, pos);
            return Err(e.into());
        }
        pos = next;
        if pos - unit_start >= target {
            out.push(Unit {
                segment: index,
                start: unit_start,
                end: pos,
            });
            unit_start = pos;
            cancel.check()?;
        }
    }
    if pos > unit_start {
        out.push(Unit {
            segment: index,
            start: unit_start,
            end: pos,
        });
    }
    Ok(())
}

/// Where [`walk_slice`] reports split points: `next` is an absolute file offset, `base` the
/// offset of the slice.
struct Splits<'a> {
    base: u64,
    every: u64,
    next: &'a mut u64,
}

enum WalkError {
    Parse(verne_hprof::Error),
    Visitor(IndexError),
}

impl From<IndexError> for WalkError {
    fn from(e: IndexError) -> Self {
        Self::Visitor(e)
    }
}

#[inline]
fn id_at<const ID: usize>(b: &[u8], at: usize) -> Option<u64> {
    let x = b.get(at..)?;
    if ID == 8 {
        x.first_chunk::<8>().map(|c| u64::from_be_bytes(*c))
    } else {
        x.first_chunk::<4>()
            .map(|c| u64::from(u32::from_be_bytes(*c)))
    }
}

#[inline]
fn u4_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..)?
        .first_chunk::<4>()
        .map(|c| u32::from_be_bytes(*c))
}

/// Walks the whole sub-records of `data`. Returns `Ok(None)` when all of it was consumed, or
/// `Ok(Some(offset))` of a sub-record that runs past the end of `data`.
///
/// Instances and arrays (nearly every sub-record) are decoded here directly from their fixed
/// headers; everything else goes through the full parser. Both read the same format: the
/// parser's tests and the walker tests (`walker_matches_parser`) keep them in step.
#[inline]
#[allow(clippy::too_many_lines)]
fn walk_slice<const ID: usize, V: Visitor>(
    data: &[u8],
    splits: &mut Splits<'_>,
    v: &mut V,
) -> Result<Option<usize>, WalkError> {
    use verne_hprof::sub_tag as t;
    let id_size = if ID == 8 { IdSize::U8 } else { IdSize::U4 };
    // Split points as offsets into `data` (usize::MAX: none in this slice).
    let mut next_split =
        usize::try_from(splits.next.saturating_sub(splits.base)).unwrap_or(usize::MAX);
    let mut p = 0usize;
    loop {
        let Some(rest) = data.get(p..) else {
            return Ok(None);
        };
        let Some(&tag) = rest.first() else {
            return Ok(None);
        };
        if p >= next_split {
            let at = splits.base.saturating_add(u64_of(p));
            v.split_point(at);
            *splits.next = at.saturating_add(splits.every);
            next_split =
                usize::try_from(splits.next.saturating_sub(splits.base)).unwrap_or(usize::MAX);
        }
        match tag {
            t::INSTANCE_DUMP => {
                // tag, id, u4 serial, id class, u4 length, fields
                let hdr = 9 + 2 * ID;
                let (Some(id), Some(class), Some(n)) = (
                    id_at::<ID>(rest, 1),
                    id_at::<ID>(rest, 5 + ID),
                    u4_at(rest, 5 + 2 * ID),
                ) else {
                    return Ok(Some(p));
                };
                let Some(end) = usize::try_from(n).ok().and_then(|k| k.checked_add(hdr)) else {
                    return Ok(Some(p));
                };
                let Some(fields) = rest.get(hdr..end) else {
                    return Ok(Some(p));
                };
                v.object_at(splits.base.saturating_add(u64_of(p)), rest.get(..end));
                v.instance(id, class, fields, n)?;
                p += end;
            }
            t::OBJECT_ARRAY_DUMP => {
                // tag, id, u4 serial, u4 length, id class, elements
                let hdr = 9 + 2 * ID;
                let (Some(id), Some(n), Some(class)) = (
                    id_at::<ID>(rest, 1),
                    u4_at(rest, 5 + ID),
                    id_at::<ID>(rest, 9 + ID),
                ) else {
                    return Ok(Some(p));
                };
                let Some(end) = usize::try_from(n)
                    .ok()
                    .and_then(|k| k.checked_mul(ID)?.checked_add(hdr))
                else {
                    return Ok(Some(p));
                };
                let Some(elements) = rest.get(hdr..end) else {
                    return Ok(Some(p));
                };
                v.object_at(splits.base.saturating_add(u64_of(p)), rest.get(..end));
                v.object_array(id, class, n)?;
                v.object_array_elements(IdSlice::new(elements, id_size))?;
                p += end;
            }
            t::PRIMITIVE_ARRAY_DUMP => {
                // tag, id, u4 serial, u4 length, u1 type, data
                let hdr = 10 + ID;
                let (Some(id), Some(n), Some(&code)) =
                    (id_at::<ID>(rest, 1), u4_at(rest, 5 + ID), rest.get(9 + ID))
                else {
                    return Ok(Some(p));
                };
                let ty = match BasicType::from_u8(code) {
                    Some(ty) if ty != BasicType::Object => ty,
                    _ => {
                        let e = verne_hprof::Error::new(
                            ErrorKind::InvalidBasicType(code),
                            u64_of(p + 9 + ID),
                        );
                        return Err(WalkError::Parse(e));
                    }
                };
                let size = usize::from(ty.size(id_size));
                let Some(end) = usize::try_from(n)
                    .ok()
                    .and_then(|k| k.checked_mul(size)?.checked_add(hdr))
                else {
                    return Ok(Some(p));
                };
                if rest.len() < end {
                    return Ok(Some(p));
                }
                v.object_at(splits.base.saturating_add(u64_of(p)), rest.get(..end));
                v.primitive_array(id, ty, n)?;
                p += end;
            }
            _ => {
                let mut subs = SubRecords::new(rest, id_size);
                match subs.next() {
                    None => return Ok(None),
                    Some(Ok((_, rec))) => {
                        let len = rest.len() - subs.remaining().len();
                        if matches!(
                            rec,
                            SubRecord::Instance(_)
                                | SubRecord::ObjectArray(_)
                                | SubRecord::PrimitiveArray(_)
                                | SubRecord::PrimitiveArrayNoData { .. }
                        ) {
                            v.object_at(splits.base.saturating_add(u64_of(p)), rest.get(..len));
                        }
                        dispatch(rec, v)?;
                        p += len;
                    }
                    Some(Err(e)) => {
                        if matches!(e.kind, ErrorKind::UnexpectedEof { .. }) {
                            return Ok(Some(p));
                        }
                        return Err(WalkError::Parse(e.rebased(u64_of(p))));
                    }
                }
            }
        }
    }
}

#[inline]
fn dispatch<V: Visitor>(rec: SubRecord<'_>, v: &mut V) -> Result<(), IndexError> {
    match rec {
        SubRecord::Instance(i) => {
            let n = u32::try_from(i.field_bytes.len()).unwrap_or(u32::MAX);
            v.instance(i.object_id, i.class_id, i.field_bytes, n)
        }
        SubRecord::ObjectArray(a) => {
            let n = u32::try_from(a.elements.len()).unwrap_or(u32::MAX);
            v.object_array(a.array_id, a.array_class_id, n)?;
            v.object_array_elements(a.elements)
        }
        SubRecord::PrimitiveArray(p) => v.primitive_array(p.array_id, p.element_type, p.length),
        SubRecord::PrimitiveArrayNoData {
            array_id,
            element_type,
            length,
            ..
        } => v.primitive_array(array_id, element_type, length),
        SubRecord::ClassDump(cd) => v.class_dump(&cd),
        SubRecord::GcRoot(r) => {
            v.root(&r);
            Ok(())
        }
        SubRecord::HeapDumpInfo { .. } => Ok(()),
    }
}

/// Options for cutting heap dump bodies into units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitOptions {
    pub window: u64,
    /// Bodies longer than this are cut; shorter ones are one unit each.
    pub split_above: u64,
    /// Approximate unit length after cutting.
    pub unit_target: u64,
}

impl Default for UnitOptions {
    fn default() -> Self {
        Self {
            window: DEFAULT_WINDOW,
            split_above: DEFAULT_SPLIT_ABOVE,
            unit_target: DEFAULT_UNIT_TARGET,
        }
    }
}

/// The units of all heap dump bodies, in file order. Bodies up to `split_above` bytes are one
/// unit each; longer ones (a legacy single `HEAP_DUMP` record, say) are walked once, reading
/// sub-record headers only, and cut at sub-record boundaries.
pub fn plan_units<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    segments: &[Segment],
    opts: &UnitOptions,
) -> Result<Vec<Unit>, IndexError> {
    plan_units_in(src, id_size, segments, opts, &Cancel::new())
}

/// [`plan_units`], stopping with [`IndexError::Cancelled`] once `cancel` is set (checked per
/// segment and per unit cut).
pub(crate) fn plan_units_in<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    segments: &[Segment],
    opts: &UnitOptions,
    cancel: &Cancel,
) -> Result<Vec<Unit>, IndexError> {
    let mut out = Vec::with_capacity(segments.len());
    let mut walker = Walker::new(opts.window);
    for (index, seg) in segments.iter().enumerate() {
        cancel.check()?;
        if seg.body_len == 0 {
            continue;
        }
        if seg.body_len <= opts.split_above {
            out.push(Unit {
                segment: index,
                start: seg.body_offset,
                end: seg.body_offset.saturating_add(seg.body_len),
            });
        } else {
            walker.split(
                src,
                id_size,
                index,
                seg,
                opts.unit_target.max(1),
                &mut out,
                cancel,
            )?;
        }
    }
    Ok(out)
}

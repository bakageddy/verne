//! Finding an object's sub-record from its raw id, through the checkpoints.
//!
//! Pass 2 records the file offset of every [`CHECKPOINT`]th instance or array (raw-id order,
//! class objects not counted; the index's `obj.checkpoints`). An object is found by walking
//! sub-record headers from the checkpoint at or before it: at most `CHECKPOINT - 1` object
//! records, plus whatever GC roots or class dumps sit between them, and the headers of the
//! units' boundaries when the walk crosses one. Payloads are skipped, so the cost does not
//! depend on the objects' sizes. With a slice ([`DumpSource::as_slice`]) nothing is read or
//! copied; without one, a small window is read at the checkpoint.

use verne_hprof::{SubRecordLen, sub_record_len, sub_tag};
use verne_store::DumpSource;

use crate::error::IndexError;
use crate::view::HeapView;
use crate::walk::Unit;

/// Objects between two checkpoints: 8 bytes of index per this many objects. A power of two.
///
/// Measured on the 2.7 GB dump (46 million objects, page cache warm, mapped, 100,000 random
/// objects, load average 12 to 14 on 16 cores; `verne debug objects`): 0.8 µs per object with
/// a checkpoint every 64 objects (2.3 µs the first time the sample's pages are touched), 1.7 µs
/// every 256 and 4.7 µs every 1024; the walk of the object's unit it replaces took 70 to
/// 200 µs. 64 keeps every object well under 5 µs for 5.8 MB of index.
pub const CHECKPOINT: u64 = 64;
/// Bytes read at a time from positional sources. The records between two checkpoints are
/// usually a few kilobytes in all.
const WINDOW: u64 = 64 << 10;

/// Bytes of a positional source read ahead of the walk position (unused with a slice).
#[derive(Debug, Default)]
pub(crate) struct Window {
    buf: Vec<u8>,
    start: u64,
}

impl Window {
    /// The bytes at `pos..end`, or the part of them in the window (refilled at `pos` with
    /// `size` bytes, or `need` if more, when fewer than `need` are in it).
    pub(crate) fn at<'s, 'w, S: DumpSource + ?Sized>(
        &'w mut self,
        src: &'s S,
        pos: u64,
        need: u64,
        end: u64,
        size: u64,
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
            let len = size.max(need).min(end - pos);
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
pub(crate) fn is_object(tag: u8) -> bool {
    matches!(
        tag,
        sub_tag::INSTANCE_DUMP
            | sub_tag::OBJECT_ARRAY_DUMP
            | sub_tag::PRIMITIVE_ARRAY_DUMP
            | sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP
    )
}

/// The unit holding file offset `pos`, by index.
fn unit_at(units: &[Unit], pos: u64) -> Option<usize> {
    let i = units.partition_point(|u| u.start <= pos).checked_sub(1)?;
    units.get(i).filter(|u| pos < u.end).map(|_| i)
}

/// File offset and length of the sub-record of raw id `raw` (see
/// [`HeapView::locate_object`]), reading through `w` when the source has no slice.
pub(crate) fn locate<S: DumpSource + ?Sized>(
    view: &HeapView<'_>,
    src: &S,
    raw: u32,
    w: &mut Window,
) -> Result<Option<(u64, u64)>, IndexError> {
    locate_sparse(view, src, raw, w, 1)
}

/// [`locate`] using only every `stride`th checkpoint: what a checkpoint every
/// `stride * CHECKPOINT` objects would cost (for measurements).
pub(crate) fn locate_sparse<S: DumpSource + ?Sized>(
    view: &HeapView<'_>,
    src: &S,
    raw: u32,
    window: &mut Window,
    stride: u64,
) -> Result<Option<(u64, u64)>, IndexError> {
    let index = &view.address_index;
    if raw < index.class_count() || raw >= index.system_loader() {
        return Ok(None);
    }
    let ordinal = u64::from(raw - index.class_count());
    let mark = ordinal / CHECKPOINT / stride.max(1) * stride.max(1);
    let start = usize::try_from(mark)
        .ok()
        .and_then(|m| view.checkpoints.get(m))
        .copied()
        .ok_or(IndexError::BadIndex("object checkpoints"))?;
    let mut unit_index =
        unit_at(view.units, start).ok_or(IndexError::BadIndex("object checkpoints"))?;
    let mut unit = view
        .units
        .get(unit_index)
        .copied()
        .ok_or(IndexError::Internal("unit"))?;
    let id_size = view.layout.id_size;
    let (mut pos, mut n, mut need) = (start, mark * CHECKPOINT, 64u64);
    loop {
        if pos >= unit.end {
            // The next object is in a later unit (past a segment header, say).
            unit_index += 1;
            unit = view
                .units
                .get(unit_index)
                .copied()
                .ok_or(IndexError::DumpChanged)?;
            pos = unit.start;
            continue;
        }
        let bytes = window.at(src, pos, need, unit.end, WINDOW)?;
        let len = match sub_record_len(bytes, id_size)? {
            SubRecordLen::Known(l) => l,
            SubRecordLen::NeedBytes(l) if l > need && pos + l <= unit.end => {
                need = l;
                continue;
            }
            SubRecordLen::NeedBytes(_) => return Err(IndexError::DumpChanged),
        };
        need = 64;
        if bytes.first().copied().is_some_and(is_object) {
            if n == ordinal {
                return Ok(Some((pos, len)));
            }
            n += 1;
        }
        pos += len;
    }
}

/// Finds objects' sub-records for callers that read objects one after another (an inspector,
/// a path, a page of references), keeping its read window between calls for positional
/// sources. Every call costs the same: the checkpoints make the first object of a unit as
/// cheap as the next. One per thread (it is not `Sync`).
#[derive(Debug, Default)]
pub struct ObjectLocator {
    window: Window,
}

impl ObjectLocator {
    pub fn new() -> Self {
        Self::default()
    }

    /// File offset and length of the sub-record of raw id `raw`, as
    /// [`HeapView::locate_object`] gives them.
    pub fn locate<S: DumpSource + ?Sized>(
        &mut self,
        view: &HeapView<'_>,
        src: &S,
        raw: u32,
    ) -> Result<Option<(u64, u64)>, IndexError> {
        locate(view, src, raw, &mut self.window)
    }
}

//! Finding many objects' sub-records, for callers that read objects one after another (an
//! inspector, a path, a page of references).
//!
//! [`HeapView::locate_object`] walks the object's unit from its start, a few megabytes of
//! headers per object. An [`ObjectLocator`] remembers, while it walks, the file offset of every
//! [`CHECKPOINT`]th object of each unit, so a later object of a unit already walked that far is
//! found by walking at most that many records; and it keeps its read window between calls.

use std::collections::HashMap;

use verne_hprof::{SubRecordLen, sub_record_len, sub_tag};
use verne_store::DumpSource;

use crate::error::IndexError;
use crate::view::HeapView;

/// Objects between two remembered offsets.
pub const CHECKPOINT: u64 = 64;
/// Bytes read at a time. Records between checkpoints are usually small, so this is less than
/// the unit walk's window.
const WINDOW: u64 = 64 << 10;

/// Finds objects' sub-records, remembering offsets inside the units walked so far. One per
/// thread (it is not `Sync`); memory grows by 8 bytes per [`CHECKPOINT`] objects walked.
#[derive(Debug, Default)]
pub struct ObjectLocator {
    /// Per unit (by index): file offsets of objects `0, CHECKPOINT, 2 * CHECKPOINT, ...`.
    checkpoints: HashMap<usize, Vec<u64>>,
    buf: Vec<u8>,
    start: u64,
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
        let index = &view.address_index;
        if raw < index.class_count() || raw >= index.system_loader() {
            return Ok(None);
        }
        let mut ordinal = u64::from(raw - index.class_count());
        let mut found = None;
        for (i, (u, &count)) in view.units.iter().zip(view.unit_objects).enumerate() {
            if ordinal < u64::from(count) {
                found = Some((i, *u));
                break;
            }
            ordinal -= u64::from(count);
        }
        let Some((unit_index, unit)) = found else {
            return Ok(None);
        };
        let marks = self.checkpoints.entry(unit_index).or_default();
        // Start at the last checkpoint at or before the object.
        let k = usize::try_from(ordinal / CHECKPOINT)
            .unwrap_or(usize::MAX)
            .min(marks.len().saturating_sub(1));
        let (mut pos, mut n) = match marks.get(k) {
            Some(&p) => (p, k as u64 * CHECKPOINT),
            None => (unit.start, 0),
        };
        let id_size = view.layout.id_size;
        let mut need = 64u64;
        while pos < unit.end {
            let have_end = self.start + self.buf.len() as u64;
            if pos < self.start || pos + need.min(unit.end - pos) > have_end {
                let len = WINDOW.max(need).min(unit.end - pos);
                self.buf.resize(
                    usize::try_from(len).map_err(|_| IndexError::Internal("window"))?,
                    0,
                );
                src.read_exact_at(pos, &mut self.buf)?;
                self.start = pos;
            }
            let from =
                usize::try_from(pos - self.start).map_err(|_| IndexError::Internal("window"))?;
            let bytes = self.buf.get(from..).unwrap_or_default();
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
                if n % CHECKPOINT == 0 && (n / CHECKPOINT) as usize == marks.len() {
                    marks.push(pos);
                }
                if n == ordinal {
                    return Ok(Some((pos, len)));
                }
                n += 1;
            }
            pos += len;
        }
        Err(IndexError::DumpChanged)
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

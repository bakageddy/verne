//! One pass over the records of all objects (or of the instances of some classes), in
//! parallel over the dump's units: the kernel behind whole-heap questions about field values
//! (collections, strings, SQL over fields).
//!
//! It is pass 2's walk ([`Walker`] over the units, claimed by workers through
//! [`run_units_keep`], one state per worker merged by the caller), handing the visitor each
//! instance's or array's raw id, class and whole sub-record. With a slice (a mapped dump, or
//! one in memory) the record is lent from the dump; with positional reads it is lent from the
//! worker's read window, and only a selected record larger than the window (1 MiB by default)
//! is read into a buffer of its own. Classes are chosen by a flag per class; a record of
//! another class costs its header.

use verne_hprof::{BasicType, IdSize, IdSlice, sub_tag};
use verne_store::DumpSource;

use crate::error::IndexError;
use crate::par::run_units_keep;
use crate::view::HeapView;
use crate::walk::{DEFAULT_WINDOW, Visitor, Walker};

/// An object's record, as [`for_each_record`] hands it over.
#[derive(Debug, Clone, Copy)]
pub struct ObjectRecord<'r> {
    /// Raw id (the object id of the index).
    pub id: u32,
    /// Class index.
    pub class: u32,
    /// File offset of the sub-record.
    pub offset: u64,
    /// The whole sub-record, tag first.
    pub bytes: &'r [u8],
}

/// Options of [`for_each_record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordOptions {
    /// Workers (`0` = one per physical core). Ignored without the `parallel` feature.
    pub threads: usize,
    /// Read window per worker for positional sources.
    pub window: u64,
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self {
            threads: 0,
            window: DEFAULT_WINDOW,
        }
    }
}

/// Calls `visit(state, record)` for every instance and array whose class `classes` flags
/// (indexed by class index; `None`: every object), each exactly once, from up to
/// `opts.threads` workers; each worker's state comes from `init`. Returns the states of the
/// workers used, for the caller to merge. Objects are visited in file order within a unit and
/// units in no particular order. Class objects and the synthetic system class loader have no
/// record and are never visited.
///
/// `units` (optional, one flag per unit of `view.units`) restricts the walk to the flagged
/// units, for callers that know which units hold what they look for.
pub fn for_each_record<S, W, F>(
    view: &HeapView<'_>,
    src: &S,
    classes: Option<&[bool]>,
    units: Option<&[bool]>,
    opts: &RecordOptions,
    init: impl Fn() -> W + Sync,
    visit: F,
) -> Result<Vec<W>, IndexError>
where
    S: DumpSource + ?Sized,
    W: Send,
    F: Fn(&mut W, ObjectRecord<'_>) -> Result<(), IndexError> + Sync,
{
    let index = &view.address_index;
    // The first raw id of every unit.
    let mut first = Vec::with_capacity(view.units.len());
    let mut next = index.class_count();
    for &n in view.unit_objects {
        first.push(next);
        next = next
            .checked_add(n)
            .ok_or(IndexError::BadIndex("unit objects"))?;
    }
    if next != index.system_loader() || view.units.len() != view.unit_objects.len() {
        return Err(IndexError::BadIndex("unit objects"));
    }
    let mut prim = [u32::MAX; 9];
    for ty in BasicType::PRIMITIVES {
        if let (Some(slot), Some(c)) = (
            prim.get_mut(ty.index()),
            view.classes.primitive_array_class(ty),
        ) {
            *slot = c;
        }
    }
    let id_size = view.layout.id_size;
    let wanted = |u: usize| units.is_none_or(|f| f.get(u).copied().unwrap_or(false));
    let todo: Vec<usize> = (0..view.units.len()).filter(|&u| wanted(u)).collect();
    let states = run_units_keep(
        opts.threads,
        todo.len(),
        || (Walker::new(opts.window), Vec::new(), init()),
        |(walker, spill, state), i| {
            let u = todo.get(i).copied().ok_or(IndexError::Internal("unit"))?;
            let (Some(unit), Some(&id0), Some(&count)) =
                (view.units.get(u), first.get(u), view.unit_objects.get(u))
            else {
                return Err(IndexError::Internal("unit"));
            };
            let mut v = RecordVisitor {
                view,
                src,
                classes,
                prim,
                id_size,
                next: id0,
                end: id0 + count,
                last_class: (u64::MAX, u32::MAX),
                spill,
                state,
                visit: &visit,
                failed: None,
            };
            walker.walk(src, id_size, unit.start, unit.end, &mut v)?;
            if let Some(e) = v.failed.take() {
                return Err(e);
            }
            if v.next != v.end {
                return Err(IndexError::DumpChanged);
            }
            Ok(())
        },
        |_, ()| Ok(()),
    )?;
    Ok(states.into_iter().map(|(_, _, s)| s).collect())
}

struct RecordVisitor<'a, 'v, S: ?Sized, W, F> {
    view: &'a HeapView<'v>,
    src: &'a S,
    classes: Option<&'a [bool]>,
    /// Class index of each primitive array type, by [`BasicType::index`].
    prim: [u32; 9],
    id_size: IdSize,
    /// Raw id of the next object, and one past the unit's last.
    next: u32,
    end: u32,
    /// The last instance or array class id looked up, and its index.
    last_class: (u64, u32),
    /// A selected record larger than the read window, read whole (positional sources only).
    spill: &'a mut Vec<u8>,
    state: &'a mut W,
    visit: &'a F,
    /// The first error of the visitor (`object_at` cannot return one).
    failed: Option<IndexError>,
}

impl<S: DumpSource + ?Sized, W, F> RecordVisitor<'_, '_, S, W, F>
where
    F: Fn(&mut W, ObjectRecord<'_>) -> Result<(), IndexError>,
{
    /// The class index of the object whose record starts with `head` (at least its header).
    fn class_of(&mut self, head: &[u8]) -> Option<u32> {
        let id = self.id_size.bytes_usize();
        let id_at = |at: usize| -> Option<u64> {
            let b = head.get(at..at + id)?;
            Some(b.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
        };
        let class_id = match *head.first()? {
            // tag, id, u4 serial, id class
            sub_tag::INSTANCE_DUMP => id_at(5 + id)?,
            // tag, id, u4 serial, u4 length, id class
            sub_tag::OBJECT_ARRAY_DUMP => id_at(9 + id)?,
            // tag, id, u4 serial, u4 length, u1 type
            sub_tag::PRIMITIVE_ARRAY_DUMP | sub_tag::PRIMITIVE_ARRAY_NODATA_DUMP => {
                let ty = BasicType::from_u8(*head.get(9 + id)?)?;
                return self
                    .prim
                    .get(ty.index())
                    .copied()
                    .filter(|&c| c != u32::MAX);
            }
            _ => return None,
        };
        if self.last_class.0 != class_id {
            let c = self.view.address_index.class_index(class_id)?;
            self.last_class = (class_id, c);
        }
        Some(self.last_class.1)
    }

    fn record(&mut self, offset: u64, record: Option<&[u8]>) -> Result<(), IndexError> {
        let id = self.next;
        if id >= self.end {
            return Err(IndexError::DumpChanged);
        }
        self.next += 1;
        let mut head = [0u8; 32];
        let got_head: &[u8] = if let Some(r) = record {
            r
        } else {
            let n = usize::try_from(self.src.len().saturating_sub(offset))
                .unwrap_or(usize::MAX)
                .min(head.len());
            let h = head.get_mut(..n).unwrap_or_default();
            self.src.read_exact_at(offset, h)?;
            h
        };
        let class = self
            .class_of(got_head)
            .ok_or(IndexError::Internal("class of a record"))?;
        if self
            .classes
            .is_some_and(|f| !f.get(class as usize).copied().unwrap_or(false))
        {
            return Ok(());
        }
        let bytes = if let Some(r) = record {
            r
        } else {
            // Larger than the read window: read it whole (only selected records).
            let verne_hprof::SubRecordLen::Known(len) =
                verne_hprof::sub_record_len(got_head, self.id_size)?
            else {
                return Err(IndexError::DumpChanged);
            };
            let n = usize::try_from(len).map_err(|_| IndexError::TooManyObjects)?;
            self.spill.clear();
            self.spill.resize(n, 0);
            self.src.read_exact_at(offset, self.spill)?;
            self.spill.as_slice()
        };
        (self.visit)(
            self.state,
            ObjectRecord {
                id,
                class,
                offset,
                bytes,
            },
        )
    }
}

impl<S: DumpSource + ?Sized, W, F> Visitor for RecordVisitor<'_, '_, S, W, F>
where
    F: Fn(&mut W, ObjectRecord<'_>) -> Result<(), IndexError>,
{
    #[inline]
    fn object_at(&mut self, offset: u64, record: Option<&[u8]>) {
        if self.failed.is_none()
            && let Err(e) = self.record(offset, record)
        {
            self.failed = Some(e);
        }
    }

    fn class_dump(&mut self, _cd: &verne_hprof::ClassDump<'_>) -> Result<(), IndexError> {
        Ok(())
    }

    fn root(&mut self, _root: &verne_hprof::GcRoot) {}

    #[inline]
    fn instance(&mut self, _: u64, _: u64, _: &[u8], _: u32) -> Result<(), IndexError> {
        self.failed.take().map_or(Ok(()), Err)
    }

    #[inline]
    fn object_array(&mut self, _: u64, _: u64, _: u32) -> Result<(), IndexError> {
        self.failed.take().map_or(Ok(()), Err)
    }

    #[inline]
    fn object_array_elements(&mut self, _: IdSlice<'_>) -> Result<(), IndexError> {
        Ok(())
    }

    #[inline]
    fn primitive_array(&mut self, _: u64, _: BasicType, _: u32) -> Result<(), IndexError> {
        self.failed.take().map_or(Ok(()), Err)
    }
}

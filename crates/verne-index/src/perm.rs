//! Rank → file-order permutation, for dumps whose instances and arrays are not in ascending
//! address order (ZGC and Shenandoah dumps, for example). One extra walk over all units: each
//! object's rank is looked up in the finished bitmap.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use verne_hprof::{BasicType, ClassDump, GcRoot, IdSize, IdSlice};
use verne_store::DumpSource;

use crate::address::{AddressBitmap, Permutation};
use crate::cancel::Cancel;
use crate::error::IndexError;
use crate::par::run_units;
use crate::walk::{Unit, Visitor, Walker};

struct PermVisitor<'a> {
    bitmap: &'a AddressBitmap,
    file_index: &'a [AtomicU32],
    ranks: &'a mut [u32],
    base: u32,
    next: usize,
}

impl PermVisitor<'_> {
    #[inline]
    fn object(&mut self, addr: u64) -> Result<(), IndexError> {
        let rank = self.bitmap.rank(addr).ok_or(IndexError::DumpChanged)?;
        let file = self.base + u32::try_from(self.next).map_err(|_| IndexError::TooManyObjects)?;
        let slot = self
            .ranks
            .get_mut(self.next)
            .ok_or(IndexError::DumpChanged)?;
        *slot = rank;
        self.file_index
            .get(rank as usize)
            .ok_or(IndexError::DumpChanged)?
            .store(file, Ordering::Relaxed);
        self.next += 1;
        Ok(())
    }
}

impl Visitor for PermVisitor<'_> {
    fn class_dump(&mut self, _cd: &ClassDump<'_>) -> Result<(), IndexError> {
        Ok(())
    }
    fn root(&mut self, _root: &GcRoot) {}
    fn instance(&mut self, id: u64, _c: u64, _f: &[u8], _n: u32) -> Result<(), IndexError> {
        self.object(id)
    }
    fn object_array(&mut self, id: u64, _c: u64, _n: u32) -> Result<(), IndexError> {
        self.object(id)
    }
    fn object_array_elements(&mut self, _e: IdSlice<'_>) -> Result<(), IndexError> {
        Ok(())
    }
    fn primitive_array(&mut self, id: u64, _t: BasicType, _n: u32) -> Result<(), IndexError> {
        self.object(id)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_permutation<S: DumpSource + ?Sized>(
    src: &S,
    id_size: IdSize,
    units: &[Unit],
    unit_objects: &[u32],
    bitmap: &AddressBitmap,
    threads: usize,
    window: u64,
    cancel: &Cancel,
) -> Result<Permutation, IndexError> {
    let n = bitmap.len() as usize;
    let file_index: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(u32::MAX)).collect();
    let mut rank = vec![0u32; n];
    let mut slots = Vec::with_capacity(units.len());
    let mut rest = rank.as_mut_slice();
    let mut base = 0u32;
    for &count in unit_objects {
        let (head, tail) = rest
            .split_at_mut_checked(count as usize)
            .ok_or(IndexError::DumpChanged)?;
        rest = tail;
        slots.push(Mutex::new(Some((base, head))));
        base += count;
    }
    run_units(
        threads,
        units.len(),
        || Walker::new(window),
        |walker, i| {
            cancel.check()?;
            let u = units.get(i).ok_or(IndexError::Internal("unit"))?;
            let (base, ranks) = slots
                .get(i)
                .and_then(|m| m.lock().unwrap_or_else(PoisonError::into_inner).take())
                .ok_or(IndexError::Internal("unit slot taken"))?;
            let mut v = PermVisitor {
                bitmap,
                file_index: &file_index,
                ranks,
                base,
                next: 0,
            };
            walker.walk(src, id_size, u.start, u.end, &mut v)?;
            if v.next != v.ranks.len() {
                return Err(IndexError::DumpChanged);
            }
            Ok(())
        },
        |_, ()| Ok(()),
    )?;
    drop(slots);
    let file_index: Vec<u32> = file_index.into_iter().map(AtomicU32::into_inner).collect();
    if file_index.contains(&u32::MAX) {
        return Err(IndexError::DumpChanged);
    }
    Ok(Permutation { file_index, rank })
}

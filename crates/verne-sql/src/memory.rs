//! An in-memory index as a [`Source`]: the [`HeapIndex`] and [`Scan`] a
//! [`verne_engine::Session`] holds, shared with it (no array is copied).

use std::sync::Arc;

use verne_engine::Session;
use verne_index::{
    AddressIndex, Graph, HeapIndex, HeapView, Scan, StringTable, UnreachableClass, names,
};
use verne_store::index::Stage;
use verne_store::{Borrowed, as_bytes};

use crate::error::Error;
use crate::heap::{Facts, FullFacts, Source, Tables};

/// What holds a [`Session`] over an in-memory index, for [`crate::Sql::open_memory`]: the
/// session itself, or whatever owns it (the SQL session keeps it alive through the `Arc`).
pub trait SessionOwner: Send + Sync + 'static {
    fn session(&self) -> &Session;

    /// Where the dump is, for `summary.dump_path` (empty when `None`).
    fn dump_path(&self) -> Option<&str> {
        None
    }
}

impl SessionOwner for Session {
    fn session(&self) -> &Session {
        self
    }
}

/// The owner, as a [`Source`].
pub(crate) struct Memory(pub(crate) Arc<dyn SessionOwner>);

impl Memory {
    fn parts(&self) -> Result<(&HeapIndex, &Scan), Error> {
        self.0.session().memory_index().ok_or(Error::NotInMemory)
    }
}

/// One array of the in-memory index, as bytes that keep the owner alive.
struct Array {
    owner: Arc<Memory>,
    name: &'static str,
}

impl AsRef<[u8]> for Array {
    fn as_ref(&self) -> &[u8] {
        self.owner
            .parts()
            .ok()
            .and_then(|(i, _)| array(i, self.name))
            .unwrap_or_default()
    }
}

fn low<'a>(g: &'a Graph<'static>) -> &'a [u32] {
    g.offsets.view().parts().0
}

fn base<'a>(g: &'a Graph<'static>) -> &'a [u64] {
    g.offsets.view().parts().1
}

/// The array the stored index keeps in file `name`, from the in-memory index.
fn array<'a>(i: &'a HeapIndex, name: &str) -> Option<&'a [u8]> {
    Some(match name {
        names::OUT_LOW => as_bytes(low(&i.outbound)),
        names::OUT_BASE => as_bytes(base(&i.outbound)),
        names::OUT_TARGETS => as_bytes(&i.outbound.targets[..]),
        names::SHALLOW => as_bytes(&i.shallow[..]),
        names::HIST => as_bytes(i.histogram.as_slice().as_flattened()),
        names::IDOM => as_bytes(&i.idom[..]),
        names::RETAINED => as_bytes(&i.retained[..]),
        names::SUBTREE => as_bytes(&i.subtree[..]),
        names::DOM_POS => as_bytes(&i.dom_pos[..]),
        names::DOM_ORDER => as_bytes(&i.dom_order[..]),
        names::IN_LOW => as_bytes(low(&i.inbound)),
        names::IN_BASE => as_bytes(base(&i.inbound)),
        names::IN_SOURCES => as_bytes(&i.inbound.targets[..]),
        names::HIST_REACHABLE => as_bytes(i.reachable_histogram.as_flattened()),
        names::CLASS_RETAINED => as_bytes(&i.class_retained[..]),
        _ => return None,
    })
}

impl Source for Memory {
    fn column(self: Arc<Self>, name: &'static str) -> Result<bytes::Bytes, Error> {
        let (i, _) = self.parts()?;
        if array(i, name).is_none() {
            return Err(Error::BadIndex(name));
        }
        Ok(bytes::Bytes::from_owner(Array { owner: self, name }))
    }

    fn stage(&self) -> Stage {
        // An in-memory index always has both stages.
        Stage::Full
    }

    fn facts(&self) -> Result<Facts, Error> {
        let (i, scan) = self.parts()?;
        Ok(Facts {
            dump_path: self.0.dump_path().unwrap_or_default().to_owned(),
            objects: u64::from(i.objects),
            classes: i.classes.len() as u64,
            refs: i.outbound.edge_count(),
            roots: (i.roots.entries.len() + i.roots.thread_locals.len()) as u64,
            // As the stored index's `meta.json` records it.
            id_size: u32::try_from(scan.header.id_size.bytes()).unwrap_or(8),
            timestamp_ms: scan.header.timestamp_ms,
            full: Some(FullFacts {
                reachable_objects: u64::from(i.reachable),
                reachable_bytes: i.reachable_bytes,
                unreachable_objects: i.unreachable_objects,
                unreachable_bytes: i.unreachable_bytes,
            }),
        })
    }

    fn tables(&self) -> Result<Tables<'_>, Error> {
        let (i, scan) = self.parts()?;
        Ok(Tables {
            classes: &i.classes,
            roots: &i.roots,
            shallow_overflow: &i.shallow_overflow,
            load_classes: &scan.classes,
            frames: &scan.frames,
            traces: &scan.traces,
            threads: &scan.threads,
        })
    }

    fn unreachable(&self) -> Result<&[UnreachableClass], Error> {
        Ok(&self.parts()?.0.unreachable)
    }

    fn address_index(&self) -> Result<AddressIndex<Borrowed<'_>>, Error> {
        Ok(self.parts()?.0.address_index.view())
    }

    fn strings(&self) -> Result<StringTable<Borrowed<'_>>, Error> {
        Ok(self.parts()?.1.strings.view())
    }

    fn view(&self) -> Result<HeapView<'_>, Error> {
        let (i, scan) = self.parts()?;
        Ok(i.view(&scan.strings)?)
    }

    fn label(&self) -> String {
        "in memory".to_owned()
    }
}

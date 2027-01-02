//! The stored index as a [`Source`]: arrays from its mappings, facts from `meta.json`.

use std::sync::Arc;

use verne_index::disk::StoredIndex;
use verne_index::{AddressIndex, HeapView, StringTable, UnreachableClass};
use verne_store::Borrowed;
use verne_store::index::Stage;

use crate::error::Error;
use crate::heap::{Facts, FullFacts, Source, Tables};

impl Source for StoredIndex {
    fn column(self: Arc<Self>, name: &'static str) -> Result<bytes::Bytes, Error> {
        let shared = self.files().shared_array(name).map_err(Error::store)?;
        Ok(bytes::Bytes::from_owner(shared))
    }

    fn stage(&self) -> Stage {
        StoredIndex::stage(self)
    }

    fn facts(&self) -> Result<Facts, Error> {
        let m = self.meta();
        Ok(Facts {
            dump_path: self.files().meta().dump.path.clone(),
            objects: m.graph.objects,
            classes: m.graph.classes,
            refs: m.graph.outbound_edges,
            roots: m.graph.gc_roots + m.graph.thread_local_roots,
            id_size: m.dump.id_size,
            timestamp_ms: m.dump.timestamp_ms,
            full: m.full.as_ref().map(|f| FullFacts {
                reachable_objects: f.reachable_objects,
                reachable_bytes: f.reachable_bytes,
                unreachable_objects: f.unreachable_objects,
                unreachable_bytes: f.unreachable_bytes,
            }),
        })
    }

    fn tables(&self) -> Result<Tables<'_>, Error> {
        let t = StoredIndex::tables(self)?;
        Ok(Tables {
            classes: &t.classes,
            roots: &t.roots,
            shallow_overflow: &t.shallow_overflow,
            load_classes: &t.load_classes,
            frames: &t.frames,
            traces: &t.traces,
            threads: &t.threads,
        })
    }

    fn unreachable(&self) -> Result<&[UnreachableClass], Error> {
        Ok(self.full_tables()?.map_or(&[][..], |f| &f.unreachable[..]))
    }

    fn address_index(&self) -> Result<AddressIndex<Borrowed<'_>>, Error> {
        Ok(StoredIndex::address_index(self)?)
    }

    fn strings(&self) -> Result<StringTable<Borrowed<'_>>, Error> {
        Ok(StoredIndex::strings(self)?)
    }

    fn view(&self) -> Result<HeapView<'_>, Error> {
        Ok(StoredIndex::view(self)?)
    }

    fn label(&self) -> String {
        self.dir().display().to_string()
    }
}

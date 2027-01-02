//! The one module that holds the index: [`Heap`], an engine [`Session`] with the facts the
//! overview shows about how it was opened. Views ask their questions through
//! [`Heap::with`], which hands them the engine's borrowed views of one query; nothing here
//! copies an index array.
//!
//! A `Heap` is one stage of one index: when the full stage arrives, the main view swaps in a
//! new `Heap` (a new session over the same folder and the same dump) and rebuilds what shows
//! full-stage data. Views still holding the old one keep working on the graph stage.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use verne_engine::{Query, QueryError, Session};
use verne_hprof::GcRootKind;
use verne_index::verne_graph::VIRTUAL_ROOT;
use verne_store::Fingerprint;

/// A node of the dominator tree: an object id, or [`DOM_ROOT`].
pub(crate) type DomNode = u32;
/// The virtual root (never shown): its children are the objects dominated only by it.
pub(crate) const DOM_ROOT: DomNode = VIRTUAL_ROOT;

/// What the index's stages cost, from its metadata: `(step, seconds)` in pipeline order.
pub(crate) type StageTimes = Vec<(String, f64)>;

/// How the dump and its index were opened, for the overview.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RunInfo {
    pub path: PathBuf,
    pub file_bytes: u64,
    /// Not sent to a remote client (it cannot be rebuilt from its text): the client gets
    /// `None` and [`crate::remote::dump::DumpInfo::fingerprint`] has its text.
    #[serde(skip)]
    pub fingerprint: Option<Fingerprint>,
    /// The index folder; `None` for an index built in memory.
    pub index_dir: Option<PathBuf>,
    /// Bytes of the index folder's files (apparent sizes).
    pub index_bytes: Option<u64>,
    /// Whether this run built the graph stage (false when it was there already).
    pub built_graph: bool,
    /// Whether this run built the full stage.
    pub built_full: bool,
    /// The graph stage's steps as the index recorded them when it was built.
    pub graph_times: StageTimes,
    pub full_times: StageTimes,
    /// Seconds from asking to open the dump to this stage being open.
    pub open_seconds: f64,
}

/// An opened index with its dump.
pub(crate) struct Heap {
    pub session: Arc<Session>,
    pub run: RunInfo,
    /// Per class index, its rank by name (ties by index): computed once, when a name column
    /// is first sorted.
    ranks: OnceLock<Box<[u32]>>,
}

/// What a SQL session over the in-memory index keeps alive.
#[cfg(feature = "sql")]
impl verne_sql::SessionOwner for Heap {
    fn session(&self) -> &Session {
        &self.session
    }

    fn dump_path(&self) -> Option<&str> {
        self.run.path.to_str().filter(|p| !p.is_empty())
    }
}

impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heap")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// Counts for the overview. The full stage's are `None` without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counts {
    pub objects: u64,
    pub classes: u64,
    pub outbound_edges: u64,
    pub gc_roots: u64,
    pub threads: u64,
    /// Shallow bytes of every object.
    pub total_bytes: u64,
    pub inbound_edges: Option<u64>,
    pub reachable_objects: Option<u64>,
    pub reachable_bytes: Option<u64>,
    pub unreachable_objects: Option<u64>,
    pub unreachable_bytes: Option<u64>,
}

impl Heap {
    pub(crate) fn new(session: Session, run: RunInfo) -> Self {
        Self {
            session: Arc::new(session),
            run,
            ranks: OnceLock::new(),
        }
    }

    /// Per class index, its rank when the classes are ordered by name (ties by index): what
    /// a name column sorts objects by (their class's rank, then their address), one compare
    /// of integers per pair instead of one of strings. A class count of entries.
    pub(crate) fn class_ranks(&self) -> &[u32] {
        self.ranks.get_or_init(|| {
            let Ok(v) = self.session.index() else {
                return Box::default();
            };
            let n = u32::try_from(v.classes.len()).unwrap_or(u32::MAX);
            let name = |c: u32| v.classes.get(c).map_or("", |c| c.name.as_str());
            let mut order: Vec<u32> = (0..n).collect();
            order.sort_unstable_by(|&a, &b| name(a).cmp(name(b)).then(a.cmp(&b)));
            let mut ranks = vec![0u32; order.len()].into_boxed_slice();
            for (rank, &c) in (0u32..).zip(&order) {
                if let Some(r) = ranks.get_mut(c as usize) {
                    *r = rank;
                }
            }
            ranks
        })
    }

    /// The name column's key of object `id`: its class's rank by name, then its address.
    pub(crate) fn name_key(v: &verne_index::HeapView<'_>, ranks: &[u32], id: u32) -> (u32, u64) {
        let rank = v
            .class_of(id)
            .and_then(|c| ranks.get(c as usize).copied())
            .unwrap_or(u32::MAX);
        (rank, v.address_of(id).unwrap_or(0))
    }

    /// Whether dominators, retained sizes and inbound references are there.
    pub(crate) fn has_full(&self) -> bool {
        self.session.has_full()
    }

    /// Runs `f` over the views of one query (microseconds to build; see [`Session::with`]).
    pub(crate) fn with<R>(&self, f: impl FnOnce(&Query<'_, '_>) -> R) -> Result<R, QueryError> {
        self.session.with(f)
    }

    /// The overview's counts: one pass over the classes and the root records.
    pub(crate) fn counts(&self) -> Counts {
        let Ok(v) = self.session.index() else {
            return Counts::default();
        };
        let h = &v.histogram;
        let classes = u32::try_from(v.classes.len()).unwrap_or(u32::MAX);
        let total_bytes = (0..classes).map(|c| h.shallow_bytes(c)).sum();
        // One id per thread root record (hundreds), to count the distinct ones.
        let mut threads: Vec<u32> = v
            .roots
            .entries
            .iter()
            .filter(|r| r.kind == GcRootKind::ThreadObject)
            .map(|r| r.object)
            .collect();
        threads.sort_unstable();
        threads.dedup();
        let full = v.full.as_ref();
        Counts {
            objects: u64::from(v.objects),
            classes: u64::from(classes),
            outbound_edges: v.outbound.num_edges(),
            gc_roots: v.roots.entries.len() as u64,
            threads: threads.len() as u64,
            total_bytes,
            inbound_edges: full.map(|f| f.inbound.num_edges()),
            reachable_objects: full.map(|f| u64::from(f.reachable)),
            reachable_bytes: full.map(|f| f.reachable_bytes),
            unreachable_objects: full.map(|f| f.unreachable_objects),
            unreachable_bytes: full.map(|f| f.unreachable_bytes),
        }
    }

    /// Shallow bytes of every reachable object (the full stage), else of every object.
    pub(crate) fn reachable_bytes(&self) -> u64 {
        let c = self.counts();
        c.reachable_bytes.unwrap_or(c.total_bytes)
    }

    // ---- single values, for the self-check and the panel's summary ----

    pub(crate) fn shallow(&self, id: u32) -> u64 {
        self.session
            .index()
            .ok()
            .and_then(|v| v.shallow_of(id))
            .unwrap_or(0)
    }

    /// Retained bytes (0 without the full stage); the virtual root retains everything
    /// reachable.
    pub(crate) fn retained(&self, node: DomNode) -> u64 {
        let Ok(v) = self.session.index() else {
            return 0;
        };
        let Some(f) = v.full.as_ref() else { return 0 };
        if node == DOM_ROOT {
            return f.reachable_bytes;
        }
        f.retained.get(node as usize).copied().unwrap_or(0)
    }

    pub(crate) fn class_of(&self, id: u32) -> Option<u32> {
        self.session.index().ok()?.class_of(id)
    }

    /// Objects of `class` as the histogram counts them: reachable ones with the full stage,
    /// all otherwise (as `verne histogram` does).
    pub(crate) fn instances(&self, class: u32) -> u64 {
        let Ok(v) = self.session.index() else {
            return 0;
        };
        match v.full.as_ref() {
            Some(f) => f
                .reachable_histogram
                .get(class as usize)
                .map_or(0, |h| h[0]),
            None => v.histogram.instances(class),
        }
    }

    pub(crate) fn class_name(&self, class: u32) -> String {
        self.session
            .index()
            .ok()
            .and_then(|v| v.classes.get(class).map(|c| c.name.clone()))
            .unwrap_or_else(|| "?".into())
    }
}

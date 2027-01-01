//! GC roots: which objects the virtual root points at, and which roots become edges from a
//! thread object instead.
//!
//! Rules (MAT `Pass1Parser.readGC*` and `HprofParserHandlerImpl.addGCRoot` / `map2ids`):
//!
//! - `ROOT_THREAD_OBJECT` records map a thread serial to the thread object's address. The map
//!   is built in file order and a later record for the same serial replaces an earlier one.
//! - Java-frame, JNI-local, native-stack and thread-block roots whose thread serial is already
//!   in that map (from an earlier record in file order) are not roots: they become outbound
//!   references of that thread object, one per distinct object. If that thread object is not in
//!   the dump they are lost, as in MAT (counted in [`Roots::lost_thread_locals`]).
//! - The same kinds with an unknown thread serial, and every other kind, are roots. Android
//!   kinds (which MAT does not parse) are treated as plain roots.
//! - Roots whose object is not in the dump are dropped ([`Roots::missing_objects`]).
//! - If the dump has no sticky-class roots at all, every non-array class loaded by the
//!   bootstrap loader becomes one (`HprofParserHandlerImpl.fillIn`).

use verne_hprof::GcRootKind;

use crate::address::AddressIndex;
use crate::classes::ClassTable;
use crate::pass1::{IdMap, IdSet, RawRoot};

/// A root the virtual root points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcRootEntry {
    /// Raw id of the object.
    pub object: u32,
    pub kind: GcRootKind,
    pub thread_serial: Option<u32>,
    pub frame: Option<u32>,
}

/// A root record that became an edge from its thread object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadLocal {
    /// Raw id of the thread object.
    pub thread: u32,
    pub object: u32,
    pub kind: GcRootKind,
    pub thread_serial: u32,
    pub frame: Option<u32>,
}

/// Resolved GC roots.
#[derive(Debug, Clone, Default)]
pub struct Roots {
    /// Virtual-root targets, in file order (an object can appear more than once, with
    /// different kinds).
    pub entries: Vec<GcRootEntry>,
    /// Thread-scoped root records attributed to their thread, in file order.
    pub thread_locals: Vec<ThreadLocal>,
    /// Thread objects (raw ids, ascending) that get extra edges ...
    pub(crate) thread_ids: Vec<u32>,
    /// ... and their distinct local objects, first-seen order: `local_starts[i]..[i + 1]`.
    pub(crate) local_starts: Vec<u32>,
    pub(crate) local_objects: Vec<u32>,
    /// Root records whose object is not in the dump.
    pub missing_objects: u64,
    /// Thread-scoped records whose thread object is not in the dump (lost, as in MAT).
    pub lost_thread_locals: u64,
    /// Sticky-class roots added because the dump had none.
    pub synthesized_sticky_classes: u64,
}

const fn thread_scoped(kind: GcRootKind) -> bool {
    matches!(
        kind,
        GcRootKind::JavaFrame
            | GcRootKind::JniLocal
            | GcRootKind::NativeStack
            | GcRootKind::ThreadBlock
    )
}

impl Roots {
    /// Resolves the raw roots of pass 1 against the address index.
    pub fn resolve(raw: &[RawRoot], index: &AddressIndex, classes: &ClassTable) -> Self {
        let mut out = Self::default();
        let mut thread_of_serial: IdMap<u64> = IdMap::default();
        let mut sticky = false;
        for r in raw {
            sticky |= r.kind == GcRootKind::StickyClass;
            if r.kind == GcRootKind::ThreadObject
                && let Some(s) = r.thread_serial
            {
                thread_of_serial.insert(u64::from(s), r.object_id);
            }
            let owner = if thread_scoped(r.kind) {
                r.thread_serial
                    .and_then(|s| thread_of_serial.get(&u64::from(s)).map(|&t| (s, t)))
            } else {
                None
            };
            if let Some((serial, thread_addr)) = owner {
                let Some(thread) = index.raw_id(thread_addr) else {
                    out.lost_thread_locals += 1;
                    continue;
                };
                let Some(object) = index.raw_id(r.object_id) else {
                    out.missing_objects += 1;
                    continue;
                };
                out.thread_locals.push(ThreadLocal {
                    thread,
                    object,
                    kind: r.kind,
                    thread_serial: serial,
                    frame: r.frame,
                });
            } else if let Some(object) = index.raw_id(r.object_id) {
                out.entries.push(GcRootEntry {
                    object,
                    kind: r.kind,
                    thread_serial: r.thread_serial,
                    frame: r.frame,
                });
            } else {
                out.missing_objects += 1;
            }
        }
        if !sticky {
            let system = index.system_loader();
            let rooted: IdSet = out.entries.iter().map(|r| u64::from(r.object)).collect();
            for (i, c) in classes.classes.iter().enumerate() {
                let Ok(i) = u32::try_from(i) else { break };
                let boot = c.loader_address == 0
                    || index.raw_id(c.loader_address).is_none_or(|l| l == system);
                if boot && !c.is_array && !rooted.contains(&u64::from(i)) {
                    out.entries.push(GcRootEntry {
                        object: i,
                        kind: GcRootKind::StickyClass,
                        thread_serial: None,
                        frame: None,
                    });
                    out.synthesized_sticky_classes += 1;
                }
            }
        }
        // Distinct locals per thread, first-seen order, threads ascending.
        let mut order: Vec<usize> = (0..out.thread_locals.len()).collect();
        order.sort_by_key(|&i| out.thread_locals.get(i).map_or(0, |t| t.thread));
        let mut seen = IdSet::default();
        let mut current = None;
        for i in order {
            let Some(t) = out.thread_locals.get(i) else {
                continue;
            };
            if current != Some(t.thread) {
                current = Some(t.thread);
                seen.clear();
                out.thread_ids.push(t.thread);
                out.local_starts
                    .push(u32::try_from(out.local_objects.len()).unwrap_or(u32::MAX));
            }
            if seen.insert(u64::from(t.object)) {
                out.local_objects.push(t.object);
            }
        }
        out.local_starts
            .push(u32::try_from(out.local_objects.len()).unwrap_or(u32::MAX));
        out
    }

    /// The objects of the GC roots, in root order: what the kernels take as roots.
    pub fn object_ids(&self) -> Vec<u32> {
        // One u32 per root record (thousands, not millions): the kernels take a plain slice.
        self.entries.iter().map(|r| r.object).collect()
    }

    /// Distinct objects the thread-scoped roots of thread object `thread` hold.
    pub fn locals_of(&self, thread: u32) -> &[u32] {
        let Ok(i) = self.thread_ids.binary_search(&thread) else {
            return &[];
        };
        self.locals_at(i)
    }

    pub(crate) fn locals_at(&self, i: usize) -> &[u32] {
        let s = self.local_starts.get(i).copied().unwrap_or(0) as usize;
        let e = self.local_starts.get(i + 1).copied().unwrap_or(0) as usize;
        self.local_objects.get(s..e).unwrap_or_default()
    }
}

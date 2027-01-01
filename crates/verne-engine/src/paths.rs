//! What keeps an object alive: shortest paths from GC roots through inbound references.
//!
//! Eclipse MAT's "Path To GC Roots" leaves out, by default, references that do not keep an
//! object alive: the `referent` of weak, soft and phantom references, and the queue of objects
//! awaiting finalization. [`MatExcludes`] is that list (the fields `referent` of
//! `java.lang.ref.WeakReference`, `SoftReference` and `PhantomReference` and their subclasses,
//! and `unfinalized` of `java.lang.ref.Finalizer`; MAT's fifth entry,
//! `java.lang.Runtime:<Unfinalized>`, names a pseudo-field of IBM dumps and never matches an
//! HPROF dump). A [`PathFilter`] is consulted for each step of the search; the index's inbound
//! lists do not say which field makes an edge, so the filter decodes the referrer when its
//! class has excluded fields.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use serde::Serialize;
use verne_graph::{Csr, NONE};

use crate::inspect::{ObjectBrief, brief, thread_name};
use crate::objects::{Body, Objects, QueryError};
use crate::refs::{Via, for_each_outgoing};
use crate::report::{Frame, PathStatus};

/// Which references a path to a GC root may use.
pub trait PathFilter {
    /// Whether reference `via` of object `from` may be on a path.
    fn allows_via(&self, from: u32, via: &Via<'_>) -> bool;
    /// Whether some reference from `from` to `to` may be on a path.
    fn allows(&self, from: u32, to: u32) -> bool;
}

/// Every reference counts.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllReferences;

impl PathFilter for AllReferences {
    fn allows_via(&self, _: u32, _: &Via<'_>) -> bool {
        true
    }
    fn allows(&self, _: u32, _: u32) -> bool {
        true
    }
}

const REFERENT: u8 = 1;
const UNFINALIZED: u8 = 2;

/// Eclipse MAT's default excludes for paths to GC roots (see the module documentation).
pub struct MatExcludes<'v, 'a> {
    objects: Objects<'v, 'a>,
    /// Per class: which excluded fields its instances (or, for `UNFINALIZED`, the class object
    /// itself) have.
    mask: Vec<u8>,
    /// The first error reading a referrer (the search then treats the edge as allowed).
    error: RefCell<Option<QueryError>>,
}

impl std::fmt::Debug for MatExcludes<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatExcludes").finish_non_exhaustive()
    }
}

impl<'v, 'a> MatExcludes<'v, 'a> {
    pub fn new(objects: Objects<'v, 'a>) -> Self {
        let classes = objects.view.classes;
        let find = |n: &str| classes.by_name(n).collect::<Vec<u32>>();
        let weak: Vec<u32> = [
            "java.lang.ref.WeakReference",
            "java.lang.ref.SoftReference",
            "java.lang.ref.PhantomReference",
        ]
        .iter()
        .flat_map(|n| find(n))
        .collect();
        let finalizer = find("java.lang.ref.Finalizer");
        // One byte per class (tens of thousands), not per object.
        let mask = (0..u32::try_from(classes.len()).unwrap_or(u32::MAX))
            .map(|c| {
                let mut m = 0u8;
                if weak.iter().any(|&w| objects.is_subclass(c, w)) {
                    m |= REFERENT;
                }
                if finalizer.iter().any(|&f| objects.is_subclass(c, f)) {
                    m |= UNFINALIZED;
                }
                m
            })
            .collect();
        Self {
            objects,
            mask,
            error: RefCell::new(None),
        }
    }

    /// The first error met while reading referrers, if any.
    pub fn take_error(&self) -> Option<QueryError> {
        self.error.borrow_mut().take()
    }

    /// The excluded fields that apply to references of `from`.
    fn mask_of(&self, from: u32) -> u8 {
        let view = self.objects.view;
        if from < view.address_index.class_count() {
            // A class object: its own static fields.
            return self.mask.get(from as usize).copied().unwrap_or(0) & UNFINALIZED;
        }
        view.class_of(from)
            .and_then(|c| self.mask.get(c as usize).copied())
            .unwrap_or(0)
    }
}

fn excluded(mask: u8, via: &Via<'_>) -> bool {
    match via {
        Via::Field { name, .. } => {
            (mask & REFERENT != 0 && name.0 == b"referent")
                || (mask & UNFINALIZED != 0 && name.0 == b"unfinalized")
        }
        Via::Static { name } => mask & UNFINALIZED != 0 && name.0 == b"unfinalized",
        _ => false,
    }
}

impl PathFilter for MatExcludes<'_, '_> {
    fn allows_via(&self, from: u32, via: &Via<'_>) -> bool {
        !excluded(self.mask_of(from), via)
    }

    fn allows(&self, from: u32, to: u32) -> bool {
        let mask = self.mask_of(from);
        if mask == 0 {
            return true;
        }
        let mut allowed = false;
        let r = for_each_outgoing(&self.objects, from, |via, t| {
            if t == to && !excluded(mask, &via) {
                allowed = true;
            }
            !allowed
        });
        if let Err(e) = r {
            self.error.borrow_mut().get_or_insert(e);
            return true;
        }
        allowed
    }
}

/// GC root objects, sorted for membership tests.
pub(crate) struct RootSet(Vec<u32>);

impl RootSet {
    pub(crate) fn new(roots: &[verne_index::GcRootEntry]) -> Self {
        // Copy: one id per root record (thousands), sorted.
        let mut v: Vec<u32> = roots.iter().map(|r| r.object).collect();
        v.sort_unstable();
        v.dedup();
        Self(v)
    }

    pub(crate) fn contains(&self, id: u32) -> bool {
        self.0.binary_search(&id).is_ok()
    }
}

/// A shortest path from a GC root to `target` through `inbound`, root first, visiting at most
/// `limit` objects; steps `filter` rejects are not taken.
pub(crate) fn shortest(
    inbound: Csr<'_>,
    roots: &RootSet,
    filter: &dyn PathFilter,
    target: u32,
    limit: usize,
) -> (PathStatus, Vec<u32>) {
    if target as usize >= inbound.num_nodes() {
        return (PathStatus::NotFound, Vec::new());
    }
    if roots.contains(target) {
        return (PathStatus::Found, vec![target]);
    }
    // Node -> the next node towards `target`.
    let mut next: HashMap<u32, u32> = HashMap::new();
    next.insert(target, NONE);
    let mut queue = VecDeque::from([target]);
    while let Some(v) = queue.pop_front() {
        for &u in inbound.targets_of(v) {
            if next.contains_key(&u) || !filter.allows(u, v) {
                continue;
            }
            next.insert(u, v);
            if roots.contains(u) {
                let mut path = vec![u];
                let mut x = v;
                while x != NONE {
                    path.push(x);
                    x = next.get(&x).copied().unwrap_or(NONE);
                }
                return (PathStatus::Found, path);
            }
            if next.len() >= limit {
                return (PathStatus::SearchLimit, Vec::new());
            }
            queue.push_back(u);
        }
    }
    (PathStatus::NotFound, Vec::new())
}

/// Path search settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathOptions {
    /// Objects the search may visit.
    pub search_limit: usize,
    /// For the merged tree: GC roots (paths) collected.
    pub max_paths: usize,
    /// Characters of strings shown on the path.
    pub string_chars: usize,
}

impl Default for PathOptions {
    fn default() -> Self {
        Self {
            search_limit: 1 << 22,
            max_paths: 100,
            string_chars: 80,
        }
    }
}

/// How a thread at the start of a path holds the next object.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PathThread<'s> {
    pub thread: u32,
    pub name: Option<String>,
    pub root_kind: Option<&'static str>,
    /// The frame whose local variable holds it, when the root record names one.
    pub frame: Option<Frame<'s>>,
}

/// One object on a path.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PathStep<'v> {
    pub object: ObjectBrief<'v>,
    /// How it refers to the next object on the path (`None` for the last one).
    pub via: Option<Via<'v>>,
}

/// A shortest path from a GC root.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GcRootPath<'v, 's> {
    pub status: PathStatus,
    /// Whether weak, soft and phantom referents were left out (MAT's default).
    pub excludes_weak_references: bool,
    /// Kinds of the GC root records of the first object.
    pub root_kinds: Vec<&'static str>,
    /// The GC root first, the object last.
    pub steps: Vec<PathStep<'v>>,
    /// When the path starts at a thread.
    pub thread: Option<PathThread<'s>>,
}

/// Resolves a thread's frame number into a frame (from the dump's stack metadata).
pub type FrameLookup<'f, 's> = &'f dyn Fn(u32, u32) -> Option<Frame<'s>>;

fn root_kinds(objects: &Objects<'_, '_>, id: u32) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for r in objects.view.roots.entries.iter().filter(|r| r.object == id) {
        if !kinds.contains(&r.kind.name()) {
            kinds.push(r.kind.name());
        }
    }
    kinds
}

/// The first reference from `from` to `to` that `filter` allows.
fn via_to<'v>(
    objects: &Objects<'v, '_>,
    filter: &dyn PathFilter,
    from: u32,
    to: u32,
) -> Result<Option<Via<'v>>, QueryError> {
    let view = objects.view;
    // An object array: compare the elements with the target's address instead of resolving
    // each (a large array has millions). Element references are never excluded.
    if to != view.class_of(from).unwrap_or(u32::MAX)
        && crate::inspect::kind_of(objects, from) == crate::ObjectKind::Array
        && let Some(address) = view.address_of(to)
    {
        let mut buf = Vec::new();
        if let Body::ObjectArray { .. } = objects.read(from, 0, &mut buf)?.body {
            let mut index = None;
            objects.for_each_element(from, 0, |i, a| {
                if a == address {
                    index = Some(i);
                }
                index.is_none()
            })?;
            return Ok(index.map(|index| Via::Element { index }));
        }
    }
    let mut found = None;
    for_each_outgoing(objects, from, |via, t| {
        if t == to && filter.allows_via(from, &via) {
            found = Some(via);
        }
        found.is_none()
    })?;
    Ok(found)
}

fn path_thread<'s>(
    objects: &Objects<'_, '_>,
    frames: FrameLookup<'_, 's>,
    thread: u32,
    via: Option<&Via<'_>>,
) -> Result<Option<PathThread<'s>>, QueryError> {
    if crate::inspect::kind_of(objects, thread) != crate::ObjectKind::Thread {
        return Ok(None);
    }
    let (root_kind, frame) = match via {
        Some(Via::ThreadRoot { root_kind, frame }) => (Some(*root_kind), *frame),
        _ => (None, None),
    };
    Ok(Some(PathThread {
        thread,
        name: thread_name(objects, thread)?,
        root_kind,
        frame: frame.and_then(|d| frames(thread, d)),
    }))
}

/// What keeps `target` alive: a shortest path from a GC root (needs the full stage), with
/// each step's field and, if it starts at a thread, the thread and frame.
pub fn path_to_root<'v, 's>(
    objects: &Objects<'v, '_>,
    filter: &dyn PathFilter,
    excludes_weak_references: bool,
    frames: FrameLookup<'_, 's>,
    target: u32,
    opts: &PathOptions,
) -> Result<GcRootPath<'v, 's>, QueryError> {
    let view = objects.view;
    let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    if target >= view.objects {
        return Err(QueryError::NoObject(target));
    }
    let roots = RootSet::new(&view.roots.entries);
    let (status, ids) = shortest(full.inbound, &roots, filter, target, opts.search_limit);
    let mut steps = Vec::with_capacity(ids.len());
    for (i, &id) in ids.iter().enumerate() {
        let via = match ids.get(i + 1) {
            Some(&next) => via_to(objects, filter, id, next)?,
            None => None,
        };
        steps.push(PathStep {
            object: brief(objects, id, opts.string_chars)?,
            via,
        });
    }
    let thread = match steps.first() {
        Some(s) if steps.len() > 1 => path_thread(objects, frames, s.object.id, s.via.as_ref())?,
        _ => None,
    };
    Ok(GcRootPath {
        status,
        excludes_weak_references,
        root_kinds: ids
            .first()
            .map_or_else(Vec::new, |&r| root_kinds(objects, r)),
        steps,
        thread,
    })
}

/// A node waiting to be listed: (object, (parent object, parent row), depth).
type Pending = (u32, Option<(u32, u64)>, u64);

/// A node of the merged tree of shortest paths: an object on the way from the target to GC
/// roots. Nodes are listed in preorder (a node, then the subtrees of its referrers).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PathNode<'v, 's> {
    /// Position of the node it refers to (its parent, one step closer to the target); `None`
    /// for the target, the first node.
    pub parent: Option<u64>,
    /// Steps from the target.
    pub depth: u64,
    pub object: ObjectBrief<'v>,
    /// How it refers to its parent (`None` for the target).
    pub via: Option<Via<'v>>,
    /// Kinds of its GC root records (non-empty exactly for the ends of paths).
    pub root_kinds: Vec<&'static str>,
    /// For a thread at the end of a path, how it holds the next object.
    pub thread: Option<PathThread<'s>>,
}

/// The merged shortest paths from GC roots.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergedPaths<'v, 's> {
    /// `found` when at least one path was found; `search_limit` when the search stopped at
    /// [`PathOptions::search_limit`] before finding one.
    pub status: PathStatus,
    pub excludes_weak_references: bool,
    /// Paths found (GC roots reached), at most [`PathOptions::max_paths`].
    pub paths: u64,
    /// Whether the search stopped at a limit (more roots may reach the object).
    pub truncated: bool,
    /// The target first, then each node's referrers, in preorder.
    pub nodes: Vec<PathNode<'v, 's>>,
}

/// The tree of shortest paths from every GC root that reaches `target` (as far as
/// [`PathOptions::max_paths`] and [`PathOptions::search_limit`] allow): a breadth-first search
/// from the object through inbound references that does not go past a root, so every root
/// gets its shortest path, and paths share their common part near the object.
pub fn merged_paths<'v, 's>(
    objects: &Objects<'v, '_>,
    filter: &dyn PathFilter,
    excludes_weak_references: bool,
    frames: FrameLookup<'_, 's>,
    target: u32,
    opts: &PathOptions,
) -> Result<MergedPaths<'v, 's>, QueryError> {
    let view = objects.view;
    let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    if target >= view.objects {
        return Err(QueryError::NoObject(target));
    }
    let roots = RootSet::new(&view.roots.entries);
    let mut next: HashMap<u32, u32> = HashMap::new();
    next.insert(target, NONE);
    let mut found: Vec<u32> = Vec::new();
    let mut status = PathStatus::NotFound;
    let mut truncated = false;
    if roots.contains(target) {
        found.push(target);
    } else {
        let mut queue = VecDeque::from([target]);
        'search: while let Some(v) = queue.pop_front() {
            for &u in full.inbound.targets_of(v) {
                if next.contains_key(&u) || !filter.allows(u, v) {
                    continue;
                }
                next.insert(u, v);
                if roots.contains(u) {
                    found.push(u);
                    if found.len() >= opts.max_paths {
                        truncated = true;
                        break 'search;
                    }
                    continue;
                }
                if next.len() >= opts.search_limit {
                    status = PathStatus::SearchLimit;
                    truncated = true;
                    break 'search;
                }
                queue.push_back(u);
            }
        }
    }
    if !found.is_empty() {
        status = PathStatus::Found;
    }
    // The union of the paths: referrers (towards the roots) per node, in the order found.
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut on_tree: HashSet<u32> = HashSet::new();
    for &r in &found {
        let mut x = r;
        while x != target && x != NONE {
            let parent = next.get(&x).copied().unwrap_or(NONE);
            if !on_tree.insert(x) {
                break;
            }
            children.entry(parent).or_default().push(x);
            x = parent;
        }
    }
    // Preorder without recursion (paths can be thousands of steps long).
    let mut nodes = Vec::new();
    let mut stack: Vec<Pending> = vec![(target, None, 0)];
    while let Some((id, parent, depth)) = stack.pop() {
        let via = match parent {
            Some((p, _)) => via_to(objects, filter, id, p)?,
            None => None,
        };
        let is_root = roots.contains(id);
        let thread = if is_root && parent.is_some() {
            path_thread(objects, frames, id, via.as_ref())?
        } else {
            None
        };
        let at = nodes.len() as u64;
        nodes.push(PathNode {
            parent: parent.map(|p| p.1),
            depth,
            object: brief(objects, id, opts.string_chars)?,
            via,
            root_kinds: if is_root {
                root_kinds(objects, id)
            } else {
                Vec::new()
            },
            thread,
        });
        for &c in children
            .get(&id)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .rev()
        {
            stack.push((c, Some((id, at)), depth + 1));
        }
    }
    Ok(MergedPaths {
        status,
        excludes_weak_references,
        paths: found.len() as u64,
        truncated,
        nodes,
    })
}

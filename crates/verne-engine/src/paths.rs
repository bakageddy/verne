//! What keeps an object alive: shortest paths from GC roots through inbound references.
//!
//! Eclipse MAT leaves out, by default, references that do not keep an object alive. An
//! exclude list names them as `class:field,field` entries ([`Excludes`]): the class part is a
//! regular expression matched against the whole class name, and applies to the classes it
//! matches and their subclasses; the fields are the references left out of the instances of
//! those classes and, as MAT, of the class objects themselves (their static fields). An entry
//! without fields leaves out every reference of those objects. MAT has two default lists:
//!
//! - [`PATH_EXCLUDES`] ("Path To GC Roots", "Merge Shortest Paths"): the `referent` of weak,
//!   soft and phantom references, and `Finalizer.unfinalized`.
//! - [`LEAK_EXCLUDES`] (the leak report): the `referent` of every `java.lang.ref.Reference`
//!   (so also final references, the finalizer queue's), and `Finalizer.unfinalized`.
//!
//! Both also name `java.lang.Runtime:<Unfinalized>`, a pseudo-field of IBM dumps that never
//! matches an HPROF dump. A [`PathFilter`] is consulted for each step of the search; the
//! index's inbound lists do not say which field makes an edge, so the filter decodes the
//! referrer when its class has excluded fields.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use serde::Serialize;
use verne_graph::{Csr, NONE};

use crate::inspect::{ObjectBrief, brief, thread_name};
use crate::objects::{Body, Objects, QueryError};
use crate::refs::{Via, for_each_outgoing};
use crate::report::{Frame, PathStatus};
use crate::sets::ObjectSet;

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

/// Eclipse MAT's default exclude list for paths to GC roots.
pub const PATH_EXCLUDES: &[&str] = &[
    "java.lang.ref.WeakReference:referent",
    "java.lang.ref.SoftReference:referent",
    "java.lang.ref.PhantomReference:referent",
    "java.lang.ref.Finalizer:unfinalized",
    "java.lang.Runtime:<Unfinalized>",
];

/// Eclipse MAT's default exclude list for the leak report's paths.
pub const LEAK_EXCLUDES: &[&str] = &[
    "java.lang.ref.Reference:referent",
    "java.lang.ref.Finalizer:unfinalized",
    "java.lang.Runtime:<Unfinalized>",
];

/// MAT's path excludes; [`Excludes::new`] builds them.
pub type MatExcludes<'v, 'a> = Excludes<'v, 'a>;

/// A class pattern that is a plain name: letters, digits, `_`, `\.` (a dot), `\$` (a dollar
/// sign) and `.` (as in any regular expression, one character of any kind, `None` here).
/// `None` for a pattern with anything else, which has to run as a regular expression.
fn plain_name(pattern: &str) -> Option<Vec<Option<u8>>> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut bytes = pattern.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'.' => None,
            b'\\' => match bytes.next() {
                Some(c @ (b'.' | b'$')) => Some(c),
                _ => return None,
            },
            b'_' => Some(b),
            _ if b.is_ascii_alphanumeric() => Some(b),
            _ => return None,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// Whether the whole of `name` matches a [`plain_name`] pattern.
fn plain_matches(pattern: &[Option<u8>], name: &str) -> bool {
    let mut chars = name.chars();
    for p in pattern {
        match (p, chars.next()) {
            (_, None) => return false,
            (Some(b), Some(c)) if c != char::from(*b) => return false,
            _ => {}
        }
    }
    chars.next().is_none()
}

/// Gives every class the bits of its superclasses: `mask[c]` starts as the entries that name
/// class `c` and ends as those that name it or an ancestor. Each class is resolved once.
fn inherit(classes: &verne_index::ClassTable, mask: &mut [u64]) {
    let parent = |c: usize| {
        let info = classes.get(u32::try_from(c).ok()?)?;
        info.super_index
            .filter(|_| info.super_address != 0)
            .map(|s| s as usize)
    };
    let mut done = vec![false; mask.len()];
    let mut chain: Vec<usize> = Vec::new();
    for c in 0..mask.len() {
        // Up to the first ancestor already resolved (or the top); the bound guards a cycle.
        let mut top = Some(c);
        while let Some(x) = top {
            if done.get(x).copied().unwrap_or(true) || chain.len() > mask.len() {
                break;
            }
            chain.push(x);
            top = parent(x);
        }
        let mut bits = top.and_then(|x| mask.get(x).copied()).unwrap_or(0);
        while let Some(x) = chain.pop() {
            if let (Some(m), Some(d)) = (mask.get_mut(x), done.get_mut(x)) {
                *m |= bits;
                bits = *m;
                *d = true;
            }
        }
    }
}

/// References left out of paths: an exclude list (see the module documentation).
pub struct Excludes<'v, 'a> {
    objects: Objects<'v, 'a>,
    /// Per entry: the fields left out, or `None` for every reference.
    fields: Vec<Option<Vec<String>>>,
    /// Per class: a bit for each entry that applies to its instances and its class object
    /// (at most 64 entries).
    mask: Vec<u64>,
    /// The first error reading a referrer (the search then treats the edge as allowed).
    error: RefCell<Option<QueryError>>,
}

impl std::fmt::Debug for Excludes<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Excludes")
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

impl<'v, 'a> Excludes<'v, 'a> {
    /// MAT's path excludes, [`PATH_EXCLUDES`].
    pub fn new(objects: Objects<'v, 'a>) -> Self {
        Self::parse_trusted(objects, PATH_EXCLUDES)
    }

    /// MAT's leak report excludes, [`LEAK_EXCLUDES`].
    pub fn leak_suspects(objects: Objects<'v, 'a>) -> Self {
        Self::parse_trusted(objects, LEAK_EXCLUDES)
    }

    fn parse_trusted(objects: Objects<'v, 'a>, entries: &[&str]) -> Self {
        Self::from_entries(objects, entries).unwrap_or_else(|_| no_excludes(objects))
    }

    /// The excludes of `entries`, each `class` or `class:field,field`; fails on a class
    /// pattern that does not compile or more than 64 entries.
    pub fn from_entries(objects: Objects<'v, 'a>, entries: &[&str]) -> Result<Self, QueryError> {
        if entries.len() > 64 {
            return Err(QueryError::BadPattern {
                pattern: entries.join(" "),
                reason: "at most 64 exclude entries".to_owned(),
            });
        }
        let classes = objects.view.classes;
        let n = u32::try_from(classes.len()).unwrap_or(u32::MAX);
        let mut fields = Vec::with_capacity(entries.len());
        // One word per class (tens of thousands), not per object.
        let mut mask = vec![0u64; n as usize];
        for (e, entry) in entries.iter().enumerate() {
            let (class, list) = match entry.split_once(':') {
                Some((c, f)) => (
                    c,
                    Some(
                        f.split(',')
                            .map(|x| x.trim().to_owned())
                            .filter(|x| !x.is_empty())
                            .collect(),
                    ),
                ),
                None => (*entry, None),
            };
            // The classes the entry names. Nearly every entry is a plain class name; those
            // are compared directly, and only other patterns run as regular expressions.
            let class = class.trim();
            let plain = plain_name(class);
            let pattern = match plain {
                Some(_) => None,
                None => Some(crate::pattern::Pattern::whole(class)?),
            };
            for (c, m) in (0..n).zip(mask.iter_mut()) {
                let Some(name) = classes.get(c).map(|i| i.name.as_str()) else {
                    continue;
                };
                let named = match (&plain, &pattern) {
                    (Some(p), _) => plain_matches(p, name),
                    (None, Some(p)) => p.is_match(name),
                    (None, None) => false,
                };
                if named {
                    *m |= 1 << e;
                }
            }
            fields.push(list);
        }
        inherit(classes, &mut mask);
        Ok(Self {
            objects,
            fields,
            mask,
            error: RefCell::new(None),
        })
    }

    /// The first error met while reading referrers, if any.
    pub fn take_error(&self) -> Option<QueryError> {
        self.error.borrow_mut().take()
    }

    /// The entries that apply to references of `from`: its class's, or for a class object,
    /// the class's own (its statics).
    fn mask_of(&self, from: u32) -> u64 {
        let view = self.objects.view;
        let class = if from < view.address_index.class_count() {
            Some(from)
        } else {
            view.class_of(from)
        };
        class
            .and_then(|c| self.mask.get(c as usize).copied())
            .unwrap_or(0)
    }

    fn excluded(&self, mask: u64, via: &Via<'_>) -> bool {
        let name: Option<&[u8]> = match via {
            Via::Field { name, .. } | Via::Static { name } => Some(name.0),
            _ => None,
        };
        let mut m = mask;
        while m != 0 {
            let e = m.trailing_zeros() as usize;
            m &= m - 1;
            match self.fields.get(e) {
                Some(None) => return true,
                Some(Some(list))
                    if name.is_some_and(|n| list.iter().any(|f| f.as_bytes() == n)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

/// No excludes at all (the fallback should the default lists fail to build, which they do
/// not: their patterns are constant and valid).
fn no_excludes<'v, 'a>(objects: Objects<'v, 'a>) -> Excludes<'v, 'a> {
    Excludes {
        objects,
        fields: Vec::new(),
        mask: Vec::new(),
        error: RefCell::new(None),
    }
}

impl PathFilter for Excludes<'_, '_> {
    fn allows_via(&self, from: u32, via: &Via<'_>) -> bool {
        !self.excluded(self.mask_of(from), via)
    }

    fn allows(&self, from: u32, to: u32) -> bool {
        let mask = self.mask_of(from);
        if mask == 0 {
            return true;
        }
        let mut allowed = false;
        let r = for_each_outgoing(&self.objects, from, |via, t| {
            if t == to && !self.excluded(mask, &via) {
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

/// GC root objects, for membership tests: a sorted list, and in front of it a bitmap of their
/// hashes (16 bits per root, so a few kilobytes), which answers most tests without the
/// binary search.
pub(crate) struct RootSet {
    ids: Vec<u32>,
    hashes: Vec<u64>,
    shift: u32,
}

impl RootSet {
    pub(crate) fn new(roots: &[verne_index::GcRootEntry]) -> Self {
        // Copy: one id per root record (thousands), sorted.
        let mut ids: Vec<u32> = roots.iter().map(|r| r.object).collect();
        ids.sort_unstable();
        ids.dedup();
        let bits = (ids.len() * 16).next_power_of_two().clamp(64, 1 << 31);
        let mut set = Self {
            ids,
            hashes: vec![0u64; bits / 64],
            shift: 32 - bits.trailing_zeros(),
        };
        for i in 0..set.ids.len() {
            let h = set.slot(set.ids[i]);
            set.hashes[h / 64] |= 1 << (h % 64);
        }
        set
    }

    fn slot(&self, id: u32) -> usize {
        (id.wrapping_mul(0x9E37_79B1) >> self.shift) as usize
    }

    pub(crate) fn contains(&self, id: u32) -> bool {
        let h = self.slot(id);
        self.hashes
            .get(h / 64)
            .is_some_and(|w| w >> (h % 64) & 1 == 1)
            && self.ids.binary_search(&id).is_ok()
    }
}

/// An object the breadth-first search reached, and the entry of the object it was reached
/// from (one step closer to the target; [`NONE`] for the target). The queue of entries is also
/// the record of the way back.
#[derive(Debug, Clone, Copy)]
struct Entry {
    node: u32,
    from: u32,
}

/// The objects a search reached: one bit per object.
struct Seen(Vec<u64>);

impl Seen {
    fn new(objects: usize) -> Self {
        // Zeroed pages come from the allocator untouched: only the words the search sets are
        // ever written.
        Self(vec![0u64; objects.div_ceil(64)])
    }

    #[inline]
    fn contains(&self, id: u32) -> bool {
        self.0
            .get(id as usize / 64)
            .is_some_and(|w| w >> (id % 64) & 1 == 1)
    }

    /// Marks `id`; whether it was new.
    #[inline]
    fn insert(&mut self, id: u32) -> bool {
        let (w, b) = (id as usize / 64, id % 64);
        match self.0.get_mut(w) {
            Some(x) if *x >> b & 1 == 0 => {
                *x |= 1 << b;
                true
            }
            _ => false,
        }
    }
}

/// The path from the entry `from` back to the target, after `first`.
fn way_back(queue: &[Entry], first: u32, from: u32) -> Vec<u32> {
    let mut path = vec![first];
    let mut e = from;
    while let Some(x) = queue.get(e as usize) {
        path.push(x.node);
        e = x.from;
    }
    path
}

/// A shortest path from a GC root to `target` through `inbound`, root first, visiting at most
/// `limit` objects; steps `filter` rejects are not taken.
///
/// Breadth first, referrers in the order the inbound list gives them; the first root reached
/// ends the search. Memory: a bit per object of the heap and 8 bytes per object visited (at
/// most `limit`).
pub(crate) fn shortest(
    inbound: Csr<'_>,
    roots: &RootSet,
    filter: &dyn PathFilter,
    target: u32,
    limit: usize,
) -> (PathStatus, Vec<u32>) {
    let (status, path, _) = shortest_counted(inbound, roots, filter, target, limit);
    (status, path)
}

/// How many objects the search for `target`'s shortest path visits, with its outcome and the
/// path's length (for measurements: `verne debug queries`).
#[doc(hidden)]
pub fn path_search_visits(
    objects: &Objects<'_, '_>,
    filter: &dyn PathFilter,
    target: u32,
    limit: usize,
) -> Result<(PathStatus, usize, usize), QueryError> {
    let view = objects.view;
    let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let roots = RootSet::new(&view.roots.entries);
    let (status, path, visited) = shortest_counted(full.inbound, &roots, filter, target, limit);
    Ok((status, path.len(), visited))
}

/// [`shortest`], and how many objects it visited.
fn shortest_counted(
    inbound: Csr<'_>,
    roots: &RootSet,
    filter: &dyn PathFilter,
    target: u32,
    limit: usize,
) -> (PathStatus, Vec<u32>, usize) {
    if target as usize >= inbound.num_nodes() {
        return (PathStatus::NotFound, Vec::new(), 0);
    }
    if roots.contains(target) {
        return (PathStatus::Found, vec![target], 1);
    }
    let mut seen = Seen::new(inbound.num_nodes());
    seen.insert(target);
    let mut visited = 1usize;
    let mut queue = vec![Entry {
        node: target,
        from: NONE,
    }];
    let mut head = 0usize;
    while let Some(&Entry { node: v, .. }) = queue.get(head) {
        let at = u32::try_from(head).unwrap_or(NONE);
        for &u in inbound.targets_of(v) {
            if seen
                .0
                .get(u as usize / 64)
                .is_none_or(|w| w >> (u % 64) & 1 == 1)
                || !filter.allows(u, v)
            {
                continue;
            }
            seen.insert(u);
            visited += 1;
            if roots.contains(u) {
                return (PathStatus::Found, way_back(&queue, u, at), visited);
            }
            if visited >= limit {
                return (PathStatus::SearchLimit, Vec::new(), visited);
            }
            queue.push(Entry { node: u, from: at });
        }
        head += 1;
    }
    (PathStatus::NotFound, Vec::new(), visited)
}

/// The search of [`merged_paths`]: breadth first from `target`, not past a root, until
/// `max_paths` roots or `limit` visited objects.
struct MergedSearch {
    status: PathStatus,
    truncated: bool,
    /// The roots reached, in order, each with the entry it was reached from.
    found: Vec<(u32, u32)>,
    queue: Vec<Entry>,
}

impl MergedSearch {
    fn run(
        inbound: Csr<'_>,
        roots: &RootSet,
        filter: &dyn PathFilter,
        target: u32,
        max_paths: usize,
        limit: usize,
    ) -> Self {
        let mut s = Self {
            status: PathStatus::NotFound,
            truncated: false,
            found: Vec::new(),
            queue: vec![Entry {
                node: target,
                from: NONE,
            }],
        };
        if roots.contains(target) {
            s.found.push((target, NONE));
        } else {
            let mut seen = Seen::new(inbound.num_nodes());
            seen.insert(target);
            let mut visited = 1usize;
            let mut head = 0usize;
            'search: while let Some(&Entry { node: v, .. }) = s.queue.get(head) {
                let at = u32::try_from(head).unwrap_or(NONE);
                for &u in inbound.targets_of(v) {
                    if seen
                        .0
                        .get(u as usize / 64)
                        .is_none_or(|w| w >> (u % 64) & 1 == 1)
                        || !filter.allows(u, v)
                    {
                        continue;
                    }
                    seen.insert(u);
                    visited += 1;
                    if roots.contains(u) {
                        s.found.push((u, at));
                        if s.found.len() >= max_paths {
                            s.truncated = true;
                            break 'search;
                        }
                        continue;
                    }
                    if visited >= limit {
                        s.status = PathStatus::SearchLimit;
                        s.truncated = true;
                        break 'search;
                    }
                    s.queue.push(Entry { node: u, from: at });
                }
                head += 1;
            }
        }
        if !s.found.is_empty() {
            s.status = PathStatus::Found;
        }
        s
    }

    /// The path of each root found, root first.
    #[cfg(test)]
    fn paths(&self) -> Vec<Vec<u32>> {
        self.found
            .iter()
            .map(|&(r, from)| match self.queue.first() {
                Some(t) if t.node == r => vec![r],
                _ => way_back(&self.queue, r, from),
            })
            .collect()
    }
}

/// Path search settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathOptions {
    /// Objects the search may visit. The default, 2^24, bounds the search's memory to 128 MiB
    /// of queue (8 bytes per visited object; up to 192 MiB while the queue grows) plus a bit
    /// per object, and its time to a few hundred milliseconds on a 46-million-object heap,
    /// where the longest searches of reachable objects visit about 8.5 million objects.
    pub search_limit: usize,
    /// For the merged tree: GC roots (paths) collected.
    pub max_paths: usize,
    /// Characters of strings shown on the path.
    pub string_chars: usize,
}

impl Default for PathOptions {
    fn default() -> Self {
        Self {
            search_limit: 1 << 24,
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
    crate::inspect::root_kinds(&objects.view.roots.entries, id)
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
    // each (a large array has millions).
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
            return Ok(index
                .map(|index| Via::Element { index })
                .filter(|via| filter.allows_via(from, via)));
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
    let search = MergedSearch::run(
        full.inbound,
        &roots,
        filter,
        target,
        opts.max_paths,
        opts.search_limit,
    );
    // The union of the paths: referrers (towards the roots) per node, in the order found.
    // Bounded by the paths found times their length.
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut on_tree: HashSet<u32> = HashSet::new();
    for &(r, from) in &search.found {
        let (mut x, mut e) = (r, from);
        while x != target {
            let Some(parent) = search.queue.get(e as usize) else {
                break;
            };
            if !on_tree.insert(x) {
                break;
            }
            children.entry(parent.node).or_default().push(x);
            (x, e) = (parent.node, parent.from);
        }
    }
    let (status, truncated, found) = (search.status, search.truncated, search.found.len());
    drop(search);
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
        paths: found as u64,
        truncated,
        nodes,
    })
}

/// The search of [`set_paths`]: the shortest path from a GC root to every member of a set.
///
/// Breadth first from every GC root at once (the first layer, in id order) through outbound
/// references, taking the steps the filter allows, until every member is reached (or `limit`
/// objects are). Each object is reached on a shortest way from some root, and the queue is the
/// way back; a shortest path meets no other root before its end, so each member's path is as
/// long as the one [`shortest`] finds from it. (A search backwards from the members, as
/// [`shortest`] does for one, gives each root its nearest member instead, and a member
/// another member refers to no path of its own.) Memory: two bits per object of the heap and
/// 8 bytes per object visited.
pub(crate) struct SetSearch {
    pub(crate) status: PathStatus,
    /// Whether the search stopped at `limit` with members left (they may have paths).
    pub(crate) truncated: bool,
    /// Each object visited with the entry it was reached from ([`NONE`] for a root).
    queue: Vec<Entry>,
    /// The members reached, in the order reached, each with its entry.
    pub(crate) members: Vec<(u32, u32)>,
    /// The members, one bit each (a set's own test is a binary search when it is a list).
    is_member: Seen,
}

impl SetSearch {
    pub(crate) fn run(
        outbound: Csr<'_>,
        roots: &RootSet,
        filter: &dyn PathFilter,
        members: &ObjectSet,
        limit: usize,
    ) -> Self {
        let n = outbound.num_nodes();
        let mut is_member = Seen::new(n);
        let mut left = 0u64;
        for m in members {
            if m as usize >= n {
                break;
            }
            if is_member.insert(m) {
                left += 1;
            }
        }
        let mut seen = Seen::new(n);
        let mut queue: Vec<Entry> = Vec::with_capacity(roots.ids.len());
        for &r in &roots.ids {
            if seen.insert(r) {
                queue.push(Entry {
                    node: r,
                    from: NONE,
                });
            }
        }
        let mut found = Vec::new();
        let mut truncated = false;
        let mut head = 0usize;
        'search: while let Some(&Entry { node: u, .. }) = queue.get(head) {
            let at = u32::try_from(head).unwrap_or(NONE);
            head += 1;
            if is_member.contains(u) {
                found.push((u, at));
                left -= 1;
                if left == 0 {
                    break;
                }
            }
            for &v in outbound.targets_of(u) {
                if seen.contains(v) || !filter.allows(u, v) {
                    continue;
                }
                if queue.len() >= limit {
                    truncated = true;
                    break 'search;
                }
                seen.insert(v);
                queue.push(Entry { node: v, from: at });
            }
        }
        let status = if !found.is_empty() {
            PathStatus::Found
        } else if truncated {
            PathStatus::SearchLimit
        } else {
            PathStatus::NotFound
        };
        Self {
            status,
            truncated,
            queue,
            members: found,
            is_member,
        }
    }

    /// The path of member `entry`, root first.
    #[cfg(test)]
    pub(crate) fn path(&self, entry: u32) -> Vec<u32> {
        let mut path = Vec::new();
        let mut e = entry;
        while let Some(x) = self.queue.get(e as usize) {
            path.push(x.node);
            e = x.from;
        }
        path.reverse();
        path
    }
}

/// Settings of [`set_paths`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetPathOptions {
    /// Objects the search may visit. The default, no limit, bounds the search by the heap:
    /// 8 bytes per object reachable (about 370 MB on a 46-million-object heap, when members lie
    /// in its far corners).
    pub search_limit: usize,
    /// Children listed per node, most members first.
    pub children: usize,
    /// Nodes listed at most (the tree is listed in preorder, so the ones left out are the
    /// last: the far ends of paths, and branches to fewer members).
    pub nodes: usize,
    /// Characters of strings shown.
    pub string_chars: usize,
}

impl Default for SetPathOptions {
    fn default() -> Self {
        Self {
            search_limit: usize::MAX,
            children: 100,
            nodes: 1000,
            string_chars: 80,
        }
    }
}

/// A node of the merged tree of the shortest paths from GC roots to the members of a set.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetPathNode<'v, 's> {
    /// Position of the node that refers to it (one step nearer a root); `None` for a root.
    pub parent: Option<u64>,
    /// Steps from the root (0 for a root).
    pub depth: u64,
    pub object: ObjectBrief<'v>,
    /// How its parent refers to it (`None` for a root).
    pub via: Option<Via<'v>>,
    /// Kinds of its GC root records (non-empty exactly for the roots, at depth 0).
    pub root_kinds: Vec<&'static str>,
    /// For a root that is a thread, its name.
    pub thread: Option<PathThread<'s>>,
    /// When its parent is a thread holding it in a frame's local: that frame.
    pub frame: Option<Frame<'s>>,
    /// Whether it is a member of the set.
    pub member: bool,
    /// Members whose shortest path runs through it (itself included).
    pub members: u64,
    /// Their shallow sizes added up.
    pub members_shallow_bytes: u64,
    /// Their retained sizes added up.
    pub members_retained_bytes: u64,
}

/// The merged shortest paths from GC roots to the members of a set (Eclipse MAT's "Merge
/// Shortest Paths to GC Roots").
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetPaths<'v, 's> {
    /// `found` when at least one member has a path.
    pub status: PathStatus,
    pub excludes_weak_references: bool,
    /// Members of the set.
    pub members: u64,
    /// Members with a path from a GC root.
    pub reached: u64,
    /// GC roots at the top of the tree.
    pub roots: u64,
    /// Whether the search stopped at its limit (paths may be longer than the shortest, and
    /// members may lack one).
    pub truncated: bool,
    /// Whether nodes were left out: a node listed has more children than
    /// [`SetPathOptions::children`], or the tree has more than [`SetPathOptions::nodes`].
    pub more: bool,
    /// The tree in preorder: each root, then the objects it refers to on the way to members,
    /// most members first.
    pub nodes: Vec<SetPathNode<'v, 's>>,
}

/// The merged tree of [`set_paths`]: the entries of the search on the members' ways back, in
/// the order of the search (so a node comes after its parent), with what each leads to.
struct SetTree {
    /// Queue positions of the nodes, ascending; a node's slot is its position here.
    entries: Vec<u32>,
    /// Per slot: (members, their shallow bytes, their retained bytes), its subtree's.
    sums: Vec<(u64, u64, u64)>,
    /// (parent slot or [`NONE`], members, object, slot), by parent, then most members first,
    /// then object id: each parent's children are a run.
    kids: Vec<(u32, u64, u32, u32)>,
}

impl SetTree {
    fn new(search: &SetSearch, view: &verne_index::HeapView<'_>, retained: &[u64]) -> Self {
        let q = &search.queue;
        let mut on = Seen::new(q.len());
        let mut entries: Vec<u32> = Vec::new();
        for &(_, e) in &search.members {
            let mut x = e;
            while (x as usize) < q.len() && on.insert(x) {
                entries.push(x);
                x = q.get(x as usize).map_or(NONE, |y| y.from);
            }
        }
        drop(on);
        entries.sort_unstable();
        let slot = |e: u32| {
            entries
                .binary_search(&e)
                .map_or(NONE, |s| u32::try_from(s).unwrap_or(NONE))
        };
        let parent: Vec<u32> = entries
            .iter()
            .map(|&e| q.get(e as usize).map_or(NONE, |y| slot(y.from)))
            .collect();
        let mut sums = vec![(0u64, 0u64, 0u64); entries.len()];
        for &(m, e) in &search.members {
            if let Some(t) = sums.get_mut(slot(e) as usize) {
                t.0 += 1;
                t.1 += view.shallow_of(m).unwrap_or(0);
                t.2 += retained.get(m as usize).copied().unwrap_or(0);
            }
        }
        // A child's slot is above its parent's: add the subtrees up from the last.
        for c in (0..entries.len()).rev() {
            let (Some(&p), Some(&add)) = (parent.get(c), sums.get(c)) else {
                continue;
            };
            if let Some(t) = sums.get_mut(p as usize) {
                t.0 += add.0;
                t.1 += add.1;
                t.2 += add.2;
            }
        }
        let mut kids: Vec<(u32, u64, u32, u32)> = (0..entries.len())
            .zip(&parent)
            .map(|(c, &p)| {
                let node = entries
                    .get(c)
                    .and_then(|&e| q.get(e as usize))
                    .map_or(NONE, |y| y.node);
                let members = sums.get(c).map_or(0, |t| t.0);
                (p, members, node, u32::try_from(c).unwrap_or(NONE))
            })
            .collect();
        kids.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        Self {
            entries,
            sums,
            kids,
        }
    }

    /// The children of slot `p` ([`NONE`]: the roots), most members first.
    fn children(&self, p: u32) -> &[(u32, u64, u32, u32)] {
        let lo = self.kids.partition_point(|x| x.0 < p);
        let hi = self.kids.partition_point(|x| x.0 <= p);
        self.kids.get(lo..hi).unwrap_or_default()
    }

    /// The object of slot `s`.
    fn node(&self, search: &SetSearch, s: u32) -> u32 {
        self.entries
            .get(s as usize)
            .and_then(|&e| search.queue.get(e as usize))
            .map_or(NONE, |y| y.node)
    }
}

/// The tree of the shortest paths from GC roots to every member of `members` (needs the full
/// stage): each member's path is a shortest one, the paths merged where they share their
/// beginning at a root. Each node counts the members it leads to and their sizes.
pub fn set_paths<'v, 's>(
    objects: &Objects<'v, '_>,
    filter: &dyn PathFilter,
    excludes_weak_references: bool,
    frames: FrameLookup<'_, 's>,
    members: &ObjectSet,
    opts: &SetPathOptions,
) -> Result<SetPaths<'v, 's>, QueryError> {
    let view = objects.view;
    let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let roots = RootSet::new(&view.roots.entries);
    let search = SetSearch::run(view.outbound, &roots, filter, members, opts.search_limit);
    let tree = SetTree::new(&search, view, full.retained);
    let children = |p: u32| tree.children(p);
    let top = children(NONE);
    let node_of = |s: u32| tree.node(&search, s);
    let reached = search.members.len() as u64;
    let (status, truncated) = (search.status, search.truncated);
    let mut more = top.len() > opts.children;
    let mut nodes: Vec<SetPathNode<'v, 's>> = Vec::new();
    // Preorder: (slot, parent (object, row), depth).
    let mut stack: Vec<Pending> = top
        .iter()
        .take(opts.children)
        .rev()
        .map(|x| (x.3, None, 0))
        .collect();
    while let Some((s, parent, depth)) = stack.pop() {
        if nodes.len() >= opts.nodes {
            more = true;
            break;
        }
        let id = node_of(s);
        let via = match parent {
            Some((p, _)) => via_to(objects, filter, p, id)?,
            None => None,
        };
        let frame = match (parent, &via) {
            (Some((p, _)), Some(Via::ThreadRoot { frame: Some(d), .. })) => frames(p, *d),
            _ => None,
        };
        let (count, shallow, retained) = tree.sums.get(s as usize).copied().unwrap_or_default();
        let at = nodes.len() as u64;
        nodes.push(SetPathNode {
            parent: parent.map(|p| p.1),
            depth,
            object: brief(objects, id, opts.string_chars)?,
            via,
            root_kinds: if parent.is_none() {
                root_kinds(objects, id)
            } else {
                Vec::new()
            },
            thread: if parent.is_none() {
                path_thread(objects, frames, id, None)?
            } else {
                None
            },
            frame,
            member: search.is_member.contains(id),
            members: count,
            members_shallow_bytes: shallow,
            members_retained_bytes: retained,
        });
        let kids = children(s);
        more |= kids.len() > opts.children;
        for x in kids.iter().take(opts.children).rev() {
            stack.push((x.3, Some((id, at)), depth + 1));
        }
    }
    Ok(SetPaths {
        status,
        excludes_weak_references,
        members: members.len(),
        reached,
        roots: top.len() as u64,
        truncated,
        more,
        nodes,
    })
}

/// The searches as they were first written (hash maps for the visited objects and the way
/// back, a binary search in the root list), kept to check the lean ones against.
#[cfg(test)]
mod reference {
    use std::collections::{HashMap, VecDeque};

    use verne_graph::{Csr, NONE};

    use super::PathFilter;
    use crate::report::PathStatus;

    pub(super) fn shortest(
        inbound: Csr<'_>,
        roots: &[u32],
        filter: &dyn PathFilter,
        target: u32,
        limit: usize,
    ) -> (PathStatus, Vec<u32>) {
        let is_root = |x: u32| roots.binary_search(&x).is_ok();
        if target as usize >= inbound.num_nodes() {
            return (PathStatus::NotFound, Vec::new());
        }
        if is_root(target) {
            return (PathStatus::Found, vec![target]);
        }
        let mut next: HashMap<u32, u32> = HashMap::new();
        next.insert(target, NONE);
        let mut queue = VecDeque::from([target]);
        while let Some(v) = queue.pop_front() {
            for &u in inbound.targets_of(v) {
                if next.contains_key(&u) || !filter.allows(u, v) {
                    continue;
                }
                next.insert(u, v);
                if is_root(u) {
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

    /// Status, truncated, and each root's path (root first).
    pub(super) fn merged(
        inbound: Csr<'_>,
        roots: &[u32],
        filter: &dyn PathFilter,
        target: u32,
        max_paths: usize,
        limit: usize,
    ) -> (PathStatus, bool, Vec<Vec<u32>>) {
        let is_root = |x: u32| roots.binary_search(&x).is_ok();
        let mut next: HashMap<u32, u32> = HashMap::new();
        next.insert(target, NONE);
        let mut found: Vec<u32> = Vec::new();
        let mut status = PathStatus::NotFound;
        let mut truncated = false;
        if is_root(target) {
            found.push(target);
        } else {
            let mut queue = VecDeque::from([target]);
            'search: while let Some(v) = queue.pop_front() {
                for &u in inbound.targets_of(v) {
                    if next.contains_key(&u) || !filter.allows(u, v) {
                        continue;
                    }
                    next.insert(u, v);
                    if is_root(u) {
                        found.push(u);
                        if found.len() >= max_paths {
                            truncated = true;
                            break 'search;
                        }
                        continue;
                    }
                    if next.len() >= limit {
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
        let paths = found
            .iter()
            .map(|&r| {
                let mut path = vec![r];
                let mut x = next.get(&r).copied().unwrap_or(NONE);
                while x != NONE {
                    path.push(x);
                    x = next.get(&x).copied().unwrap_or(NONE);
                }
                path
            })
            .collect();
        (status, truncated, paths)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use verne_hprof::GcRootKind;

    use super::{Excludes, PathFilter};
    use crate::objects::{DumpReader, Objects};
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn plain_class_patterns_match_as_their_regular_expressions() {
        use super::{plain_matches, plain_name};
        use crate::pattern::Pattern;
        let names = [
            "java.lang.ref.WeakReference",
            "java.lang.ref.WeakReferenceX",
            "javaXlangXrefXWeakReference",
            "java.lang.ref.Weak",
            "java.util.HashMap$Node",
            "java.util.HashMapXNode",
            "a.b",
            "aXb",
            "a_b1",
            "\u{e4}.b",
            "a.\u{4e16}",
            "a",
            "",
        ];
        let plain = [
            "java.lang.ref.WeakReference",
            r"java\.lang\.ref\.WeakReference",
            r"java.util.HashMap\$Node",
            "a.b",
            r"a\.b",
            "a_b1",
            "..b",
            "a",
        ];
        for pattern in plain {
            let fast = plain_name(pattern).unwrap();
            let regex = Pattern::whole(pattern).unwrap();
            for name in names {
                assert_eq!(
                    plain_matches(&fast, name),
                    regex.is_match(name),
                    "{pattern:?} on {name:?}"
                );
            }
        }
        // Anything else is left to the regular expression.
        for pattern in [
            "java.util.HashMap$Node",
            ".*Reference",
            "a|b",
            "a[]",
            r"a\d",
            "",
        ] {
            assert!(plain_name(pattern).is_none(), "{pattern:?}");
        }
    }

    #[test]
    fn exclude_lists_match_classes_subclasses_fields_and_statics() {
        let mut h = TestHeap::new();
        let reference = h.class("java.lang.ref.Reference", C_OBJECT, &["referent"]);
        let weak = h.class("java.lang.ref.WeakReference", reference, &[]);
        let fin = h.class("java.lang.ref.FinalReference", reference, &[]);
        let mine = h.class("com.example.MyWeak", weak, &["extra"]);
        let holder = h.class("com.example.Holder", C_OBJECT, &["a", "b"]);
        let cache = h.class("com.example.Cache", C_OBJECT, &[]);
        let t = h.object(C_OBJECT, &[]);
        let w = h.object(weak, &[t]);
        let f = h.object(fin, &[t]);
        // Own fields first, then the superclass's: `extra`, then `referent`.
        let m = h.object(mine, &[t, t]);
        let o = h.object(holder, &[t, 0]);
        h.static_ref(cache, "cache", t);
        for r in [w, f, m, o] {
            h.root(GcRootKind::JniGlobal, r);
        }
        let built = h.build();
        let v = built.view();
        let reader = DumpReader::new(&v, &built.src);
        let objects = Objects::new(&v, &reader);
        let [t, w, f, m, o, cache] = [t, w, f, m, o, cache].map(|a| built.id(a));

        let path = Excludes::new(objects);
        assert!(!path.allows(w, t));
        assert!(path.allows(f, t), "final references are followed on paths");
        assert!(path.allows(m, t), "MyWeak.extra still refers to it");
        let leak = Excludes::leak_suspects(objects);
        assert!(!leak.allows(f, t));
        assert!(!leak.allows(w, t));
        assert!(leak.allows(o, t));

        let all = Excludes::from_entries(objects, &[r"com\.example\..*"]).unwrap();
        assert!(
            !all.allows(m, t),
            "an entry without fields excludes everything"
        );
        assert!(!all.allows(o, t));
        let some = Excludes::from_entries(
            objects,
            &["com.example.Holder:b", "com.example.Cache:cache"],
        )
        .unwrap();
        assert!(some.allows(o, t));
        assert!(!some.allows(cache, t), "statics of the class object");
        let a = Excludes::from_entries(objects, &["com.example.Holder:a,b"]).unwrap();
        assert!(!a.allows(o, t));
        assert!(path.take_error().is_none());
        assert!(Excludes::from_entries(objects, &["(:x"]).is_err());
    }

    /// Refuses the edges `(from, to)` whose hash falls below `1 / every`, and every edge from
    /// the objects in `weak`.
    struct Refuse {
        every: u64,
        weak: Vec<u32>,
    }

    impl PathFilter for Refuse {
        fn allows_via(&self, _: u32, _: &crate::refs::Via<'_>) -> bool {
            true
        }
        fn allows(&self, from: u32, to: u32) -> bool {
            let h = (u64::from(from) << 32 | u64::from(to)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            !self.weak.contains(&from) && (self.every == 0 || (h >> 40) % self.every != 0)
        }
    }

    /// A random inbound graph over `n` objects (lists ascending by source, as the index
    /// stores them): random edges, a few hubs with a fan-in of a large share of the graph,
    /// and sometimes a long chain.
    fn random_inbound(rng: &mut crate::testheap::Rng, n: u32) -> (Vec<u32>, Vec<u32>) {
        let mut lists: Vec<Vec<u32>> = vec![Vec::new(); n as usize];
        let edges = rng.below(n * 3 + 1);
        for _ in 0..edges {
            let (u, v) = (rng.below(n), rng.below(n));
            lists[v as usize].push(u);
        }
        for _ in 0..rng.below(3) {
            let hub = rng.below(n);
            for u in 0..n {
                if rng.below(3) == 0 {
                    lists[hub as usize].push(u);
                }
            }
        }
        if rng.below(3) == 0 {
            // A chain n-1 -> ... -> 0, so paths are long.
            for v in 0..n - 1 {
                lists[v as usize].push(v + 1);
            }
        }
        let mut degree = Vec::with_capacity(n as usize);
        let mut targets = Vec::new();
        for l in &mut lists {
            l.sort_unstable();
            l.dedup();
            degree.push(u32::try_from(l.len()).unwrap());
            targets.extend_from_slice(l);
        }
        (degree, targets)
    }

    /// The outbound graph of an inbound one (lists ascending).
    fn transpose(degree: &[u32], targets: &[u32]) -> (Vec<u32>, Vec<u32>) {
        let n = degree.len();
        let mut lists: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut at = 0usize;
        for (v, &d) in degree.iter().enumerate() {
            for &u in &targets[at..at + d as usize] {
                lists[u as usize].push(u32::try_from(v).unwrap());
            }
            at += d as usize;
        }
        let degree = lists
            .iter()
            .map(|l| u32::try_from(l.len()).unwrap())
            .collect();
        (degree, lists.concat())
    }

    #[test]
    fn set_search_finds_each_members_shortest_path() {
        use super::{PathStatus, RootSet, SetSearch, shortest};
        use crate::sets::ObjectSet;
        use crate::testheap::Rng;
        use verne_graph::{Csr, Offsets};
        use verne_hprof::GcRootKind;
        let mut rng = Rng(0x5E7_5EED);
        for case in 0..400 {
            let n = 1 + rng.below(if case % 10 == 0 { 2000 } else { 60 });
            let (degree, targets) = random_inbound(&mut rng, n);
            let offsets = Offsets::from_degrees(&degree).unwrap();
            let inbound = Csr::new(offsets.view(), &targets).unwrap();
            let (out_degree, out_targets) = transpose(&degree, &targets);
            let out_offsets = Offsets::from_degrees(&out_degree).unwrap();
            let outbound = Csr::new(out_offsets.view(), &out_targets).unwrap();
            let entries: Vec<verne_index::GcRootEntry> = (0..rng.below(6))
                .map(|_| verne_index::GcRootEntry {
                    object: rng.below(n),
                    kind: GcRootKind::JniGlobal,
                    thread_serial: None,
                    frame: None,
                })
                .collect();
            let roots = RootSet::new(&entries);
            let filter = Refuse {
                every: u64::from(rng.below(4)),
                weak: (0..rng.below(3)).map(|_| rng.below(n)).collect(),
            };
            let picked: Vec<u32> = (0..=rng.below(n.min(40))).map(|_| rng.below(n)).collect();
            let members = ObjectSet::from_ids(n, picked).unwrap();
            let s = SetSearch::run(outbound, &roots, &filter, &members, usize::MAX);
            assert!(!s.truncated);
            let reached: std::collections::HashMap<u32, u32> = s.members.iter().copied().collect();
            assert_eq!(
                reached.len(),
                s.members.len(),
                "case {case}: a member twice"
            );
            for m in &members {
                let (status, single) = shortest(inbound, &roots, &filter, m, usize::MAX);
                let Some(&e) = reached.get(&m) else {
                    assert_ne!(status, PathStatus::Found, "case {case}, member {m}");
                    continue;
                };
                assert_eq!(status, PathStatus::Found, "case {case}, member {m}");
                let path = s.path(e);
                assert_eq!(
                    path.len(),
                    single.len(),
                    "case {case}, member {m}: {path:?}"
                );
                assert!(roots.contains(path[0]) && *path.last().unwrap() == m);
                for w in path.windows(2) {
                    assert!(inbound.targets_of(w[1]).contains(&w[0]), "case {case}");
                    assert!(filter.allows(w[0], w[1]), "case {case}");
                }
            }
            // A limit stops the first pass; whatever is found is still a path.
            let s = SetSearch::run(outbound, &roots, &filter, &members, 3);
            for &(m, e) in &s.members {
                let path = s.path(e);
                assert!(roots.contains(path[0]) && *path.last().unwrap() == m);
            }
        }
    }

    #[test]
    fn set_paths_agree_with_each_members_path_on_random_heaps() {
        use super::{PathOptions, PathStatus, SetPathOptions, path_to_root, set_paths};
        use crate::sets::ObjectSet;
        use crate::testheap::{Rng, random_heap};
        let mut rng = Rng(0x5E70_F9A7);
        for case in 0..120 {
            let n = 1 + rng.below(80);
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let reader = DumpReader::new(&v, &built.src);
            let objects = Objects::new(&v, &reader);
            let filter = Excludes::new(objects);
            let picked: Vec<u32> = (0..v.objects).filter(|_| rng.below(3) == 0).collect();
            let set = ObjectSet::from_ids(v.objects, picked.iter().copied()).unwrap();
            let no_frames = |_: u32, _: u32| None;
            let opts = SetPathOptions {
                children: usize::MAX,
                nodes: usize::MAX,
                ..SetPathOptions::default()
            };
            let t = set_paths(&objects, &filter, true, &no_frames, &set, &opts).unwrap();
            assert!(!t.truncated && !t.more, "case {case}");
            let roots: u64 = t
                .nodes
                .iter()
                .filter(|x| x.parent.is_none())
                .map(|x| x.members)
                .sum();
            assert_eq!(roots, t.reached, "case {case}");
            let mut reached = 0;
            for &m in &picked {
                let one = path_to_root(
                    &objects,
                    &filter,
                    true,
                    &no_frames,
                    m,
                    &PathOptions::default(),
                )
                .unwrap();
                let at: Vec<_> = t.nodes.iter().filter(|x| x.object.id == m).collect();
                if one.status != PathStatus::Found {
                    assert!(at.is_empty(), "case {case}, member {m}");
                    continue;
                }
                reached += 1;
                assert_eq!(at.len(), 1, "case {case}, member {m}");
                assert!(at[0].member);
                assert_eq!(
                    at[0].depth + 1,
                    one.steps.len() as u64,
                    "case {case}, member {m}"
                );
                // Its parent refers to it, the way the filter allows.
                if let Some(p) = at[0].parent {
                    let p = t.nodes[usize::try_from(p).unwrap()].object.id;
                    assert!(v.outbound.targets_of(p).contains(&m) && filter.allows(p, m));
                    assert!(at[0].via.is_some(), "case {case}, member {m}");
                }
            }
            assert_eq!(reached, t.reached, "case {case}");
            // A node counts the members below it, itself included.
            for (i, x) in t.nodes.iter().enumerate() {
                let below: u64 = t
                    .nodes
                    .iter()
                    .filter(|c| c.parent == Some(i as u64))
                    .map(|c| c.members)
                    .sum();
                assert_eq!(
                    x.members,
                    below + u64::from(x.member),
                    "case {case}, node {i}"
                );
            }
            assert!(filter.take_error().is_none());
        }
    }

    #[test]
    fn lean_searches_match_the_reference_on_random_graphs() {
        use super::{MergedSearch, RootSet, reference, shortest};
        use crate::testheap::Rng;
        use verne_graph::{Csr, Offsets};
        use verne_hprof::GcRootKind;
        let mut rng = Rng(0x9A7B_5EED);
        for case in 0..600 {
            let n = 1 + rng.below(if case % 10 == 0 { 3000 } else { 60 });
            let (degree, targets) = random_inbound(&mut rng, n);
            let offsets = Offsets::from_degrees(&degree).unwrap();
            let g = Csr::new(offsets.view(), &targets).unwrap();
            let roots: Vec<u32> = (0..rng.below(6)).map(|_| rng.below(n)).collect();
            let entries: Vec<verne_index::GcRootEntry> = roots
                .iter()
                .map(|&object| verne_index::GcRootEntry {
                    object,
                    kind: GcRootKind::JniGlobal,
                    thread_serial: None,
                    frame: None,
                })
                .collect();
            let set = RootSet::new(&entries);
            let mut sorted = roots.clone();
            sorted.sort_unstable();
            sorted.dedup();
            for x in 0..n + 2 {
                assert_eq!(set.contains(x), sorted.contains(&x), "case {case}, {x}");
            }
            let filter = Refuse {
                every: u64::from(rng.below(4)),
                weak: (0..rng.below(3)).map(|_| rng.below(n)).collect(),
            };
            let limits: Vec<usize> = if n <= 60 {
                (1..=n as usize + 2).chain([usize::MAX]).collect()
            } else {
                vec![1, 2, 50, n as usize / 2, n as usize, usize::MAX]
            };
            for _ in 0..3 {
                // Past the last object too: no path.
                let target = rng.below(n + 1);
                for &limit in &limits {
                    assert_eq!(
                        shortest(g, &set, &filter, target, limit),
                        reference::shortest(g, &sorted, &filter, target, limit),
                        "case {case}, target {target}, limit {limit}"
                    );
                    if target >= n {
                        continue;
                    }
                    let max_paths = 1 + rng.below(4) as usize;
                    let lean = MergedSearch::run(g, &set, &filter, target, max_paths, limit);
                    let (status, truncated, paths) =
                        reference::merged(g, &sorted, &filter, target, max_paths, limit);
                    assert_eq!(
                        (lean.status, lean.truncated, lean.paths()),
                        (status, truncated, paths),
                        "case {case}, target {target}, limit {limit}, paths {max_paths}"
                    );
                }
            }
        }
    }
}

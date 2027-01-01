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
}

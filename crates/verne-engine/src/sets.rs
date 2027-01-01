//! [`ObjectSet`]: a set of object ids, the input and output of the set queries (histogram of a
//! set, retained set, immediate dominators, top consumers).
//!
//! Memory is at most `min(4 bytes x members, objects / 8 bytes)` plus constants: a sorted id
//! list while that is smaller, a bitmap over every object id otherwise. Builders switch from
//! the list to the bitmap as soon as the list would be the larger, so they never hold more.
//!
//! Iteration is in ascending id order for both forms, which is file order: passes over a set
//! read the index's per-object arrays front to back.

use verne_graph::NONE;
use verne_index::HeapView as IndexView;

use crate::objects::QueryError;

/// Whether a list of `len` ids is at most as large as a bitmap over `universe` ids.
fn list_fits(len: usize, universe: u32) -> bool {
    (len as u64).saturating_mul(32) <= u64::from(universe).max(32)
}

fn words_for(universe: u32) -> usize {
    (universe as usize).div_ceil(64)
}

/// A set of object ids below a universe (the index's object count).
#[derive(Clone, PartialEq, Eq)]
pub struct ObjectSet {
    universe: u32,
    len: u64,
    repr: Repr,
}

#[derive(Clone, PartialEq, Eq)]
enum Repr {
    /// Ascending, distinct.
    List(Vec<u32>),
    /// One bit per id, `universe.div_ceil(64)` words.
    Bits(Vec<u64>),
}

impl std::fmt::Debug for ObjectSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectSet")
            .field("universe", &self.universe)
            .field("len", &self.len)
            .field("bitmap", &self.is_bitmap())
            .finish_non_exhaustive()
    }
}

impl ObjectSet {
    /// The empty set.
    pub fn empty(universe: u32) -> Self {
        Self {
            universe,
            len: 0,
            repr: Repr::List(Vec::new()),
        }
    }

    /// The set of `ids` (in any order, repeats allowed). Fails on an id at or above `universe`.
    pub fn from_ids(universe: u32, ids: impl IntoIterator<Item = u32>) -> Result<Self, QueryError> {
        let mut b = SetBuilder::new(universe);
        for id in ids {
            b.insert(id)?;
        }
        Ok(b.finish())
    }

    /// A set from a bitmap over `universe` ids (`universe.div_ceil(64)` words; bits at or
    /// above `universe` are ignored). Becomes a list when that is smaller.
    pub(crate) fn from_words(universe: u32, mut words: Vec<u64>) -> Self {
        words.resize(words_for(universe), 0);
        let tail = universe % 64;
        if tail != 0
            && let Some(last) = words.last_mut()
        {
            *last &= (1u64 << tail) - 1;
        }
        let len: u64 = words.iter().map(|w| u64::from(w.count_ones())).sum();
        let mut set = Self {
            universe,
            len,
            repr: Repr::Bits(words),
        };
        if list_fits(usize::try_from(len).unwrap_or(usize::MAX), universe) {
            // The list is at most as large as the bitmap it replaces.
            let list: Vec<u32> = set.iter().collect();
            set.repr = Repr::List(list);
        }
        set
    }

    /// The instances of `classes` (class indexes; every class object, too, is an instance of
    /// `java.lang.Class`). With `reachable_only` and the full stage, only objects reachable
    /// from the GC roots, as the histogram counts them. One pass over every object's class,
    /// split across workers; the form (list or bitmap) is chosen up front from the histogram's
    /// counts.
    pub fn instances_of(view: &IndexView<'_>, classes: &[u32], reachable_only: bool) -> Self {
        let n = view.objects;
        let mut wanted = vec![false; view.classes.len()];
        for &c in classes {
            if let Some(w) = wanted.get_mut(c as usize) {
                *w = true;
            }
        }
        let full = view.full.as_ref().filter(|_| reachable_only);
        let expected: u64 = classes
            .iter()
            .map(|&c| match full {
                Some(f) => f.reachable_histogram.get(c as usize).map_or(0, |h| h[0]),
                None => view.histogram.instances(c),
            })
            .sum();
        let out = view.outbound;
        let member = |id: u32| {
            let s = out.offsets.start(id as usize);
            if s == out.offsets.start(id as usize + 1) {
                return false;
            }
            let class = usize::try_from(s)
                .ok()
                .and_then(|s| out.targets.get(s))
                .copied()
                .unwrap_or(NONE);
            wanted.get(class as usize).copied().unwrap_or(false)
                && full.is_none_or(|f| f.dom_pos.get(id as usize).is_some_and(|&p| p != NONE))
        };
        if list_fits(usize::try_from(expected).unwrap_or(usize::MAX), n) {
            let parts = crate::par::map_tasks(tasks_for(n), |t| {
                let (lo, hi) = task_range(n, t);
                (lo..hi).filter(|&id| member(id)).collect::<Vec<u32>>()
            });
            let mut list = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
            for p in parts {
                list.extend_from_slice(&p);
            }
            let len = list.len() as u64;
            return Self {
                universe: n,
                len,
                repr: Repr::List(list),
            };
        }
        let mut words = vec![0u64; words_for(n)];
        crate::par::for_chunks_mut(&mut words, WORDS_PER_TASK, |chunk, part| {
            let base = chunk * WORDS_PER_TASK * 64;
            for (i, w) in part.iter_mut().enumerate() {
                let lo = base + i * 64;
                let mut bits = 0u64;
                for b in 0..64 {
                    let id = u32::try_from(lo + b).unwrap_or(u32::MAX);
                    if id < n && member(id) {
                        bits |= 1 << b;
                    }
                }
                *w = bits;
            }
        });
        Self::from_words(n, words)
    }

    /// The instances of the classes whose loader is the object `loader`.
    pub fn loader_instances(view: &IndexView<'_>, loader: u32, reachable_only: bool) -> Self {
        let classes: Vec<u32> = (0..u32::try_from(view.classes.len()).unwrap_or(u32::MAX))
            .filter(|&c| class_loader(view, c) == Some(loader))
            .collect();
        Self::instances_of(view, &classes, reachable_only)
    }

    /// The objects `id` retains: its dominator subtree (needs the full stage; empty when `id`
    /// is unreachable).
    pub fn dominated_by(view: &IndexView<'_>, id: u32) -> Result<Self, QueryError> {
        let full = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
        if id >= view.objects {
            return Err(QueryError::NoObject(id));
        }
        Self::from_ids(view.objects, full.retained_set(id).iter().copied())
    }

    /// Members.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Ids are below this.
    pub fn universe(&self) -> u32 {
        self.universe
    }

    /// Whether the set is held as a bitmap (else as a sorted list).
    pub fn is_bitmap(&self) -> bool {
        matches!(self.repr, Repr::Bits(_))
    }

    /// Bytes the set holds.
    pub fn memory_bytes(&self) -> usize {
        match &self.repr {
            Repr::List(l) => l.len() * 4,
            Repr::Bits(w) => w.len() * 8,
        }
    }

    pub fn contains(&self, id: u32) -> bool {
        match &self.repr {
            Repr::List(l) => l.binary_search(&id).is_ok(),
            Repr::Bits(w) => w
                .get(id as usize / 64)
                .is_some_and(|x| x >> (id % 64) & 1 == 1),
        }
    }

    /// Members in ascending order.
    pub fn iter(&self) -> Iter<'_> {
        self.range(0, self.universe)
    }

    /// Members in `lo..hi`, ascending.
    pub fn range(&self, lo: u32, hi: u32) -> Iter<'_> {
        let hi = hi.min(self.universe);
        let lo = lo.min(hi);
        match &self.repr {
            Repr::List(l) => {
                let a = l.partition_point(|&x| x < lo);
                let b = l.partition_point(|&x| x < hi);
                Iter::List(l.get(a..b).unwrap_or_default().iter())
            }
            Repr::Bits(w) => {
                let first = lo as usize / 64;
                let mut cur = w.get(first).copied().unwrap_or(0);
                cur &= u64::MAX.checked_shl(lo % 64).unwrap_or(0);
                Iter::Bits {
                    words: w,
                    word: first,
                    cur,
                    hi,
                }
            }
        }
    }

    /// The members, split into `tasks` id ranges of about equal size, handed to `f` on the
    /// workers; results in range order.
    pub(crate) fn map_ranges<R, F>(&self, f: F) -> Vec<R>
    where
        R: Send,
        F: Fn(Iter<'_>) -> R + Sync + Send,
    {
        let n = self.universe;
        crate::par::map_tasks(tasks_for(n), |t| {
            let (lo, hi) = task_range(n, t);
            f(self.range(lo, hi))
        })
    }

    /// Shallow bytes of the members added up.
    pub fn shallow_bytes(&self, view: &IndexView<'_>) -> u64 {
        self.map_ranges(|it| it.map(|id| view.shallow_of(id).unwrap_or(0)).sum::<u64>())
            .into_iter()
            .sum()
    }

    /// Members `offset..offset + limit` in listing order: largest retained size first (then
    /// ascending id) with the full stage, ascending id otherwise. Each worker keeps its best
    /// `offset + limit`.
    pub fn page(&self, view: &IndexView<'_>, offset: u64, limit: usize) -> Vec<u32> {
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        let keep = skip.saturating_add(limit);
        let Some(f) = view.full.as_ref() else {
            return self.iter().skip(skip).take(limit).collect();
        };
        let parts = self.map_ranges(|it| {
            let mut best = std::collections::BinaryHeap::new();
            for id in it {
                let r = f.retained.get(id as usize).copied().unwrap_or(0);
                best.push(std::cmp::Reverse((r, std::cmp::Reverse(id))));
                if best.len() > keep {
                    best.pop();
                }
            }
            best
        });
        let mut all: Vec<(u64, u32)> = parts
            .into_iter()
            .flat_map(|b| {
                b.into_iter()
                    .map(|std::cmp::Reverse((r, std::cmp::Reverse(id)))| (r, id))
            })
            .collect();
        all.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        all.into_iter()
            .skip(skip)
            .take(limit)
            .map(|e| e.1)
            .collect()
    }

    /// The union of two sets over the same universe.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut b = SetBuilder::new(self.universe.max(other.universe));
        b.extend_set(self);
        b.extend_set(other);
        b.finish()
    }
}

/// The loader of class `class`: the object its class object refers to as its loader.
pub(crate) fn class_loader(view: &IndexView<'_>, class: u32) -> Option<u32> {
    let c = view.classes.get(class)?;
    // Class object edges (verne-index pass 2): `java.lang.Class`, the superclass if it
    // resolved, the loader (always), then statics.
    let at = 1 + usize::from(c.super_address != 0 && c.super_index.is_some());
    view.outbound_of(class).get(at).copied()
}

impl<'s> IntoIterator for &'s ObjectSet {
    type Item = u32;
    type IntoIter = Iter<'s>;

    fn into_iter(self) -> Iter<'s> {
        self.iter()
    }
}

/// Bitmap words per task of the bitmap builders (2^20 ids).
const WORDS_PER_TASK: usize = 1 << 14;

fn tasks_for(n: u32) -> usize {
    (crate::par::workers() * 4).clamp(1, (n as usize / (1 << 16)).max(1))
}

/// The id range of task `t` of [`tasks_for`]`(n)`, aligned to 64 ids.
fn task_range(n: u32, t: usize) -> (u32, u32) {
    let tasks = tasks_for(n) as u64;
    let per = u64::from(n).div_ceil(tasks).div_ceil(64) * 64;
    let lo = (t as u64 * per).min(u64::from(n));
    let hi = (lo + per).min(u64::from(n));
    (
        u32::try_from(lo).unwrap_or(n),
        u32::try_from(hi).unwrap_or(n),
    )
}

/// Members of an [`ObjectSet`] in ascending order.
#[derive(Debug, Clone)]
pub enum Iter<'s> {
    #[doc(hidden)]
    List(std::slice::Iter<'s, u32>),
    #[doc(hidden)]
    Bits {
        words: &'s [u64],
        word: usize,
        cur: u64,
        hi: u32,
    },
}

impl Iterator for Iter<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        match self {
            Self::List(it) => it.next().copied(),
            Self::Bits {
                words,
                word,
                cur,
                hi,
            } => loop {
                if *cur != 0 {
                    let b = cur.trailing_zeros();
                    *cur &= *cur - 1;
                    let id = u32::try_from(*word * 64).unwrap_or(u32::MAX) + b;
                    return (id < *hi).then_some(id);
                }
                *word += 1;
                if *word * 64 >= *hi as usize {
                    return None;
                }
                *cur = words.get(*word).copied().unwrap_or(0);
            },
        }
    }
}

/// Builds an [`ObjectSet`] one id at a time, within its memory bound: a list (unsorted, with
/// repeats) until it would outgrow the bitmap, then the bitmap.
#[derive(Debug)]
pub struct SetBuilder {
    universe: u32,
    list: Vec<u32>,
    bits: Option<Vec<u64>>,
}

impl SetBuilder {
    pub fn new(universe: u32) -> Self {
        Self {
            universe,
            list: Vec::new(),
            bits: None,
        }
    }

    /// Adds `id`; fails when it is at or above the universe.
    pub fn insert(&mut self, id: u32) -> Result<(), QueryError> {
        if id >= self.universe {
            return Err(QueryError::NoObject(id));
        }
        if let Some(w) = &mut self.bits {
            set_bit(w, id);
            return Ok(());
        }
        self.list.push(id);
        if !list_fits(self.list.len(), self.universe) {
            self.list.sort_unstable();
            self.list.dedup();
            if !list_fits(self.list.len() * 2, self.universe) {
                let mut w = vec![0u64; words_for(self.universe)];
                for &x in &self.list {
                    set_bit(&mut w, x);
                }
                self.list = Vec::new();
                self.bits = Some(w);
            }
        }
        Ok(())
    }

    /// Adds every member of `set` (ids at or above the universe are left out).
    pub fn extend_set(&mut self, set: &ObjectSet) {
        for id in set {
            if self.insert(id).is_err() {
                break;
            }
        }
    }

    pub fn finish(mut self) -> ObjectSet {
        if let Some(w) = self.bits {
            return ObjectSet::from_words(self.universe, w);
        }
        self.list.sort_unstable();
        self.list.dedup();
        let len = self.list.len() as u64;
        ObjectSet {
            universe: self.universe,
            len,
            repr: Repr::List(self.list),
        }
    }
}

pub(crate) fn set_bit(words: &mut [u64], i: u32) {
    if let Some(w) = words.get_mut(i as usize / 64) {
        *w |= 1 << (i % 64);
    }
}

pub(crate) fn get_bit(words: &[u64], i: u32) -> bool {
    words
        .get(i as usize / 64)
        .is_some_and(|w| w >> (i % 64) & 1 == 1)
}

/// Sets bits `lo..hi`.
pub(crate) fn set_range(words: &mut [u64], lo: u32, hi: u32) {
    if lo >= hi {
        return;
    }
    let (a, b) = (lo as usize / 64, (hi as usize - 1) / 64);
    let first = u64::MAX << (lo % 64);
    let last = u64::MAX >> (63 - (hi - 1) % 64);
    if a == b {
        if let Some(w) = words.get_mut(a) {
            *w |= first & last;
        }
        return;
    }
    if let Some(w) = words.get_mut(a) {
        *w |= first;
    }
    for w in words.get_mut(a + 1..b).unwrap_or_default() {
        *w = u64::MAX;
    }
    if let Some(w) = words.get_mut(b) {
        *w |= last;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::collections::BTreeSet;

    use super::{ObjectSet, SetBuilder, list_fits};
    use crate::instances::classes_named;
    use crate::testheap::{C_OBJECT, Rng, TestHeap};

    /// Memory stays within `min(4 x members, universe / 8)` plus a word.
    fn within_bound(s: &ObjectSet) {
        let list = usize::try_from(s.len()).unwrap() * 4;
        let bits = (s.universe() as usize).div_ceil(64) * 8;
        assert!(s.memory_bytes() <= list.min(bits) + 8, "{s:?}");
    }

    #[test]
    fn sets_agree_with_a_btreeset_in_both_forms() {
        let mut rng = Rng(0x5E75_EED5);
        for case in 0..300 {
            let universe = 1 + rng.below(if case % 5 == 0 { 5000 } else { 300 });
            let count = rng.below(if case % 3 == 0 { universe } else { 20 }) as usize;
            let ids: Vec<u32> = (0..count).map(|_| rng.below(universe)).collect();
            let want: BTreeSet<u32> = ids.iter().copied().collect();
            let s = ObjectSet::from_ids(universe, ids.iter().copied()).unwrap();
            assert_eq!(s.len(), want.len() as u64);
            assert_eq!(
                s.iter().collect::<Vec<_>>(),
                want.iter().copied().collect::<Vec<_>>()
            );
            assert_eq!(
                s.is_bitmap(),
                !list_fits(want.len(), universe),
                "case {case}"
            );
            within_bound(&s);
            for _ in 0..20 {
                let x = rng.below(universe + 3);
                assert_eq!(s.contains(x), want.contains(&x));
                let (a, b) = (rng.below(universe + 1), rng.below(universe + 1));
                let (lo, hi) = (a.min(b), a.max(b));
                let got: Vec<u32> = s.range(lo, hi).collect();
                let exp: Vec<u32> = want.range(lo..hi).copied().collect();
                assert_eq!(got, exp, "case {case}, range {lo}..{hi}");
            }
            let other = ObjectSet::from_ids(universe, (0..universe).step_by(7)).unwrap();
            let u = s.union(&other);
            let both: BTreeSet<u32> = want
                .iter()
                .copied()
                .chain((0..universe).step_by(7))
                .collect();
            assert_eq!(u.iter().collect::<BTreeSet<_>>(), both);
            within_bound(&u);
        }
    }

    #[test]
    fn builder_rejects_ids_outside_the_universe() {
        let mut b = SetBuilder::new(10);
        b.insert(9).unwrap();
        assert!(b.insert(10).is_err());
        let s = b.finish();
        assert_eq!(s.iter().collect::<Vec<_>>(), [9]);
        let e = ObjectSet::empty(10);
        assert!(e.is_empty());
        assert_eq!(e.iter().count(), 0);
        assert!(ObjectSet::from_ids(5, [1, 7]).is_err());
    }

    #[test]
    fn instances_of_classes_subclasses_loaders_and_subtrees() {
        let mut h = TestHeap::new();
        let base = h.class("com.example.Base", C_OBJECT, &["next"]);
        let leaf = h.class("com.example.Leaf", base, &["next"]);
        let other = h.class("com.example.Other", C_OBJECT, &[]);
        let loader_class = h.class("com.example.Loader", crate::testheap::C_LOADER, &[]);
        let loader = h.object(loader_class, &[0]);
        h.root(verne_hprof::GcRootKind::JniGlobal, loader);
        h.set_loader(other, loader);
        let o1 = h.object(other, &[]);
        let o2 = h.object(other, &[]);
        let l1 = h.object(leaf, &[o1, 0]);
        let b1 = h.object(base, &[l1]);
        let lost = h.object(base, &[o2]);
        h.root(verne_hprof::GcRootKind::JniGlobal, b1);
        let built = h.build();
        let v = built.view();
        let ids = |addrs: &[u64]| addrs.iter().map(|&a| built.id(a)).collect::<Vec<u32>>();

        let bases = ObjectSet::instances_of(&v, &[built.class(base)], false);
        assert_eq!(bases.iter().collect::<Vec<_>>(), sorted(ids(&[b1, lost])));
        let reachable = ObjectSet::instances_of(&v, &[built.class(base)], true);
        assert_eq!(reachable.iter().collect::<Vec<_>>(), ids(&[b1]));
        // The graph stage knows no reachability.
        let g = built.graph_view();
        assert_eq!(
            ObjectSet::instances_of(&g, &[built.class(base)], true),
            bases
        );
        let with_subclasses = classes_named(&v, "com.example.Base", true);
        let all = ObjectSet::instances_of(&v, &with_subclasses, false);
        assert_eq!(all.iter().collect::<Vec<_>>(), sorted(ids(&[b1, lost, l1])));
        assert_eq!(
            all.shallow_bytes(&v),
            ids(&[b1, lost, l1])
                .iter()
                .map(|&i| v.shallow_of(i).unwrap())
                .sum::<u64>()
        );

        let by_loader = ObjectSet::loader_instances(&v, built.id(loader), false);
        assert_eq!(by_loader.iter().collect::<Vec<_>>(), sorted(ids(&[o1, o2])));

        // The class `Other` (not a bootstrap class, so no sticky-class root) is held only
        // through its instances.
        let sub = ObjectSet::dominated_by(&v, built.id(b1)).unwrap();
        assert_eq!(
            sub.iter().collect::<Vec<_>>(),
            sorted(ids(&[b1, l1, o1, other]))
        );
        assert!(ObjectSet::dominated_by(&g, built.id(b1)).is_err());
        assert!(
            ObjectSet::dominated_by(&v, built.id(lost))
                .unwrap()
                .is_empty()
        );
        assert!(ObjectSet::instances_of(&v, &[], false).is_empty());
    }

    fn sorted(mut v: Vec<u32>) -> Vec<u32> {
        v.sort_unstable();
        v
    }
}

//! The retained set of a set of objects (Eclipse MAT's "Show Retained Set" and "Calculate
//! Precise Retained Size"): the objects that would become unreachable if every member were
//! removed, that is the reachable objects every path from a GC root to which enters the set
//! (thread-scoped roots are edges from their thread object, as the index models them).
//!
//! MAT marks the whole heap from the roots without entering the set. This walks only the part
//! of the heap the set reaches, in three steps over dominator-tree positions:
//!
//! 1. **Dominated**: the subtrees of the members (contiguous position ranges). Everything a
//!    member dominates is retained, whatever else refers to it.
//! 2. **Candidates**: what the dominated objects reach outside them, following references
//!    (but not into dominated objects). An object neither dominated nor a candidate is not
//!    reached from the set, so it stays alive.
//! 3. **Alive candidates**: a candidate is alive when it is a GC root or a reachable object
//!    outside both groups refers to it (the inbound references), and then so is every
//!    candidate it reaches. No path from a root avoiding the set can pass through a dominated
//!    object, so this finds every candidate that stays alive.
//!
//! The retained set is the dominated objects and the candidates left dead. Work is bounded by
//! the references of the dominated objects and the candidates and the inbound references of
//! the candidates (a search stops at the first live referrer).
//!
//! Memory: four bitmaps of one bit per object (dominated, candidate, alive, and the result's
//! ids when it is large) and a stack of at most the candidates.

use verne_graph::{Csr, NONE};
use verne_index::HeapView as IndexView;

use crate::objects::QueryError;
use crate::sets::{ObjectSet, get_bit, set_bit, set_range};

/// The retained set of a set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSet {
    /// The objects the set retains (its reachable members among them).
    pub objects: ObjectSet,
    /// Their shallow bytes: the set's precise retained size.
    pub bytes: u64,
    /// Members of the set, and those reachable from the GC roots.
    pub members: u64,
    pub reachable_members: u64,
    /// The lower bound for comparison: the retained sizes of the members that no other member
    /// dominates, added up.
    pub lower_bound_bytes: u64,
}

/// The dominator arrays the walk needs, indexed by object id (`dom_order` by position).
#[derive(Debug, Clone, Copy)]
struct Tree<'a> {
    outbound: Csr<'a>,
    inbound: Csr<'a>,
    dom_pos: &'a [u32],
    dom_order: &'a [u32],
    subtree: &'a [u32],
    retained: &'a [u64],
}

impl Tree<'_> {
    fn pos(&self, id: u32) -> u32 {
        self.dom_pos.get(id as usize).copied().unwrap_or(NONE)
    }

    fn end(&self, id: u32, p: u32) -> u32 {
        let n = u32::try_from(self.dom_order.len()).unwrap_or(u32::MAX);
        p.saturating_add(self.subtree.get(id as usize).copied().unwrap_or(1))
            .min(n)
    }
}

/// Calls `f` with each set bit, ascending.
fn each_bit(words: &[u64], mut f: impl FnMut(u32)) {
    for (w, &bits) in words.iter().enumerate() {
        let mut b = bits;
        let base = u32::try_from(w * 64).unwrap_or(u32::MAX);
        while b != 0 {
            f(base + b.trailing_zeros());
            b &= b - 1;
        }
    }
}

/// The retained positions of the members at `members` (positions, ascending): dominated
/// objects and dead candidates, as bits over positions, and the top of the subtree that holds
/// them all when there is one. `is_root` says which objects are GC roots.
fn retained_positions(
    t: Tree<'_>,
    members: &[u64],
    is_root: impl Fn(u32) -> bool,
) -> (Vec<u64>, Option<u32>) {
    let words = members.len();
    // 1. The members' subtrees.
    let mut dominated = vec![0u64; words];
    let mut cover = 0u32;
    let mut subtrees = 0u64;
    let mut top = None;
    each_bit(members, |p| {
        if p < cover {
            return;
        }
        let Some(&v) = t.dom_order.get(p as usize) else {
            return;
        };
        cover = t.end(v, p);
        set_range(&mut dominated, p, cover);
        subtrees += 1;
        top = Some(v);
    });
    // One subtree holds every member (a single object, or an object and things it dominates):
    // it is the whole answer. A path from a root to anything outside it avoids its top (which
    // does not dominate that object), so it never enters the subtree and meets no member.
    if subtrees <= 1 {
        return (dominated, top);
    }
    // 2. What they reach outside.
    let mut candidate = vec![0u64; words];
    let mut stack: Vec<u32> = Vec::new();
    let reach = |u: u32, candidate: &mut Vec<u64>, stack: &mut Vec<u32>| {
        for &w in t.outbound.targets_of(u) {
            let q = t.pos(w);
            if q != NONE && !get_bit(&dominated, q) && !get_bit(candidate, q) {
                set_bit(candidate, q);
                stack.push(w);
            }
        }
    };
    // The references out of the dominated objects, split across the workers: each task lists
    // the referents outside the dominated part found from its positions (most references of
    // a dominated object stay inside). Then in task order, as one walk would find them.
    let leaving = crate::par::map_tasks(words.div_ceil(SWEEP_WORDS), |task| {
        let lo = task * SWEEP_WORDS;
        let part = dominated.get(lo..(lo + SWEEP_WORDS).min(words));
        let base = u32::try_from(lo * 64).unwrap_or(u32::MAX);
        let mut out = Vec::new();
        each_bit(part.unwrap_or_default(), |k| {
            if let Some(&u) = t.dom_order.get(base.saturating_add(k) as usize) {
                for &w in t.outbound.targets_of(u) {
                    let q = t.pos(w);
                    if q != NONE && !get_bit(&dominated, q) {
                        out.push(w);
                    }
                }
            }
        });
        out
    });
    for w in leaving.into_iter().flatten() {
        let q = t.pos(w);
        if !get_bit(&candidate, q) {
            set_bit(&mut candidate, q);
            stack.push(w);
        }
    }
    while let Some(u) = stack.pop() {
        reach(u, &mut candidate, &mut stack);
    }
    // 3. Candidates kept alive from outside, and what they reach.
    let mut alive = vec![0u64; words];
    let outside = |u: u32| {
        let q = t.pos(u);
        q != NONE && !get_bit(&dominated, q) && !get_bit(&candidate, q)
    };
    each_bit(&candidate, |p| {
        let Some(&x) = t.dom_order.get(p as usize) else {
            return;
        };
        if get_bit(&alive, p)
            || !(is_root(x) || t.inbound.targets_of(x).iter().any(|&u| outside(u)))
        {
            return;
        }
        set_bit(&mut alive, p);
        stack.push(x);
        while let Some(u) = stack.pop() {
            for &w in t.outbound.targets_of(u) {
                let q = t.pos(w);
                if q != NONE && get_bit(&candidate, q) && !get_bit(&alive, q) {
                    set_bit(&mut alive, q);
                    stack.push(w);
                }
            }
        }
    });
    drop(stack);
    // Retained: dominated, or a candidate left dead.
    for ((d, c), a) in dominated.iter_mut().zip(&candidate).zip(&alive) {
        *d |= c & !a;
    }
    (dominated, None)
}

/// Words of the dominated positions per task of the sweep of their references.
const SWEEP_WORDS: usize = if cfg!(test) { 1 } else { 1 << 12 };

/// Words of the id bitmap per task of [`ids_of_positions`].
const ID_WORDS_PER_TASK: usize = if cfg!(test) { 1 } else { 1 << 12 };

/// The ids at the set bits of `positions` (bits over dominator-tree positions), as bits over
/// `objects` ids, and their shallow bytes. One pass over ids, split across the workers: each
/// task reads its ids' positions and shallow sizes in order and tests their bits (one bit per
/// reachable object, a few megabytes), and writes only its own words.
fn ids_of_positions(
    view: &IndexView<'_>,
    dom_pos: &[u32],
    positions: &[u64],
    shallow: bool,
) -> (Vec<u64>, u64) {
    let n = view.objects as usize;
    let mut ids = vec![0u64; n.div_ceil(64)];
    crate::par::for_chunks_mut(&mut ids, ID_WORDS_PER_TASK, |chunk, part| {
        let base = chunk * ID_WORDS_PER_TASK * 64;
        let hi = (base + part.len() * 64).min(n);
        for (i, &p) in (base..hi).zip(dom_pos.get(base..hi).unwrap_or_default()) {
            if p != NONE && get_bit(positions, p) {
                let k = i - base;
                if let Some(w) = part.get_mut(k / 64) {
                    *w |= 1 << (k % 64);
                }
            }
        }
    });
    if !shallow {
        return (ids, 0);
    }
    let tasks = ids.len().div_ceil(ID_WORDS_PER_TASK);
    let bytes = crate::par::map_tasks(tasks, |t| {
        let lo = t * ID_WORDS_PER_TASK;
        let words = ids.get(lo..(lo + ID_WORDS_PER_TASK).min(ids.len()));
        let mut sum = 0u64;
        each_bit(words.unwrap_or_default(), |k| {
            let id = u32::try_from(lo * 64).unwrap_or(u32::MAX).saturating_add(k);
            sum += view.shallow_of(id).unwrap_or(0);
        });
        sum
    })
    .into_iter()
    .sum();
    (ids, bytes)
}

/// The members' positions in the dominator-tree order as bits, and how many are reachable.
fn member_positions(set: &ObjectSet, dom_pos: &[u32], reachable: usize) -> (Vec<u64>, u64) {
    let mut words = vec![0u64; reachable.div_ceil(64)];
    let mut n = 0u64;
    for id in set {
        let p = dom_pos.get(id as usize).copied().unwrap_or(NONE);
        if p != NONE {
            set_bit(&mut words, p);
            n += 1;
        }
    }
    (words, n)
}

/// The retained set of `set` (needs the full stage).
pub fn retained_set_of(view: &IndexView<'_>, set: &ObjectSet) -> Result<RetainedSet, QueryError> {
    let f = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let t = Tree {
        outbound: view.outbound,
        inbound: f.inbound,
        dom_pos: f.dom_pos,
        dom_order: f.dom_order,
        subtree: f.subtree,
        retained: f.retained,
    };
    let (members, reachable_members) = member_positions(set, f.dom_pos, f.dom_order.len());
    let lower_bound_bytes = lower_bound(t, &members);
    // Roots: sorted ids of the root entries (one per root record, thousands).
    let mut roots = view.roots.object_ids();
    roots.sort_unstable();
    let (retained, top) = retained_positions(t, &members, |x| roots.binary_search(&x).is_ok());
    drop(members);
    // One subtree: its shallow bytes are the top's stored retained size.
    let (ids, summed) = ids_of_positions(view, f.dom_pos, &retained, top.is_none());
    let bytes = top.map_or(summed, |v| f.retained.get(v as usize).copied().unwrap_or(0));
    drop(retained);
    Ok(RetainedSet {
        objects: ObjectSet::from_words(view.objects, ids),
        bytes,
        members: set.len(),
        reachable_members,
        lower_bound_bytes,
    })
}

/// The retained sizes of the members no other member dominates: members in position order,
/// each skipping the subtree of the last one counted.
fn lower_bound(t: Tree<'_>, members: &[u64]) -> u64 {
    let mut cover = 0u32;
    let mut sum = 0u64;
    each_bit(members, |p| {
        if p < cover {
            return;
        }
        let Some(&v) = t.dom_order.get(p as usize) else {
            return;
        };
        cover = t.end(v, p);
        sum += t.retained.get(v as usize).copied().unwrap_or(0);
    });
    sum
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::collections::BTreeSet;

    use verne_graph::NONE;
    use verne_index::HeapView;

    use super::retained_set_of;
    use crate::sets::{ObjectSet, set_range};
    use crate::testheap::{Rng, random_heap};

    /// Objects reachable from the roots without entering `avoid`.
    fn reach(v: &HeapView<'_>, avoid: &BTreeSet<u32>) -> BTreeSet<u32> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<u32> = v.roots.entries.iter().map(|r| r.object).collect();
        while let Some(u) = stack.pop() {
            if avoid.contains(&u) || !seen.insert(u) {
                continue;
            }
            stack.extend_from_slice(v.outbound_of(u));
        }
        seen
    }

    #[test]
    fn retained_sets_match_brute_force_on_random_heaps() {
        let mut rng = Rng(0x7E7A_1AED);
        for case in 0..400 {
            let n = 1 + rng.below(if case % 10 == 0 { 150 } else { 25 });
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let all = reach(&v, &BTreeSet::new());
            let k = rng.below(4);
            let members: BTreeSet<u32> = (0..v.objects)
                .filter(|_| k > 0 && rng.below(k * 3) == 0)
                .collect();
            let set = ObjectSet::from_ids(v.objects, members.iter().copied()).unwrap();
            let got = retained_set_of(&v, &set).unwrap();
            let left = reach(&v, &members);
            let want: BTreeSet<u32> = all.difference(&left).copied().collect();
            assert_eq!(
                got.objects.iter().collect::<BTreeSet<_>>(),
                want,
                "case {case}"
            );
            let bytes: u64 = want.iter().map(|&i| v.shallow_of(i).unwrap()).sum();
            assert_eq!(got.bytes, bytes, "case {case}");
            assert!(got.bytes >= got.lower_bound_bytes, "case {case}");
            let reachable: Vec<u32> = members
                .iter()
                .copied()
                .filter(|&m| f.is_reachable(m))
                .collect();
            assert_eq!(got.reachable_members, reachable.len() as u64);
            assert!(reachable.iter().all(|&m| got.objects.contains(m)));
            // One object: its dominator subtree and stored retained size.
            let x = rng.below(v.objects);
            let one = retained_set_of(&v, &ObjectSet::from_ids(v.objects, [x]).unwrap()).unwrap();
            let sub: BTreeSet<u32> = f.retained_set(x).iter().copied().collect();
            assert_eq!(
                one.objects.iter().collect::<BTreeSet<_>>(),
                sub,
                "case {case}"
            );
            assert_eq!(one.bytes, f.retained[x as usize]);
            assert_eq!(one.lower_bound_bytes, f.retained[x as usize]);
        }
    }

    /// The ids and bytes of retained positions as the first version found them: one bit at a
    /// time, in position order.
    fn ids_by_positions(v: &HeapView<'_>, positions: &[u64]) -> (Vec<u64>, u64) {
        let f = v.full.as_ref().unwrap();
        let mut ids = vec![0u64; (v.objects as usize).div_ceil(64)];
        let mut bytes = 0u64;
        super::each_bit(positions, |p| {
            if let Some(&id) = f.dom_order.get(p as usize) {
                crate::sets::set_bit(&mut ids, id);
                bytes += v.shallow_of(id).unwrap_or(0);
            }
        });
        (ids, bytes)
    }

    #[test]
    fn ids_of_positions_match_the_reference() {
        let mut rng = Rng(0x0001_D50F_B175);
        for case in 0..300 {
            let n = 1 + rng.below(if case % 10 == 0 { 3000 } else { 90 });
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let k = 1 + rng.below(4);
            let mut positions = vec![0u64; f.dom_order.len().div_ceil(64)];
            for p in 0..u32::try_from(f.dom_order.len()).unwrap() {
                if rng.below(k) == 0 {
                    crate::sets::set_bit(&mut positions, p);
                }
            }
            let want = ids_by_positions(&v, &positions);
            assert_eq!(
                super::ids_of_positions(&v, f.dom_pos, &positions, true),
                want,
                "case {case}"
            );
            assert_eq!(
                super::ids_of_positions(&v, f.dom_pos, &positions, false).0,
                want.0
            );
        }
    }

    #[test]
    fn empty_and_unreachable_sets_retain_nothing() {
        let mut rng = Rng(7);
        let (h, _) = random_heap(&mut rng, 40);
        let built = h.build();
        let v = built.view();
        let f = v.full.as_ref().unwrap();
        let e = retained_set_of(&v, &ObjectSet::empty(v.objects)).unwrap();
        assert_eq!((e.objects.len(), e.bytes, e.members), (0, 0, 0));
        let lost: Vec<u32> = (0..v.objects)
            .filter(|&i| f.dom_pos[i as usize] == NONE)
            .collect();
        let s = ObjectSet::from_ids(v.objects, lost.iter().copied()).unwrap();
        let r = retained_set_of(&v, &s).unwrap();
        assert_eq!((r.objects.len(), r.bytes, r.reachable_members), (0, 0, 0));
        assert!(retained_set_of(&built.graph_view(), &s).is_err());
    }

    #[test]
    fn set_range_sets_exactly_the_range() {
        for lo in 0..130u32 {
            for hi in lo..140 {
                let mut w = vec![0u64; 3];
                set_range(&mut w, lo, hi);
                for i in 0..192u32 {
                    assert_eq!(
                        crate::sets::get_bit(&w, i),
                        i >= lo && i < hi,
                        "{lo}..{hi} at {i}"
                    );
                }
            }
        }
    }
}

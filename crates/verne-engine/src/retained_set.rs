//! The retained set of a set of objects (Eclipse MAT's "Show Retained Set" and "Calculate
//! Precise Retained Size"): the objects that would become unreachable if every member were
//! removed, that is the reachable objects every path from a GC root to which enters the set
//! (thread-scoped roots are edges from their thread object, as the index models them).
//!
//! # Structure
//!
//! Let `S` be the members, `D` the union of their dominator subtrees (everything in `D` is
//! retained, whatever else refers to it), and `A` the objects that strictly dominate a member
//! no other member dominates (the virtual root among them). Call an object `c` outside `D` a
//! *top* when its immediate dominator is in `A`.
//!
//! 1. An object outside `D` is retained exactly when its nearest dominator-or-self that is a
//!    top is retained, so the answer is `D` plus whole dominator subtrees of dead tops. (If `x`
//!    is retained, outside `D`, and `d = idom(x)` is not, a member lies on a simple path from
//!    `d` to `x`, and `d` must dominate that member, or a path to `x` would avoid `d`; so `d`
//!    is in `A`.)
//! 2. Every reference leaving `D`, a top's subtree, or a top in `A`, points at a top or into
//!    `D`: liveness travels from top to top.
//! 3. A top is alive exactly when it is a GC root or has a live referrer that is not a member.
//!    Dead tops are the greatest fixpoint (tops that only keep each other alive are dead), so
//!    the candidates below are explored optimistically.
//!
//! # The walk
//!
//! Three steps over dominator-tree positions, each split across the workers:
//!
//! 1. **Dominated**: the members' subtrees (contiguous position ranges). When one subtree
//!    holds every member it is the whole answer: a path from a root to anything outside it
//!    avoids its top, so it never enters the subtree and meets no member.
//! 2. **Candidates**: what the dominated objects reach outside them, following references but
//!    not into dominated objects and not into or past GC roots (a parallel mark from the
//!    references leaving the subtrees). A root outside `D` is not a member, so it is alive,
//!    and so is everything it reaches without entering `D` (no path from a root into `D`
//!    avoids the set): those objects cannot be retained, and the walk does not look at them.
//!    Almost every object refers to its class, a sticky-class root, so this cut keeps the
//!    walk to the part of the heap that can die with the set.
//! 3. **Alive candidates**: a candidate is alive when a reachable object that is neither
//!    dominated nor a candidate refers to it (such an object is alive: it is either not
//!    reached from `D` at all, or reached from it only through a root), and then so is every
//!    candidate it reaches (a parallel mark over the candidates from those). No path from a
//!    root avoiding the set passes through a dominated object, so this finds every candidate
//!    that stays alive; the rest are retained.
//!
//! Other "known alive" tests were weighed and left out: a non-top outside `D` shares its
//! immediate dominator's fate, and a live object outside `A` and `D` keeps its whole subtree
//! alive, but both need `A` (the members' dominator chains) and neither spares reading the
//! references that leave those subtrees, which is the walk's cost.
//!
//! # The mark
//!
//! For some sets the part of the heap that can die with them is most of it. When the walk's
//! work (objects followed, references followed or inspected) passes its budget
//! ([`walk_budget`]), it stops and the answer is computed as MAT does: mark everything
//! reachable from the GC roots without entering `D` (marked from the start), in parallel; the
//! retained set is `D` and the reachable objects left unmarked. When `D` holds most of the
//! heap the mark runs without a walk.
//!
//! Memory: the members' positions (a bit per reachable object), then the subtrees (another),
//! then for the walk two more (candidates, alive) and the references leaving `D` and the
//! candidates with a live referrer (each bounded by the budget); for the mark one bit per
//! object (the mark, turned into the result in place). Both: the workers' stacks, and the
//! result's ids, a bit per object unless the result is small.

use std::sync::atomic::{AtomicU64, Ordering};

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

impl<'a> Tree<'a> {
    fn of(view: &IndexView<'a>) -> Option<Self> {
        let f = view.full.as_ref()?;
        Some(Tree {
            outbound: view.outbound,
            inbound: f.inbound,
            dom_pos: f.dom_pos,
            dom_order: f.dom_order,
            subtree: f.subtree,
            retained: f.retained,
        })
    }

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

/// The walk's budget: work (objects followed, references followed or inspected) it may do
/// before it gives up for the mark, given the reachable objects outside the subtrees (what the
/// mark visits). Measured on the sample dump (46 million objects, 16 threads), a unit of the
/// walk's work and an object of the mark cost about the same, so the walk gets half of the
/// mark's objects: a walk that gives up costs at most half of the mark again. `None` when the
/// subtrees hold more than half the reachable objects: then the sweep of their references
/// that starts the walk costs more than the mark of the rest.
fn walk_budget(reachable: u64, dominated: u64) -> Option<u64> {
    let rest = reachable.saturating_sub(dominated);
    (rest >= dominated).then_some(rest / 2)
}

/// The members' subtrees: bits over positions.
struct Subtrees {
    dominated: Vec<u64>,
    /// How many (members no other member dominates), and the objects they hold.
    count: u64,
    objects: u64,
    /// Their stored retained sizes, added up.
    retained_bytes: u64,
}

/// Words of the member positions per task of [`subtrees_of`].
const SUBTREE_WORDS: usize = if cfg!(test) { 1 } else { 1 << 12 };

/// The subtrees of the members at `members` (positions): members in position order, each
/// skipping the subtree of the last one counted. In two passes split across the workers, by
/// position ranges: first each range's end of its last subtree counted from the range alone,
/// which gives what the ranges before cover of each range (subtrees nest, so one that starts
/// inside a covered part ends inside it); then each range's subtrees past that.
fn subtrees_of(t: Tree<'_>, members: &[u64]) -> Subtrees {
    let words = members.len();
    let tasks = words.div_ceil(SUBTREE_WORDS);
    // Calls `f(position, top, end)` for each subtree counted in task `task`'s range past
    // `cover`; returns the end of the last.
    let each = |task: usize, mut cover: u32, f: &mut dyn FnMut(u32, u32, u32)| {
        let lo = task * SUBTREE_WORDS;
        let part = members.get(lo..(lo + SUBTREE_WORDS).min(words));
        let base = u32::try_from(lo * 64).unwrap_or(u32::MAX);
        each_bit(part.unwrap_or_default(), |k| {
            let p = base.saturating_add(k);
            if p < cover {
                return;
            }
            let Some(&v) = t.dom_order.get(p as usize) else {
                return;
            };
            cover = t.end(v, p);
            f(p, v, cover);
        });
        cover
    };
    let ends = crate::par::map_tasks(tasks, |task| each(task, 0, &mut |_, _, _| {}));
    let mut covers = Vec::with_capacity(tasks);
    let mut cover = 0u32;
    for e in ends {
        covers.push(cover);
        cover = cover.max(e);
    }
    // Each task writes its own words: the part of its range the ranges before cover (by one
    // subtree, as they do not overlap), then its own subtrees, clipped to the range.
    let mut dominated = vec![0u64; words];
    let sums = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
    crate::par::for_chunks_mut(&mut dominated, SUBTREE_WORDS, |task, part| {
        let base = u32::try_from(task * SUBTREE_WORDS * 64).unwrap_or(u32::MAX);
        let len = u32::try_from(part.len() * 64).unwrap_or(u32::MAX);
        let mut fill = |lo: u32, hi: u32| {
            set_range(
                part,
                lo.saturating_sub(base),
                hi.saturating_sub(base).min(len),
            );
        };
        let cover = covers.get(task).copied().unwrap_or(0);
        fill(base, cover);
        let mut sum = [0u64; 3];
        each(task, cover, &mut |p, v, end| {
            fill(p, end);
            sum[0] += 1;
            sum[1] += u64::from(end - p);
            sum[2] += t.retained.get(v as usize).copied().unwrap_or(0);
        });
        for (a, s) in sums.iter().zip(sum) {
            a.fetch_add(s, Ordering::Relaxed);
        }
    });
    let [count, objects, retained_bytes] = sums.map(AtomicU64::into_inner);
    Subtrees {
        dominated,
        count,
        objects,
        retained_bytes,
    }
}

/// Steps 2 and 3: the candidates left dead, as bits over positions, or `None` when the work
/// passes `budget`. `roots` are the GC roots' ids.
fn dead_candidates(t: Tree<'_>, dominated: &[u64], roots: &[u32], budget: u64) -> Option<Vec<u64>> {
    let pos = |id: u32| t.pos(id);
    let next = |id: u32| t.outbound.targets_of(id);
    // What the walk must not enter: the subtrees and the roots outside them. A copy of the
    // subtrees, as it becomes the candidates while `dominated` is still needed.
    let mut reached = dominated.to_vec();
    let root_positions: Vec<u32> = roots
        .iter()
        .map(|&r| t.pos(r))
        .filter(|&q| q != NONE && !get_bit(dominated, q))
        .collect();
    for &q in &root_positions {
        set_bit(&mut reached, q);
    }
    // 2. The candidates: everything reached from the references out of the subtrees.
    let work = AtomicU64::new(0);
    let leaving = leaving(t, dominated, &reached, budget, &work);
    let spent = work.load(Ordering::Relaxed);
    if spent > budget {
        return None;
    }
    let starts = leaving.iter().flatten().copied();
    let spent = spent + crate::par::mark(&mut reached, starts, next, pos, budget - spent)?;
    drop(leaving);
    // The roots are not candidates: they count as the live outside.
    for &q in &root_positions {
        if let Some(w) = reached.get_mut(q as usize / 64) {
            *w &= !(1 << (q % 64));
        }
    }
    // 3. The candidates a live object outside refers to, and what they reach among the
    // candidates: a mark from them, everything but the candidates marked from the start.
    work.store(spent, Ordering::Relaxed);
    let seeds = seeds(t, dominated, &reached, budget, &work);
    let spent = work.into_inner();
    if spent > budget {
        return None;
    }
    let mut alive: Vec<u64> = reached
        .iter()
        .zip(dominated)
        .map(|(&r, &d)| !(r & !d))
        .collect();
    drop(reached);
    let seeds = seeds.iter().flatten().copied();
    crate::par::mark(&mut alive, seeds, next, pos, budget - spent)?;
    // Dead: the candidates left unmarked.
    for w in &mut alive {
        *w = !*w;
    }
    Some(alive)
}

/// The references out of the subtrees into what the walk may enter (`reached` clear), split
/// across the workers: each task lists those from its positions (most references of a
/// dominated object stay inside), in task order. Adds their number to `work`; tasks stop
/// starting once it passes the budget.
fn leaving(
    t: Tree<'_>,
    dominated: &[u64],
    reached: &[u64],
    budget: u64,
    work: &AtomicU64,
) -> Vec<Vec<u32>> {
    let words = dominated.len();
    crate::par::map_tasks(words.div_ceil(SWEEP_WORDS), |task| {
        let mut out = Vec::new();
        if work.load(Ordering::Relaxed) > budget {
            return out;
        }
        let lo = task * SWEEP_WORDS;
        let part = dominated.get(lo..(lo + SWEEP_WORDS).min(words));
        let base = u32::try_from(lo * 64).unwrap_or(u32::MAX);
        each_bit(part.unwrap_or_default(), |k| {
            if let Some(&u) = t.dom_order.get(base.saturating_add(k) as usize) {
                for &w in t.outbound.targets_of(u) {
                    let q = t.pos(w);
                    if q != NONE && !get_bit(reached, q) {
                        out.push(w);
                    }
                }
            }
        });
        work.fetch_add(out.len() as u64, Ordering::Relaxed);
        out
    })
}

/// The candidates (`reached` and not `dominated`) a live object outside refers to: one
/// neither dominated nor a candidate (it is either not reached from the subtrees, or only
/// through a root). Split across the workers; each search of a candidate's referrers stops at
/// the first outside. Adds the referrers read to `work`; tasks stop once it passes the budget.
fn seeds(
    t: Tree<'_>,
    dominated: &[u64],
    reached: &[u64],
    budget: u64,
    work: &AtomicU64,
) -> Vec<Vec<u32>> {
    let words = dominated.len();
    crate::par::map_tasks(words.div_ceil(SWEEP_WORDS), |task| {
        let mut out = Vec::new();
        if work.load(Ordering::Relaxed) > budget {
            return out;
        }
        let lo = task * SWEEP_WORDS;
        let hi = (lo + SWEEP_WORDS).min(words);
        let mut scanned = 0u64;
        let words = reached.get(lo..hi).unwrap_or_default().iter();
        for ((&r, &d), wi) in words
            .zip(dominated.get(lo..hi).unwrap_or_default())
            .zip(lo..)
        {
            let mut b = r & !d;
            while b != 0 {
                let p = u32::try_from(wi * 64).unwrap_or(u32::MAX) + b.trailing_zeros();
                b &= b - 1;
                let Some(&x) = t.dom_order.get(p as usize) else {
                    continue;
                };
                let refs = t.inbound.targets_of(x);
                let kept = refs.iter().position(|&u| {
                    let q = t.pos(u);
                    q != NONE && !get_bit(reached, q)
                });
                scanned += kept.map_or(refs.len(), |i| i + 1) as u64;
                if kept.is_some() {
                    out.push(x);
                }
            }
            if scanned >= 1 << 12 {
                if work.fetch_add(scanned, Ordering::Relaxed) + scanned > budget {
                    return out;
                }
                scanned = 0;
            }
        }
        work.fetch_add(scanned, Ordering::Relaxed);
        out
    })
}

/// The mark: the retained ids, as bits over ids, marking from `roots` (ids) everything
/// reachable without entering the dominated positions; retained are the reachable objects
/// dominated or left unmarked. Also the shallow bytes of those left unmarked (the dominated
/// ones' are the subtrees' stored retained sizes).
fn mark_retained(
    view: &IndexView<'_>,
    t: Tree<'_>,
    dominated: &[u64],
    roots: &[u32],
) -> (Vec<u64>, u64) {
    let mut seen = ids_of_positions(view, t.dom_pos, dominated);
    // No budget: it always finishes.
    let _work = crate::par::mark(
        &mut seen,
        roots.iter().copied(),
        |u| t.outbound.targets_of(u),
        |u| u,
        u64::MAX,
    );
    let n = view.objects as usize;
    let bytes = AtomicU64::new(0);
    crate::par::for_chunks_mut(&mut seen, ID_WORDS_PER_TASK, |chunk, part| {
        let base = chunk * ID_WORDS_PER_TASK * 64;
        let mut sum = 0u64;
        for (k, w) in part.iter_mut().enumerate() {
            let lo = base + k * 64;
            let hi = (lo + 64).min(n);
            let marked = *w;
            let mut out = 0u64;
            for (b, &p) in t.dom_pos.get(lo..hi).unwrap_or_default().iter().enumerate() {
                if p == NONE {
                    continue;
                }
                if marked >> b & 1 == 0 {
                    out |= 1 << b;
                    let id = u32::try_from(lo + b).unwrap_or(u32::MAX);
                    sum += view.shallow_of(id).unwrap_or(0);
                } else if get_bit(dominated, p) {
                    out |= 1 << b;
                }
            }
            *w = out;
        }
        bytes.fetch_add(sum, Ordering::Relaxed);
    });
    (seen, bytes.into_inner())
}

/// Words of the dominated positions per task of the sweep of their references.
const SWEEP_WORDS: usize = if cfg!(test) { 1 } else { 1 << 12 };

/// Words of the id bitmap per task of [`ids_of_positions`].
const ID_WORDS_PER_TASK: usize = if cfg!(test) { 1 } else { 1 << 12 };

/// The ids at the set bits of `positions` (bits over dominator-tree positions), as bits over
/// `objects` ids. One pass over ids, split across the workers: each task reads its ids'
/// positions in order and tests their bits (one bit per reachable object, a few megabytes),
/// and writes only its own words.
fn ids_of_positions(view: &IndexView<'_>, dom_pos: &[u32], positions: &[u64]) -> Vec<u64> {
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
    ids
}

/// The shallow bytes of the objects at the set bits of `positions`, split across the
/// workers.
fn shallow_of_positions(view: &IndexView<'_>, t: Tree<'_>, positions: &[u64]) -> u64 {
    let tasks = positions.len().div_ceil(SWEEP_WORDS);
    crate::par::map_tasks(tasks, |task| {
        let lo = task * SWEEP_WORDS;
        let words = positions.get(lo..(lo + SWEEP_WORDS).min(positions.len()));
        let base = u32::try_from(lo * 64).unwrap_or(u32::MAX);
        let mut sum = 0u64;
        each_bit(words.unwrap_or_default(), |k| {
            if let Some(&id) = t.dom_order.get(base.saturating_add(k) as usize) {
                sum += view.shallow_of(id).unwrap_or(0);
            }
        });
        sum
    })
    .into_iter()
    .sum()
}

/// The members' positions in the dominator-tree order as bits, and how many are reachable.
/// Split across the workers by id ranges.
fn member_positions(set: &ObjectSet, dom_pos: &[u32], reachable: usize) -> (Vec<u64>, u64) {
    let mut words = vec![0u64; reachable.div_ceil(64)];
    let bits = crate::par::atomic_words(&mut words);
    let n = set
        .map_ranges(|ids| {
            let mut n = 0u64;
            for id in ids {
                let p = dom_pos.get(id as usize).copied().unwrap_or(NONE);
                if p != NONE {
                    crate::par::or_bit(bits, p);
                    n += 1;
                }
            }
            n
        })
        .into_iter()
        .sum();
    (words, n)
}

/// The retained set of `set` (needs the full stage).
pub fn retained_set_of(view: &IndexView<'_>, set: &ObjectSet) -> Result<RetainedSet, QueryError> {
    retained_within(view, set, None)
}

/// [`retained_set_of`], the walk giving up for the mark past `budget` (by default
/// [`walk_budget`]; `Some(0)` always marks).
fn retained_within(
    view: &IndexView<'_>,
    set: &ObjectSet,
    budget: Option<u64>,
) -> Result<RetainedSet, QueryError> {
    let f = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let t = Tree::of(view).ok_or(QueryError::NoFullStage)?;
    let (members, reachable_members) = member_positions(set, f.dom_pos, f.dom_order.len());
    let Subtrees {
        mut dominated,
        count,
        objects,
        retained_bytes: lower_bound_bytes,
    } = subtrees_of(t, &members);
    drop(members);
    // The subtrees' shallow bytes are their tops' stored retained sizes, added up.
    let (ids, bytes) = if count <= 1 {
        let ids = ids_of_positions(view, f.dom_pos, &dominated);
        (ids, lower_bound_bytes)
    } else {
        // Roots: the ids of the root entries (one per root record, thousands).
        let roots = view.roots.object_ids();
        let budget = budget.or_else(|| walk_budget(f.dom_order.len() as u64, objects));
        if let Some(dead) = budget.and_then(|b| dead_candidates(t, &dominated, &roots, b)) {
            let dead_bytes = shallow_of_positions(view, t, &dead);
            for (d, x) in dominated.iter_mut().zip(&dead) {
                *d |= x;
            }
            drop(dead);
            let ids = ids_of_positions(view, f.dom_pos, &dominated);
            (ids, lower_bound_bytes + dead_bytes)
        } else {
            let (ids, unmarked_bytes) = mark_retained(view, t, &dominated, &roots);
            (ids, lower_bound_bytes + unmarked_bytes)
        }
    };
    drop(dominated);
    Ok(RetainedSet {
        objects: ObjectSet::from_words(view.objects, ids),
        bytes,
        members: set.len(),
        reachable_members,
        lower_bound_bytes,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::collections::BTreeSet;

    use verne_graph::NONE;
    use verne_index::HeapView;

    use verne_hprof::GcRootKind;

    use super::{SWEEP_WORDS, Tree, each_bit, retained_set_of, retained_within};
    use crate::sets::{ObjectSet, get_bit, set_bit, set_range};
    use crate::testheap::{Built, C_CLASS, C_OBJECT, C_OBJECTS, Rng, TestHeap, random_heap};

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

    /// The retained set by brute force: reachable objects not reachable without the members.
    fn brute_force(v: &HeapView<'_>, members: &BTreeSet<u32>) -> BTreeSet<u32> {
        let all = reach(v, &BTreeSet::new());
        let left = reach(v, members);
        all.difference(&left).copied().collect()
    }

    /// The first version's walk, kept to compare against: the retained positions of the
    /// members at `members` (positions, ascending), dominated objects and dead candidates, as
    /// bits over positions, and the top of the subtree that holds them all when there is one.
    /// Its candidates are everything the subtrees reach, walked in one thread.
    fn reference_positions(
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

    /// The retained ids of `set` as the first version found them.
    fn reference(v: &HeapView<'_>, set: &ObjectSet) -> BTreeSet<u32> {
        let f = v.full.as_ref().unwrap();
        let t = Tree::of(v).unwrap();
        let (members, _) = super::member_positions(set, f.dom_pos, f.dom_order.len());
        let mut roots = v.roots.object_ids();
        roots.sort_unstable();
        let (positions, _) = reference_positions(t, &members, |x| roots.binary_search(&x).is_ok());
        let mut out = BTreeSet::new();
        each_bit(&positions, |p| {
            out.insert(f.dom_order[p as usize]);
        });
        out
    }

    /// Budgets that run the mark from the start, give up part way, and never give up, and
    /// the default.
    fn budgets(rng: &mut Rng) -> [Option<u64>; 4] {
        [
            Some(0),
            Some(u64::from(rng.below(64))),
            Some(u64::MAX),
            None,
        ]
    }

    /// Checks `members` with every budget against the brute force and the first version;
    /// returns the retained ids.
    fn check(
        v: &HeapView<'_>,
        members: &BTreeSet<u32>,
        rng: &mut Rng,
        what: &str,
    ) -> BTreeSet<u32> {
        let want = brute_force(v, members);
        let set = ObjectSet::from_ids(v.objects, members.iter().copied()).unwrap();
        assert_eq!(reference(v, &set), want, "{what}: reference");
        let bytes: u64 = want.iter().map(|&i| v.shallow_of(i).unwrap()).sum();
        for budget in budgets(rng) {
            let got = retained_within(v, &set, budget).unwrap();
            assert_eq!(
                got.objects.iter().collect::<BTreeSet<_>>(),
                want,
                "{what}: budget {budget:?}"
            );
            assert_eq!(got.bytes, bytes, "{what}: budget {budget:?}");
            assert!(got.bytes >= got.lower_bound_bytes, "{what}");
            assert_eq!(got.members, members.len() as u64);
        }
        want
    }

    #[test]
    fn retained_sets_match_brute_force_on_random_heaps() {
        // A small pool: thousands of tiny queries spend their time waking workers otherwise.
        verne_graph::with_threads(3, random_heaps).unwrap();
    }

    fn random_heaps() {
        let mut rng = Rng(0x7E7A_1AED);
        for case in 0..3000 {
            let n = 1 + rng.below(match case % 20 {
                0 => 400,
                1..=4 => 120,
                _ => 25,
            });
            let (mut h, _) = random_heap(&mut rng, n);
            // Classes as sticky roots, sometimes: the walk's cut.
            for c in [C_OBJECTS, C_OBJECT, C_CLASS] {
                if rng.below(2) == 0 {
                    h.root(GcRootKind::StickyClass, c);
                }
            }
            for name in [
                "com.example.a.Alpha",
                "com.example.a.Beta",
                "com.example.b.Gamma",
            ] {
                if rng.below(3) == 0 {
                    let c = h.class_named(name).unwrap();
                    h.root(GcRootKind::StickyClass, c);
                }
            }
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let k = rng.below(5);
            let members: BTreeSet<u32> = match k {
                // The instances of a class, as `--class` asks.
                4 => {
                    let c = rng.below(u32::try_from(v.classes.len()).unwrap());
                    ObjectSet::instances_of(&v, &[c], rng.below(2) == 0)
                        .iter()
                        .collect()
                }
                _ => (0..v.objects)
                    .filter(|_| k > 0 && rng.below(k * 3) == 0)
                    .collect(),
            };
            let what = format!("case {case}");
            let want = check(&v, &members, &mut rng, &what);
            let set = ObjectSet::from_ids(v.objects, members.iter().copied()).unwrap();
            let got = retained_set_of(&v, &set).unwrap();
            let reachable: Vec<u32> = members
                .iter()
                .copied()
                .filter(|&m| f.is_reachable(m))
                .collect();
            assert_eq!(got.reachable_members, reachable.len() as u64);
            assert!(reachable.iter().all(|&m| want.contains(&m)));
            // One object: its dominator subtree and stored retained size.
            let x = rng.below(v.objects);
            let one = retained_set_of(&v, &ObjectSet::from_ids(v.objects, [x]).unwrap()).unwrap();
            let sub: BTreeSet<u32> = f.retained_set(x).iter().copied().collect();
            assert_eq!(one.objects.iter().collect::<BTreeSet<_>>(), sub, "{what}");
            assert_eq!(one.bytes, f.retained[x as usize]);
            assert_eq!(one.lower_bound_bytes, f.retained[x as usize]);
        }
    }

    /// A heap of `Object[]` arrays `0..n` with these references (`(from, to)`, in order) and
    /// roots; with `sticky`, the `Object[]` class is a sticky-class root. Returns the build
    /// and a function from array number to id.
    fn graph(n: u32, edges: &[(u32, u32)], roots: &[u32], sticky: bool) -> (Built, Vec<u64>) {
        let mut h = TestHeap::new();
        // Addresses are handed out in order from the first one.
        let first = h.array(&[]);
        let addr = |i: u32| first + 0x10 * (u64::from(i) + 1);
        let mut out: Vec<Vec<u64>> = vec![Vec::new(); n as usize];
        for &(a, b) in edges {
            out[a as usize].push(addr(b));
        }
        for (i, refs) in (0..n).zip(&out) {
            assert_eq!(h.array(refs), addr(i));
        }
        for &r in roots {
            h.root(GcRootKind::JniGlobal, addr(r));
        }
        if sticky {
            h.root(GcRootKind::StickyClass, C_OBJECTS);
        }
        (h.build(), (0..n).map(addr).collect())
    }

    /// Checks the set `members` (array numbers) of the heap `graph(n, edges, roots, _)`, with
    /// and without the class as a root, against the brute force, and its arrays against
    /// `want` (array numbers; the class object may die with them too).
    fn case(n: u32, edges: &[(u32, u32)], roots: &[u32], members: &[u32], want: &[u32]) {
        let mut rng = Rng(0x5EED);
        for sticky in [false, true] {
            let (built, addrs) = graph(n, edges, roots, sticky);
            let v = built.view();
            let ids = |xs: &[u32]| -> BTreeSet<u32> {
                xs.iter().map(|&x| built.id(addrs[x as usize])).collect()
            };
            let what = format!("members {members:?}, sticky {sticky}");
            let got = check(&v, &ids(members), &mut rng, &what);
            let arrays = ids(&(0..n).collect::<Vec<_>>());
            let got: BTreeSet<u32> = got.intersection(&arrays).copied().collect();
            assert_eq!(got, ids(want), "{what}");
        }
    }

    #[test]
    fn hand_built_sets() {
        // Two tops that only refer to each other, reached from two members: both dead.
        // 0 root; 1, 2 members; 3, 4 the pair.
        let pair = [(0, 1), (0, 2), (1, 3), (2, 4), (3, 4), (4, 3)];
        case(5, &pair, &[0], &[1, 2], &[1, 2, 3, 4]);
        // One of them kept alive from outside keeps the other.
        let mut kept = pair.to_vec();
        kept.push((0, 4));
        case(5, &kept, &[0], &[1, 2], &[1, 2]);
        // An object dominating a member, itself retained: 0 root, 1 and 2 members to 3, 3 to
        // the member 4.
        let a = [(0, 1), (0, 2), (1, 3), (2, 3), (3, 4)];
        case(5, &a, &[0], &[1, 2, 4], &[1, 2, 3, 4]);
        case(5, &a, &[0], &[1, 4], &[1, 4]);
        // A value shared by two members.
        let shared = [(0, 1), (0, 2), (1, 3), (2, 3)];
        case(4, &shared, &[0], &[1, 2], &[1, 2, 3]);
        case(4, &shared, &[0], &[1], &[1]);
        // A member inside another member's subtree, with and without a member elsewhere.
        let nested = [(0, 1), (1, 2), (2, 3), (0, 4), (4, 5)];
        case(6, &nested, &[0], &[1, 2], &[1, 2, 3]);
        case(6, &nested, &[0], &[1, 2, 4], &[1, 2, 3, 4, 5]);
        // A set holding a GC root: 0 and 3 roots, both to 2.
        let rooted = [(0, 1), (0, 2), (3, 2)];
        case(4, &rooted, &[0, 3], &[0], &[0, 1]);
        case(4, &rooted, &[0, 3], &[0, 3], &[0, 1, 2, 3]);
        // A root reached from a member: alive, and what it reaches.
        let through = [(0, 1), (1, 3), (3, 4), (1, 5), (0, 2), (2, 5)];
        case(6, &through, &[0, 3], &[1, 2], &[1, 2, 5]);
        // Empty sets, and unreachable members: 2 is reached from nothing.
        case(3, &[(0, 1), (2, 1)], &[0], &[], &[]);
        case(3, &[(0, 1), (2, 1)], &[0], &[2], &[]);
        case(3, &[(0, 1), (2, 1)], &[0], &[1, 2], &[1]);
    }

    #[test]
    fn long_chains() {
        // 0 root to the members 1 and 2, both to the chain 3, 4, ..., which points back at 3
        // from its end: all of it dies with them.
        let n = 20_000;
        let mut edges = vec![(0, 1), (0, 2), (1, 3), (2, 3)];
        edges.extend((3..n - 1).map(|i| (i, i + 1)));
        edges.push((n - 1, 3));
        let all: Vec<u32> = (1..n).collect();
        case(n, &edges, &[0], &[1, 2], &all);
        // With a root in the middle, the back reference keeps all of it alive; without it,
        // the part before the root dies.
        let mid = n / 2;
        case(n, &edges, &[0, mid], &[1, 2], &[1, 2]);
        edges.pop();
        let before: Vec<u32> = (1..mid).collect();
        case(n, &edges, &[0, mid], &[1, 2], &before);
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
            let t = Tree::of(&v).unwrap();
            assert_eq!(
                super::ids_of_positions(&v, f.dom_pos, &positions),
                want.0,
                "case {case}"
            );
            assert_eq!(
                super::shallow_of_positions(&v, t, &positions),
                want.1,
                "case {case}"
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

//! Immediate dominators by Semi-NCA (Georgiadis), over preorder numbers.
//!
//! Pass 1 (reverse preorder) computes semidominators with an iterative path-compressed `eval`
//! over the DFS forest of already-processed nodes. Each node has one 8-byte slot holding its
//! forest ancestor and the smallest semidominator on its compressed path, so one cache miss
//! fetches both. The predecessor lists of the next nodes are known in advance, so the slots of
//! their predecessors are prefetched a few nodes ahead.
//!
//! Pass 2 (preorder) finds each immediate dominator as the nearest ancestor of the DFS parent
//! in the dominator tree built so far whose number is at most the semidominator.
//!
//! Roots have the virtual root as dominator by definition; [`predecessors`](crate::predecessors)
//! gives them empty lists, so nothing is read for them. Chains are linear: no recursion anywhere, and no quadratic behaviour on long
//! doubly-linked lists (the iterative Cooper-Harvey-Kennedy algorithm is quadratic there).

use verne_store::hint::prefetch_read;

use crate::offsets::{check_len, to_usize};
use crate::{GraphError, OffsetsRef, Tuning, par};

#[inline(always)]
fn pack(anc: u32, best: u32) -> u64 {
    (u64::from(anc) << 32) | u64::from(best)
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn anc(slot: u64) -> u32 {
    (slot >> 32) as u32
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn best(slot: u64) -> u32 {
    slot as u32
}

/// How many nodes ahead to prefetch predecessor slots.
const AHEAD: usize = 16;

/// Computes immediate dominators in preorder numbering.
///
/// - `parent_idom` (`r + 1` entries): the DFS parents from [`dfs`](crate::dfs) on entry, the
///   immediate dominators on return (0 = the virtual root; entry 0 is left as it was).
/// - `pred_offsets`, `preds`: predecessor lists from [`predecessors`](crate::predecessors), in
///   which exactly the roots have empty lists. `preds` is used as scratch: its contents are
///   unspecified on return.
/// - `slots` (`r + 1` entries): scratch.
pub fn dominators(
    parent_idom: &mut [u32],
    pred_offsets: OffsetsRef<'_>,
    preds: &mut [u32],
    slots: &mut [u64],
    tuning: Tuning,
) -> Result<(), GraphError> {
    let nodes = parent_idom.len();
    check_len("pred offsets", nodes as u64, pred_offsets.num_nodes())?;
    check_len("preds", pred_offsets.num_edges(), preds.len())?;
    check_len("slots", nodes as u64, slots.len())?;
    if nodes <= 1 {
        return Ok(());
    }
    crate::trace::mark("start");
    // Forest ancestor = DFS parent, best semidominator = own number until processed.
    {
        let parent = &*parent_idom;
        par::for_chunks_mut(slots, 1 << 16, |c, chunk| {
            let lo = c << 16;
            for (j, s) in chunk.iter_mut().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                let v = (lo + j) as u32;
                *s = pack(parent[lo + j], v);
            }
        });
    }
    crate::trace::mark("slots init");
    if tuning.prefetch {
        semi_pass::<true>(parent_idom, pred_offsets, preds, slots);
    } else {
        semi_pass::<false>(parent_idom, pred_offsets, preds, slots);
    }
    crate::trace::mark("semi pass");
    nca_pass(parent_idom, pred_offsets, preds);
    crate::trace::mark("nca pass");
    Ok(())
}

/// Reverse preorder: semidominators. Stores `semi[w]` in the first entry of `w`'s list (which
/// always exists for a non-root: its DFS parent is a predecessor; roots have empty lists).
fn semi_pass<const PF: bool>(
    parent: &[u32],
    off: OffsetsRef<'_>,
    preds: &mut [u32],
    slots: &mut [u64],
) {
    let r = parent.len() - 1;
    let mut path: Vec<u32> = Vec::new();
    // Lists are walked backwards, so each list ends where the previous one started.
    let mut hi = to_usize(off.start(r + 1));
    let mut ahead_hi = if r > AHEAD {
        to_usize(off.start(r + 1 - AHEAD))
    } else {
        0
    };
    for wi in (1..=r).rev() {
        if PF && wi > AHEAD {
            let ahead = wi - AHEAD;
            let alo = to_usize(off.start(ahead));
            for &v in &preds[alo..ahead_hi.min(alo + 4)] {
                if v as usize > ahead {
                    prefetch_read(slots, v as usize);
                }
            }
            ahead_hi = alo;
        }
        let lo = to_usize(off.start(wi));
        let range = lo..hi;
        hi = lo;
        if range.is_empty() {
            // A root (see `predecessors`): semidominator and dominator are the virtual root.
            slots[wi] = pack(anc(slots[wi]), 0);
            continue;
        }
        let p = parent[wi];
        #[allow(clippy::cast_possible_truncation)]
        let w = wi as u32;
        let list = &preds[range];
        let semi = match list {
            // The common case: the DFS parent is the only predecessor.
            [_] => p,
            _ if list.len() >= HUGE_LIST => p.min(huge_list(slots, list, w, &mut path)),
            _ if PF && list.len() > LIST_AHEAD => {
                // Long lists (class objects, popular objects): their predecessors are
                // scattered, so prefetch each one's slot, and its forest ancestor's, ahead.
                p.min(long_list(slots, list, w, &mut path))
            }
            _ => {
                let mut semi = p;
                for &v in list {
                    // A predecessor numbered below `w` is a candidate itself (`v == w` is a
                    // self-loop and never wins); one above `w` contributes the best on its
                    // forest path.
                    let candidate = if v > w {
                        eval(slots, v, w, &mut path)
                    } else {
                        v
                    };
                    semi = semi.min(candidate);
                }
                semi
            }
        };
        slots[wi] = pack(anc(slots[wi]), semi);
        preds[lo] = semi;
    }
}

/// Lists at least this long are scanned by all threads.
const HUGE_LIST: usize = if cfg!(test) { 64 } else { 1 << 16 };
/// Forest steps a parallel (read-only) `eval` may take before deferring to the sequential one.
const READ_ONLY_STEPS: usize = 64;
/// Predecessors per parallel task in [`huge_list`].
const HUGE_PIECE: usize = if cfg!(test) { 16 } else { 1 << 14 };

/// The predecessor scan for a huge list (a class object with millions of instances), split
/// across threads. Parallel tasks evaluate without path compression (compression only saves
/// later work; the minimum is the same), giving up after a few steps on a long forest path;
/// those predecessors are then evaluated sequentially with compression.
#[inline(never)]
fn huge_list(slots: &mut [u64], list: &[u32], w: u32, path: &mut Vec<u32>) -> u32 {
    let shared = &*slots;
    let parts: Vec<(u32, Vec<u32>)> = par::map_tasks(list.len().div_ceil(HUGE_PIECE), |c| {
        let part = &list[c * HUGE_PIECE..((c + 1) * HUGE_PIECE).min(list.len())];
        let mut semi = u32::MAX;
        let mut deferred = Vec::new();
        for (i, &v) in part.iter().enumerate() {
            if let Some(&x) = part.get(i + LIST_AHEAD)
                && x > w
            {
                prefetch_read(shared, x as usize);
            }
            if v <= w {
                semi = semi.min(v);
            } else {
                match eval_read_only(shared, v, w) {
                    Some(b) => semi = semi.min(b),
                    None => deferred.push(v),
                }
            }
            if semi == 0 {
                break;
            }
        }
        (semi, deferred)
    });
    let mut semi = u32::MAX;
    for (m, deferred) in parts {
        semi = semi.min(m);
        for v in deferred {
            semi = semi.min(eval(slots, v, w, path));
        }
    }
    semi
}

/// `eval` without compression, or `None` after [`READ_ONLY_STEPS`] steps.
#[inline(always)]
fn eval_read_only(slots: &[u64], v: u32, w: u32) -> Option<u32> {
    let mut s = slots[v as usize];
    let mut b = best(s);
    for _ in 0..READ_ONLY_STEPS {
        let a = anc(s);
        if a <= w {
            return Some(b);
        }
        s = slots[a as usize];
        b = b.min(best(s));
    }
    None
}

/// Prefetch distance inside one predecessor list.
const LIST_AHEAD: usize = 16;

/// The predecessor scan of [`semi_pass`] for a long list, with a two-stage prefetch.
#[inline(never)]
fn long_list(slots: &mut [u64], list: &[u32], w: u32, path: &mut Vec<u32>) -> u32 {
    let mut semi = u32::MAX;
    for (i, &v) in list.iter().enumerate() {
        if let Some(&x) = list.get(i + LIST_AHEAD)
            && x > w
        {
            prefetch_read(slots, x as usize);
        }
        if let Some(&y) = list.get(i + LIST_AHEAD / 2)
            && y > w
        {
            // Stage two: `slots[y]` was prefetched eight steps ago; start on its ancestor.
            let a = anc(slots[y as usize]);
            if a > w {
                prefetch_read(slots, a as usize);
            }
        }
        let candidate = if v > w { eval(slots, v, w, path) } else { v };
        semi = semi.min(candidate);
        if semi == 0 {
            // The virtual root: nothing can be smaller.
            break;
        }
    }
    semi
}

/// Smallest semidominator on the forest path from `v` up to (excluding) the first unlinked
/// node, with path compression. Linked nodes are those numbered above `w`.
#[inline(always)]
fn eval(slots: &mut [u64], v: u32, w: u32, path: &mut Vec<u32>) -> u32 {
    let sv = slots[v as usize];
    let a = anc(sv);
    if a <= w {
        return best(sv);
    }
    let sa = slots[a as usize];
    if anc(sa) <= w {
        // Path of two linked nodes: no compression needed beyond one step.
        let b = best(sv).min(best(sa));
        slots[v as usize] = pack(anc(sa), b);
        return b;
    }
    eval_long(slots, v, w, path)
}

#[inline(never)]
fn eval_long(slots: &mut [u64], v: u32, w: u32, path: &mut Vec<u32>) -> u32 {
    path.clear();
    let mut x = v;
    let mut sx = slots[x as usize];
    loop {
        let a = anc(sx);
        let sa = slots[a as usize];
        if anc(sa) <= w {
            // `a` is the topmost linked node on the path.
            let top_anc = anc(sa);
            let mut b = best(sa);
            path.push(x);
            while let Some(y) = path.pop() {
                let sy = slots[y as usize];
                b = b.min(best(sy));
                slots[y as usize] = pack(top_anc, b);
            }
            return b;
        }
        path.push(x);
        x = a;
        sx = sa;
    }
}

/// Preorder: immediate dominators from parents and semidominators.
fn nca_pass(idom: &mut [u32], off: OffsetsRef<'_>, preds: &[u32]) {
    let r = idom.len() - 1;
    let mut lo = to_usize(off.start(1));
    for wi in 1..=r {
        let hi = to_usize(off.start(wi + 1));
        let first = lo;
        lo = hi;
        if first == hi {
            idom[wi] = 0;
            continue;
        }
        let semi = preds[first];
        let mut d = idom[wi];
        while d > semi {
            d = idom[d as usize];
        }
        idom[wi] = d;
    }
}

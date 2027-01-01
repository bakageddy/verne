//! The only place that knows whether rayon is present. Without the `parallel` feature (wasm32)
//! work runs in order on the calling thread.

/// Workers available.
pub(crate) fn workers() -> usize {
    #[cfg(feature = "parallel")]
    {
        rayon::current_num_threads()
    }
    #[cfg(not(feature = "parallel"))]
    {
        1
    }
}

/// Runs `f(i)` for every `i in 0..tasks`, possibly in parallel; results in task order.
pub(crate) fn map_tasks<R, F>(tasks: usize, f: F) -> Vec<R>
where
    R: Send,
    F: Fn(usize) -> R + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        (0..tasks).into_par_iter().map(f).collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..tasks).map(f).collect()
    }
}

/// Calls `f(chunk index, chunk)` for every `chunk`-element piece of `data`, possibly in
/// parallel.
pub(crate) fn for_chunks_mut<T, F>(data: &mut [T], chunk: usize, f: F)
where
    T: Send,
    F: Fn(usize, &mut [T]) + Sync + Send,
{
    let chunk = chunk.max(1);
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        data.par_chunks_mut(chunk)
            .enumerate()
            .for_each(|(i, c)| f(i, c));
    }
    #[cfg(not(feature = "parallel"))]
    {
        for (i, c) in data.chunks_mut(chunk).enumerate() {
            f(i, c);
        }
    }
}

/// Sorts `v` by `key`, possibly in parallel (unstable).
pub(crate) fn sort_unstable_by_key<T, K, F>(v: &mut [T], key: F)
where
    T: Send,
    K: Ord,
    F: Fn(&T) -> K + Sync,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        v.par_sort_unstable_by_key(key);
    }
    #[cfg(not(feature = "parallel"))]
    {
        v.sort_unstable_by_key(key);
    }
}

/// Marks the nodes reachable from `starts` along `next`, without passing through nodes
/// marked when it began (they are neither followed nor changed). Nodes are ids; `key(id)` is
/// the bit of `seen` that stands for one (bits at or past `seen.len() * 64`, such as
/// `NONE`, are never followed). Starts are marked and followed like any other node.
///
/// Work is a node followed plus its references. Returns the work done, or `None`, leaving
/// `seen` partly marked, once it passes `budget` (checked every few thousand units per
/// worker).
///
/// In parallel: workers walk depth first from their own stacks, claim nodes with an atomic
/// `fetch_or` on their word (a plain load first, as most tests find the bit set), and hand
/// half of a long stack to a new task. Memory: the stacks, a few grains per worker
/// beyond the nodes of one fan-out.
pub(crate) fn mark<'a, S, N, K>(
    seen: &mut [u64],
    starts: S,
    next: N,
    key: K,
    budget: u64,
) -> Option<u64>
where
    S: IntoIterator<Item = u32> + Send,
    N: Fn(u32) -> &'a [u32] + Sync,
    K: Fn(u32) -> u32 + Sync,
{
    #[cfg(feature = "parallel")]
    {
        marking::parallel(seen, starts, next, key, budget)
    }
    #[cfg(not(feature = "parallel"))]
    {
        marking::sequential(seen, starts, next, key, budget)
    }
}

#[cfg(feature = "parallel")]
mod marking {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// A walker hands half its stack to a new task once it holds twice this many: enough
    /// that a task is worth its spawn, few enough that idle workers find work. Also the starts
    /// per task.
    const GRAIN: usize = 256;
    /// Work a walker counts before it adds it to the shared count and checks the budget.
    const FLUSH: u64 = 1 << 12;

    struct Shared<'s, N, K> {
        bits: &'s [AtomicU64],
        next: N,
        key: K,
        budget: u64,
        work: AtomicU64,
        over: AtomicBool,
    }

    impl<'a, N, K> Shared<'_, N, K>
    where
        N: Fn(u32) -> &'a [u32] + Sync,
        K: Fn(u32) -> u32 + Sync,
    {
        fn claim(&self, id: u32) -> bool {
            let i = (self.key)(id);
            let Some(w) = self.bits.get(i as usize / 64) else {
                return false;
            };
            let m = 1u64 << (i % 64);
            w.load(Ordering::Relaxed) & m == 0 && w.fetch_or(m, Ordering::Relaxed) & m == 0
        }

        /// Adds `n` to the shared work; whether the walk may go on.
        fn spend(&self, n: u64) -> bool {
            let total = self.work.fetch_add(n, Ordering::Relaxed) + n;
            if total > self.budget {
                self.over.store(true, Ordering::Relaxed);
            }
            !self.over.load(Ordering::Relaxed)
        }
    }

    fn walk<'s, 'a, N, K>(s: &rayon::Scope<'s>, sh: &'s Shared<'s, N, K>, mut stack: Vec<u32>)
    where
        N: Fn(u32) -> &'a [u32] + Sync,
        K: Fn(u32) -> u32 + Sync,
    {
        let mut work = 0u64;
        while let Some(u) = stack.pop() {
            let targets = (sh.next)(u);
            work += 1 + targets.len() as u64;
            for &w in targets {
                if sh.claim(w) {
                    stack.push(w);
                }
            }
            if work >= FLUSH {
                if !sh.spend(work) {
                    return;
                }
                work = 0;
            }
            if stack.len() >= 2 * GRAIN {
                // Half of the stack to a new task, which owns it: the top half, as taking from
                // the bottom would move the rest (a wide array puts millions on a stack).
                let given = stack.split_off(stack.len() / 2);
                s.spawn(move |s| walk(s, sh, given));
            }
        }
        sh.spend(work);
    }

    pub(super) fn parallel<'a, S, N, K>(
        seen: &mut [u64],
        starts: S,
        next: N,
        key: K,
        budget: u64,
    ) -> Option<u64>
    where
        S: IntoIterator<Item = u32> + Send,
        N: Fn(u32) -> &'a [u32] + Sync,
        K: Fn(u32) -> u32 + Sync,
    {
        let sh = Shared {
            bits: AtomicU64::from_mut_slice(seen),
            next,
            key,
            budget,
            work: AtomicU64::new(0),
            over: AtomicBool::new(false),
        };
        let sh = &sh;
        rayon::scope(|s| {
            // The starts not marked yet, a grain per task; each task owns its stack.
            let mut stack = Vec::new();
            for r in starts {
                if sh.claim(r) {
                    stack.push(r);
                    if stack.len() == GRAIN {
                        let given = std::mem::take(&mut stack);
                        s.spawn(move |s| walk(s, sh, given));
                    }
                }
            }
            s.spawn(move |s| walk(s, sh, stack));
        });
        let work = sh.work.load(Ordering::Relaxed);
        (!sh.over.load(Ordering::Relaxed) && work <= budget).then_some(work)
    }
}

#[cfg(not(feature = "parallel"))]
mod marking {
    pub(super) fn sequential<'a, S, N, K>(
        seen: &mut [u64],
        starts: S,
        next: N,
        key: K,
        budget: u64,
    ) -> Option<u64>
    where
        S: IntoIterator<Item = u32>,
        N: Fn(u32) -> &'a [u32],
        K: Fn(u32) -> u32,
    {
        let claim = |seen: &mut [u64], id: u32| -> bool {
            let i = key(id);
            let Some(w) = seen.get_mut(i as usize / 64) else {
                return false;
            };
            let m = 1u64 << (i % 64);
            let fresh = *w & m == 0;
            *w |= m;
            fresh
        };
        let mut stack: Vec<u32> = Vec::new();
        for r in starts {
            if claim(seen, r) {
                stack.push(r);
            }
        }
        let mut work = 0u64;
        while let Some(u) = stack.pop() {
            let targets = next(u);
            work += 1 + targets.len() as u64;
            if work > budget {
                return None;
            }
            for &w in targets {
                if claim(seen, w) {
                    stack.push(w);
                }
            }
        }
        Some(work)
    }
}

/// Shared view of a bitmap for setting bits from several threads (with [`or_bit`]).
pub(crate) fn atomic_words(words: &mut [u64]) -> &[std::sync::atomic::AtomicU64] {
    std::sync::atomic::AtomicU64::from_mut_slice(words)
}

/// Sets bit `i` (ignored past the end).
pub(crate) fn or_bit(bits: &[std::sync::atomic::AtomicU64], i: u32) {
    if let Some(w) = bits.get(i as usize / 64) {
        w.fetch_or(1 << (i % 64), std::sync::atomic::Ordering::Relaxed);
    }
}

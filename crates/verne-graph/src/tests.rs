//! Cross-kernel tests: Semi-NCA against the naive reference, structured graphs with known
//! answers, renumbering invariants, and thread-count independence.

#![allow(clippy::cast_possible_truncation)]

use verne_store::{Backing, HugePageArray};

use crate::dominance::{Dominance, DominanceStage, dominance};
use crate::pipeline::{self, Input, Output};
use crate::{Csr, NONE, Offsets, Tuning, VIRTUAL_ROOT, reference, synth};

fn input(adj: &[Vec<u32>], shallow: &[u32], roots: &[u32]) -> Input {
    let degree: Vec<u32> = adj.iter().map(|l| l.len() as u32).collect();
    let flat: Vec<u32> = adj.iter().flatten().copied().collect();
    Input::from_degrees(
        &degree,
        HugePageArray::from_slice(&flat, Backing::HugePages),
        HugePageArray::from_slice(shallow, Backing::HugePages),
        roots.to_vec(),
        Backing::HugePages,
    )
    .unwrap()
}

fn run(input: Input) -> Output {
    pipeline::run(input, Backing::HugePages, Tuning::default(), &mut |_| {}).unwrap()
}

/// Dominator per node in node ids: `None` unreached, `Some(NONE)` top-level.
fn dominators_by_node(out: &Output) -> Vec<Option<u32>> {
    out.node_to_final
        .iter()
        .map(|&f| {
            if f == NONE {
                None
            } else {
                let d = out.dominator[f as usize];
                Some(if d == NONE {
                    NONE
                } else {
                    out.final_to_node[d as usize]
                })
            }
        })
        .collect()
}

/// Every structural invariant of the output, against the input graph.
fn check_invariants(degree: &[u32], targets: &[u32], shallow: &[u32], out: &Output) {
    let r = out.final_to_node.len();
    let n = out.node_to_final.len();
    assert_eq!(out.unreached as usize, n - r);
    for f in 0..r {
        assert_eq!(out.node_to_final[out.final_to_node[f] as usize] as usize, f);
        let d = out.dominator[f];
        assert!(d == NONE || (d as usize) < f, "dominator precedes its node");
    }
    let end = |f: usize| f + out.subtree[f] as usize;
    // Children tile their parent's range, top-level nodes tile 0..r, siblings are ordered.
    let key = |f: usize| (std::cmp::Reverse(out.retained[f]), out.final_to_node[f]);
    let check_siblings = |from: usize, to: usize, dom: u32| {
        let mut c = from;
        let mut prev: Option<usize> = None;
        while c < to {
            assert_eq!(out.dominator[c], dom);
            if let Some(p) = prev {
                assert!(
                    key(p) < key(c),
                    "siblings sorted by retained desc, node asc"
                );
            }
            prev = Some(c);
            assert!(end(c) <= to, "subtree ranges nest");
            c = end(c);
        }
        assert_eq!(c, to, "subtree ranges tile");
    };
    check_siblings(0, r, NONE);
    for f in 0..r {
        check_siblings(f + 1, end(f), f as u32);
    }
    // Retained size = sum of shallow sizes over the final-id range.
    let mut prefix = vec![0u64; r + 1];
    for f in 0..r {
        prefix[f + 1] = prefix[f] + u64::from(shallow[out.final_to_node[f] as usize]);
    }
    for f in 0..r {
        assert_eq!(out.retained[f], prefix[end(f)] - prefix[f]);
    }
    // Outbound lists are the mapped original lists; inbound is the same multiset, sorted.
    let off = Offsets::from_degrees(degree).unwrap();
    let orig = Csr::new(off.view(), targets).unwrap();
    let outb = Csr::new(out.out_offsets.view(), &out.out_targets).unwrap();
    let inb = Csr::new(out.in_offsets.view(), &out.in_sources).unwrap();
    let mut fwd = Vec::new();
    for f in 0..r as u32 {
        let mapped: Vec<u32> = orig
            .targets_of(out.final_to_node[f as usize])
            .iter()
            .map(|&w| out.node_to_final[w as usize])
            .collect();
        assert_eq!(outb.targets_of(f), &mapped[..]);
        fwd.extend(mapped.iter().map(|&g| (f, g)));
    }
    let mut back = Vec::new();
    for g in 0..r as u32 {
        let list = inb.targets_of(g);
        assert!(list.windows(2).all(|w| w[0] <= w[1]), "inbound sorted");
        back.extend(list.iter().map(|&f| (f, g)));
    }
    fwd.sort_unstable();
    back.sort_unstable();
    assert_eq!(fwd, back);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, k: u32) -> u32 {
        (self.next() % u64::from(k)) as u32
    }
}

fn check_against_naive(adj: &[Vec<u32>], roots: &[u32]) {
    let n = adj.len();
    let shallow: Vec<u32> = (0..n as u32).map(|i| 8 + i % 5).collect();
    let out = run(input(adj, &shallow, roots));
    let degree: Vec<u32> = adj.iter().map(|l| l.len() as u32).collect();
    let flat: Vec<u32> = adj.iter().flatten().copied().collect();
    let off = Offsets::from_degrees(&degree).unwrap();
    let graph = Csr::new(off.view(), &flat).unwrap();
    let expected = reference::idom_naive(graph, roots);
    assert_eq!(
        dominators_by_node(&out),
        expected,
        "graph {adj:?} roots {roots:?}"
    );
    check_invariants(&degree, &flat, &shallow, &out);
}

#[test]
fn semi_nca_matches_naive_on_random_graphs() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for case in 0..3000 {
        let n = 1 + rng.below(if case % 10 == 0 { 60 } else { 14 });
        let density = 1 + rng.below(4);
        let mut adj: Vec<Vec<u32>> = vec![Vec::new(); n as usize];
        for u in 0..n {
            let k = rng.below(density * 2 + 1);
            for _ in 0..k {
                // Mix of local edges, back edges, self-loops and duplicates.
                let w = match rng.below(6) {
                    0 => u,
                    1 => u.saturating_sub(1 + rng.below(3)),
                    2 => (u + 1).min(n - 1),
                    _ => rng.below(n),
                };
                adj[u as usize].push(w);
                if rng.below(8) == 0 {
                    adj[u as usize].push(w);
                }
            }
        }
        let nroots = 1 + rng.below(3.min(n));
        let roots: Vec<u32> = (0..nroots).map(|_| rng.below(n)).collect();
        check_against_naive(&adj, &roots);
    }
}

#[test]
fn small_structured_cases() {
    // Diamond: 0 -> 1, 2 -> 3.
    check_against_naive(&[vec![1, 2], vec![3], vec![3], vec![]], &[0]);
    // Shared child of two siblings plus a private child.
    check_against_naive(&[vec![1, 2], vec![3, 4], vec![3], vec![], vec![]], &[0]);
    // Cycle entered from one root.
    check_against_naive(&[vec![1], vec![2], vec![3], vec![1]], &[0]);
    // Cycle entered from two roots.
    check_against_naive(&[vec![2], vec![4], vec![3], vec![4], vec![2]], &[0, 1]);
    // A root reachable from another root, and an unreachable part.
    check_against_naive(&[vec![1], vec![2], vec![], vec![4], vec![3]], &[0, 1]);
    // No roots at all.
    check_against_naive(&[vec![1], vec![0]], &[]);
}

#[test]
fn doubly_linked_list_held_from_both_ends() {
    let len = 1_000_000u32;
    // Node 0 = holder, 1..=len = list.
    let mut adj: Vec<Vec<u32>> = vec![Vec::new(); len as usize + 1];
    adj[0] = vec![1, len];
    for i in 1..=len {
        if i > 1 {
            adj[i as usize].push(i - 1);
        }
        if i < len {
            adj[i as usize].push(i + 1);
        }
    }
    let shallow = vec![24u32; len as usize + 1];
    let out = run(input(&adj, &shallow, &[0]));
    let doms = dominators_by_node(&out);
    assert_eq!(doms[0], Some(NONE));
    assert!(doms[1..].iter().all(|&d| d == Some(0)));
    assert_eq!(out.retained[0], 24 * (u64::from(len) + 1));
    assert_eq!(out.subtree[0], len + 1);
}

#[test]
fn chain_ten_million_deep() {
    let len = 10_000_000u32;
    let degree: Vec<u32> = (0..len).map(|i| u32::from(i + 1 < len)).collect();
    let targets: Vec<u32> = (1..len).collect();
    let shallow = vec![16u32; len as usize];
    let inp = Input::from_degrees(
        &degree,
        HugePageArray::from_slice(&targets, Backing::HugePages),
        HugePageArray::from_slice(&shallow, Backing::HugePages),
        vec![0],
        Backing::HugePages,
    )
    .unwrap();
    let out = run(inp);
    assert_eq!(out.dfs.max_depth, u64::from(len));
    for f in 0..len as usize {
        assert_eq!(out.final_to_node[f] as usize, f);
        assert_eq!(out.subtree[f], len - f as u32);
        assert_eq!(out.retained[f], 16 * u64::from(len - f as u32));
        let d = out.dominator[f];
        assert_eq!(d, if f == 0 { NONE } else { f as u32 - 1 });
    }
}

fn synth_input(n: u32, seed: u64) -> (Input, Vec<u32>, Vec<u32>, Vec<u32>) {
    let g = synth::generate(n, seed, Backing::HugePages);
    let degree = g.degree.to_vec();
    let targets = g.targets.to_vec();
    let shallow = g.shallow.to_vec();
    let inp =
        Input::from_degrees(&degree, g.targets, g.shallow, g.roots, Backing::HugePages).unwrap();
    (inp, degree, targets, shallow)
}

#[test]
fn synthetic_graph_invariants_and_dominators() {
    let (inp, degree, targets, shallow) = synth_input(200_000, 7);
    let roots = inp.roots.clone();
    let out = run(inp);
    assert!(out.unreached > 0, "the generator leaves some garbage");
    check_invariants(&degree, &targets, &shallow, &out);
    // Spot-check dominators against the naive definition on a small synthetic graph.
    let (inp, degree, targets, shallow) = synth_input(3_000, 11);
    let out = run(inp);
    check_invariants(&degree, &targets, &shallow, &out);
    let off = Offsets::from_degrees(&degree).unwrap();
    let graph = Csr::new(off.view(), &targets).unwrap();
    let g = synth::generate(3_000, 11, Backing::Heap);
    assert_eq!(g.roots, synth::generate(3_000, 11, Backing::Heap).roots);
    assert_eq!(
        dominators_by_node(&out),
        reference::idom_naive(graph, &g.roots)
    );
    let _ = roots;
}

#[test]
fn prefetch_and_backing_do_not_change_results() {
    let (a, ..) = synth_input(150_000, 3);
    let (b, ..) = synth_input(150_000, 3);
    let x = pipeline::run(
        a,
        Backing::HugePages,
        Tuning { prefetch: true },
        &mut |_| {},
    )
    .unwrap();
    let y = pipeline::run(b, Backing::Heap, Tuning { prefetch: false }, &mut |_| {}).unwrap();
    assert_same(&x, &y);
}

fn assert_same(x: &Output, y: &Output) {
    assert_eq!(x.dfs, y.dfs);
    assert_eq!(*x.node_to_final, *y.node_to_final);
    assert_eq!(*x.final_to_node, *y.final_to_node);
    assert_eq!(*x.dominator, *y.dominator);
    assert_eq!(*x.retained, *y.retained);
    assert_eq!(*x.subtree, *y.subtree);
    assert_eq!(x.out_offsets.low(), y.out_offsets.low());
    assert_eq!(x.out_offsets.base(), y.out_offsets.base());
    assert_eq!(*x.out_targets, *y.out_targets);
    assert_eq!(x.in_offsets.low(), y.in_offsets.low());
    assert_eq!(x.in_offsets.base(), y.in_offsets.base());
    assert_eq!(*x.in_sources, *y.in_sources);
}

#[cfg(feature = "parallel")]
#[test]
fn one_thread_and_many_threads_agree() {
    // 0: one per physical core.
    let results: Vec<Output> = [1usize, 3, 8, 0]
        .iter()
        .map(|&t| {
            // More than one transpose chunk and bucket (65,536 ids each).
            let (inp, ..) = synth_input(400_000, 5);
            crate::with_threads(t, || {
                assert_eq!(crate::threads(), crate::worker_threads(t));
                run(inp)
            })
            .unwrap()
        })
        .collect();
    assert_same(&results[0], &results[1]);
    assert_same(&results[0], &results[2]);
    assert_same(&results[0], &results[3]);
}

#[test]
fn default_worker_threads_are_physical_cores() {
    let want = if cfg!(feature = "parallel") {
        verne_store::cpu::physical_cores()
    } else {
        1
    };
    assert_eq!(crate::worker_threads(0), want);
    assert_eq!(crate::with_threads(0, crate::threads), Ok(want));
}

#[test]
fn semi_nca_matches_naive_on_larger_graphs() {
    let mut rng = Rng(0xDEAD_BEEF_0123_4567);
    for case in 0..24 {
        let n = 300 + rng.below(1200);
        let mut adj: Vec<Vec<u32>> = vec![Vec::new(); n as usize];
        // A spine, a doubly-linked run, random local and far edges, a few hubs.
        for u in 1..n {
            let owner = u.saturating_sub(1 + rng.below(8));
            adj[owner as usize].push(u);
        }
        let run = (n / 3, n / 3 + n / 4);
        for u in run.0..run.1 {
            adj[u as usize].push(u + 1);
            adj[(u + 1) as usize].push(u);
        }
        for _ in 0..n / (1 + case % 4) {
            let u = rng.below(n);
            let w = if rng.below(3) == 0 {
                rng.below(4) // hub
            } else if rng.below(2) == 0 {
                (u + rng.below(20)).min(n - 1)
            } else {
                rng.below(n)
            };
            adj[u as usize].push(w);
        }
        let roots: Vec<u32> = (0..=rng.below(4)).map(|_| rng.below(n)).collect();
        check_against_naive(&adj, &roots);
    }
}

/// The kernels called one by one on caller-owned memory give what the pipeline gives.
#[test]
fn kernels_by_hand_match_the_pipeline() {
    let (inp, degree, targets, shallow) = synth_input(120_000, 21);
    let roots = inp.roots.clone();
    let expected = run(inp);

    let off = Offsets::from_degrees(&degree).unwrap();
    let graph = Csr::new(off.view(), &targets).unwrap();
    graph.validate().unwrap();
    let n = graph.num_nodes();
    let (mut pre, mut order, mut parent) = (vec![0; n], vec![0; n + 1], vec![0; n + 1]);
    let st = crate::dfs(
        graph,
        &roots,
        &mut pre,
        &mut order,
        &mut parent,
        Tuning::default(),
    )
    .unwrap();
    let r = st.reached as usize;
    let mut plow = vec![0; r + 2];
    let mut pbase = vec![0; crate::base_len(r + 1)];
    let mut preds = vec![0; st.reached_edges as usize];
    let used = crate::predecessors(
        graph, &roots, &pre, st.reached, &mut plow, &mut pbase, &mut preds,
    )
    .unwrap() as usize;
    let poff = Offsets::from_parts(&plow[..], &pbase[..]).unwrap();
    let mut idom = parent[..=r].to_vec();
    let mut slots = vec![0u64; r + 1];
    crate::dominators(
        &mut idom,
        poff,
        &mut preds[..used],
        &mut slots,
        Tuning::default(),
    )
    .unwrap();
    let (mut ret, mut sub) = (vec![0u64; r + 1], vec![0u32; r + 1]);
    crate::retained_sizes(&idom, &order, &shallow, &mut ret, &mut sub).unwrap();
    let mut n2f = vec![0; n];
    let (mut f2n, mut dom, mut fret, mut fsub) =
        (vec![0; r], vec![0; r], vec![0u64; r], vec![0; r]);
    let (mut co, mut ch, mut fin) = (vec![0; r + 2], vec![0; r], vec![0; r + 1]);
    let unreached = crate::renumber(
        &idom,
        &ret,
        &sub,
        &order,
        crate::RenumberOut {
            node_to_final: &mut n2f,
            final_to_node: &mut f2n,
            dominator: &mut dom,
            retained: &mut fret,
            subtree: &mut fsub,
        },
        crate::RenumberScratch {
            child_offsets: &mut co,
            children: &mut ch,
            fin: &mut fin,
        },
    )
    .unwrap();
    assert_eq!(unreached, expected.unreached);
    assert_eq!(n2f, *expected.node_to_final);
    assert_eq!(f2n, *expected.final_to_node);
    assert_eq!(dom, *expected.dominator);
    assert_eq!(fret, *expected.retained);
    assert_eq!(fsub, *expected.subtree);

    let (mut olow, mut obase, mut otg) = (
        vec![0; r + 1],
        vec![0; crate::base_len(r)],
        vec![0; st.reached_edges as usize],
    );
    crate::outbound_final(graph, &n2f, &f2n, &mut olow, &mut obase, &mut otg).unwrap();
    assert_eq!(olow, expected.out_offsets.low());
    assert_eq!(otg, *expected.out_targets);
    let out = Csr::new(Offsets::from_parts(&olow[..], &obase[..]).unwrap(), &otg).unwrap();
    let (mut ilow, mut ibase, mut isrc) = (
        vec![0; r + 1],
        vec![0; crate::base_len(r)],
        vec![0; otg.len()],
    );
    crate::inbound_final(out, &mut ilow, &mut ibase, &mut isrc).unwrap();
    assert_eq!(ilow, expected.in_offsets.low());
    assert_eq!(isrc, *expected.in_sources);
}

#[test]
fn transpose_matches_naive() {
    let mut rng = Rng(77);
    for _ in 0..20 {
        let ns = 1 + rng.below(200_000) as usize;
        let nd = 1 + rng.below(200_000) as usize;
        let degree: Vec<u32> = (0..ns)
            .map(|_| {
                if rng.below(50) == 0 {
                    rng.below(3000)
                } else {
                    rng.below(4)
                }
            })
            .collect();
        let off = Offsets::from_degrees(&degree).unwrap();
        let targets: Vec<u32> = (0..off.num_edges())
            .map(|_| {
                if rng.below(4) == 0 {
                    rng.below(3)
                } else {
                    rng.below(nd as u32)
                }
            })
            .collect();
        let g = Csr::new(off.view(), &targets).unwrap();
        let mut low = vec![0; nd + 1];
        let mut base = vec![0; crate::base_len(nd)];
        let mut src = vec![0; targets.len()];
        crate::transpose(g, nd, &mut low, &mut base, &mut src).unwrap();
        let t = Csr::new(Offsets::from_parts(&low[..], &base[..]).unwrap(), &src).unwrap();
        let mut naive: Vec<Vec<u32>> = vec![Vec::new(); nd];
        for u in 0..ns as u32 {
            for &w in g.targets_of(u) {
                naive[w as usize].push(u);
            }
        }
        for (d, list) in naive.iter().enumerate() {
            assert_eq!(t.targets_of(d as u32), &list[..]);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Node-id results (`dominance`): the same answers as the renumbering pipeline, kept by node.

fn dominance_of(
    degree: &[u32],
    targets: &[u32],
    shallow: &[u32],
    roots: &[u32],
) -> Dominance<'static> {
    let off = Offsets::from_degrees(degree).unwrap();
    let graph = Csr::new(off.view(), targets).unwrap();
    let mut stages = Vec::new();
    let d = dominance(
        graph,
        shallow,
        roots,
        Backing::HugePages,
        Tuning::default(),
        &verne_store::Outputs::ram(),
        &crate::dominance::OutputNames::default(),
        &mut |s| stages.push(s),
    )
    .unwrap();
    assert_eq!(stages.last(), Some(&DominanceStage::Done));
    d
}

/// `d` agrees with the renumbering pipeline's `out` on every node, and its inbound graph is
/// the transpose of the edges from reached sources.
fn check_dominance(degree: &[u32], targets: &[u32], out: &Output, d: &Dominance<'_>) {
    let n = degree.len();
    assert_eq!(d.dfs, out.dfs);
    assert_eq!(*d.dom_pos, *out.node_to_final);
    assert_eq!(*d.dom_order, *out.final_to_node);
    for (v, want) in dominators_by_node(out).into_iter().enumerate() {
        let got = d.idom[v];
        match want {
            None => {
                assert_eq!(got, NONE);
                assert_eq!((d.retained[v], d.subtree[v]), (0, 0));
            }
            Some(w) => {
                assert_eq!(got, if w == NONE { VIRTUAL_ROOT } else { w }, "node {v}");
                let f = out.node_to_final[v] as usize;
                assert_eq!(d.retained[v], out.retained[f]);
                assert_eq!(d.subtree[v], out.subtree[f]);
            }
        }
    }
    let mut inbound: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut start = 0usize;
    for (u, &k) in degree.iter().enumerate() {
        let list = &targets[start..start + k as usize];
        start += k as usize;
        if d.dom_pos[u] != NONE {
            for &w in list {
                inbound[w as usize].push(u as u32);
            }
        }
    }
    let got = Csr::new(d.in_offsets.view(), &d.in_sources).unwrap();
    for (w, want) in inbound.iter().enumerate() {
        assert_eq!(got.targets_of(w as u32), want.as_slice(), "inbound of {w}");
    }
}

#[test]
fn dominance_matches_the_renumbering_pipeline_on_random_graphs() {
    let mut rng = Rng(0x0DD_BA11_5EED);
    for case in 0..800 {
        let n = 1 + rng.below(if case % 10 == 0 { 60 } else { 14 });
        let mut adj: Vec<Vec<u32>> = vec![Vec::new(); n as usize];
        for u in 0..n {
            for _ in 0..rng.below(5) {
                adj[u as usize].push(rng.below(n));
            }
        }
        let roots: Vec<u32> = (0..=rng.below(3.min(n))).map(|_| rng.below(n)).collect();
        let shallow: Vec<u32> = (0..n).map(|i| 8 + i % 5).collect();
        let degree: Vec<u32> = adj.iter().map(|l| l.len() as u32).collect();
        let flat: Vec<u32> = adj.iter().flatten().copied().collect();
        let out = run(input(&adj, &shallow, &roots));
        let d = dominance_of(&degree, &flat, &shallow, &roots);
        check_dominance(&degree, &flat, &out, &d);
    }
}

#[cfg(feature = "parallel")]
#[test]
fn dominance_matches_on_synthetic_graphs_for_any_thread_count() {
    let (inp, degree, targets, shallow) = synth_input(400_000, 5);
    let roots = inp.roots.clone();
    let out = run(inp);
    for t in [1usize, 3, 8] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(t)
            .build()
            .unwrap();
        let d = pool.install(|| dominance_of(&degree, &targets, &shallow, &roots));
        check_dominance(&degree, &targets, &out, &d);
    }
}

#[test]
fn group_retained_counts_outermost_instances_at_any_task_size() {
    let mut rng = Rng(0x60A1_5EED);
    for case in 0..300 {
        let n = 1 + rng.below(if case % 10 == 0 { 80 } else { 20 });
        let mut adj: Vec<Vec<u32>> = vec![Vec::new(); n as usize];
        for u in 0..n {
            for _ in 0..rng.below(4) {
                adj[u as usize].push(rng.below(n));
            }
        }
        let roots: Vec<u32> = (0..=rng.below(3.min(n))).map(|_| rng.below(n)).collect();
        let shallow: Vec<u32> = (0..n).map(|i| 8 + i % 5).collect();
        let degree: Vec<u32> = adj.iter().map(|l| l.len() as u32).collect();
        let flat: Vec<u32> = adj.iter().flatten().copied().collect();
        let d = dominance_of(&degree, &flat, &shallow, &roots);
        let groups = 1 + rng.below(4) as usize;
        let group = |v: u32| v % groups as u32;
        // Naive: a reached node counts unless a strict dominator is in its group.
        let mut want = vec![0u64; groups];
        for v in 0..n {
            if d.dom_pos[v as usize] == NONE {
                continue;
            }
            let mut u = d.idom[v as usize];
            let mut covered = false;
            while u != VIRTUAL_ROOT {
                covered |= group(u) == group(v);
                u = d.idom[u as usize];
            }
            if !covered {
                want[group(v) as usize] += d.retained[v as usize];
            }
        }
        for task in [1usize, 2, 3, 7, 1 << 20] {
            let got = crate::group_retained_in_tasks(
                task,
                &d.dom_order,
                &d.dom_pos,
                &d.idom,
                &d.subtree,
                &d.retained,
                groups,
                group,
            )
            .unwrap();
            assert_eq!(got, want, "case {case}, task {task}");
        }
    }
}

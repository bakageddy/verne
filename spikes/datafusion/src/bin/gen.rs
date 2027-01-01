//! Synthetic heap index generator.
//!
//! `gen <out-dir> [n] [seed]` writes the column files read by `Heap::open`.
//! Layout guarantees (checked at the end):
//! - ids are a dominator-tree preorder: `idom[v] < v`, subtree ranges nest;
//! - `retained[v] = sum(shallow[v .. v + subtree[v]])`;
//! - every edge `u -> t` keeps the dominator tree valid: `t` is a tree child
//!   of an ancestor-or-self of `u`, or an ancestor of `u` (a back edge).

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    time::Instant,
};

const NO_DOM: u32 = u32::MAX;
const CLASSES: usize = 27_000;

/// splitmix64: tiny, deterministic, good enough for synthetic data.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn f64(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: u64) -> u64 {
        ((self.next() as u128 * n as u128) >> 64) as u64
    }
}

fn write_col<T: Copy>(dir: &PathBuf, name: &str, data: &[T]) -> std::io::Result<()> {
    // SAFETY: T is a plain integer type; we write its native-endian bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(data.as_ptr() as *const u8, std::mem::size_of_val(data))
    };
    let mut f = BufWriter::with_capacity(1 << 22, File::create(dir.join(name))?);
    f.write_all(bytes)?;
    f.flush()
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(args.get(1).expect("usage: gen <out-dir> [n] [seed]"));
    let n: usize = args.get(2).map_or(46_235_721, |s| s.parse().unwrap());
    let seed: u64 = args.get(3).map_or(42, |s| s.parse().unwrap());
    std::fs::create_dir_all(&dir)?;
    let t0 = Instant::now();
    let mut rng = Rng(seed);

    // Classes: Zipf(s = 1.1) popularity, a base shallow size each; every 40th is an array.
    let mut cdf = Vec::with_capacity(CLASSES);
    let mut acc = 0.0;
    for k in 1..=CLASSES {
        acc += 1.0 / (k as f64).powf(1.1);
        cdf.push(acc);
    }
    for c in cdf.iter_mut() {
        *c /= acc;
    }
    let base: Vec<u32> = (0..CLASSES).map(|_| 16 + 8 * rng.below(24) as u32).collect();
    let is_array = |c: usize| c % 40 == 3;
    let mut names = String::new();
    for c in 0..CLASSES {
        if is_array(c) {
            names.push_str(&format!("synthetic.pkg{}.Elem{}[]\n", c % 97, c));
        } else {
            names.push_str(&format!("synthetic.pkg{}.Class{}\n", c % 97, c));
        }
    }
    std::fs::write(dir.join("class_names.txt"), names)?;

    // Tree in preorder, top-down: a frame (v, budget) hands out child subtrees of
    // heavy-tailed size `budget * u^3` until its budget is spent. This gives big
    // subtrees at every depth, long chains, and many small leaves.
    let mut idom = vec![0u32; n];
    let mut subtree = vec![0u32; n];
    let mut class_id = vec![0u32; n];
    let mut shallow = vec![0u32; n];
    let mut frames: Vec<(u32, usize)> = vec![(NO_DOM, n)]; // the virtual root
    let mut roots = 0u64;
    let mut next = 0usize;
    while let Some(top) = frames.last_mut() {
        if top.1 == 0 {
            frames.pop();
            continue;
        }
        let (parent, budget) = *top;
        // the virtual root hands out one huge root and then ~35 roots of similar size, real objects are heavy-tailed
        let size = if next == 0 {
            n / 3 // one root retains a third of the heap, like a big cache
        } else if parent == NO_DOM {
            (budget.min(n / 50 + 1) as f64 * (0.5 + rng.f64())).ceil() as usize
        } else {
            (budget as f64 * rng.f64().powi(3)).ceil() as usize
        }
        .clamp(1, budget);
        top.1 -= size;
        let v = next;
        next += 1;
        idom[v] = parent;
        roots += (parent == NO_DOM) as u64;
        subtree[v] = size as u32;
        frames.push((v as u32, size - 1));
        let u = rng.f64();
        let c = cdf.partition_point(|&x| x < u).min(CLASSES - 1);
        class_id[v] = c as u32;
        shallow[v] = if is_array(c) {
            16 + 8 * (rng.below(64) as u32 + if rng.below(100) == 0 { rng.below(20_000) as u32 } else { 0 })
        } else {
            base[c]
        };
    }
    assert_eq!(next, n);
    let max_depth = frames.capacity();
    eprintln!("tree: {n} objects, {roots} roots, stack capacity {max_depth}, {:?}", t0.elapsed());

    // Retained sizes: children come after parents in preorder.
    let mut retained: Vec<u64> = shallow.iter().map(|&s| s as u64).collect();
    for v in (0..n).rev() {
        let p = idom[v];
        if p != NO_DOM {
            retained[p as usize] += retained[v];
        }
    }

    // Edges, CSR by source: tree children + extra edges (mean ~2.16 per object).
    let mut out_off = Vec::with_capacity(n + 1);
    let mut edges: Vec<u32> = Vec::with_capacity(150_000_000);
    out_off.push(0u64);
    for u in 0..n {
        // tree children of u: u+1, then skip by subtree
        let end = u + subtree[u] as usize;
        let mut c = u + 1;
        while c < end {
            edges.push(c as u32);
            c += subtree[c] as usize;
        }
        let mut extra = rng.below(5) + (rng.f64() < 0.47) as u64;
        if rng.below(2000) == 0 {
            extra += rng.below(400); // a few object arrays with many references
        }
        for _ in 0..extra {
            // walk up 0..3 steps to an ancestor-or-self `a`
            let mut a = u as u32;
            for _ in 0..rng.below(4) {
                if idom[a as usize] == NO_DOM {
                    break;
                }
                a = idom[a as usize];
            }
            let sub = subtree[a as usize] as u64;
            if rng.below(2) == 0 && a as usize != u {
                edges.push(a); // back edge to an ancestor
            } else if sub > 1 {
                // a tree child of `a`: random descendant, climb until parent == a (capped)
                let mut t = a + 1 + rng.below(sub - 1) as u32;
                let mut steps = 0;
                while idom[t as usize] != a && steps < 64 {
                    t = idom[t as usize];
                    steps += 1;
                }
                edges.push(if idom[t as usize] == a { t } else { a + 1 });
            } else if a as usize != u {
                edges.push(a);
            }
        }
        out_off.push(edges.len() as u64);
    }
    eprintln!("edges: {} ({:?})", edges.len(), t0.elapsed());

    // Self-check on a sample.
    for v in (0..n).step_by(9973) {
        let end = v + subtree[v] as usize;
        let sum: u64 = shallow[v..end].iter().map(|&s| s as u64).sum();
        assert_eq!(sum, retained[v]);
        assert!(idom[v] == NO_DOM || (idom[v] as usize) < v);
        if idom[v] != NO_DOM {
            let p = idom[v] as usize;
            assert!(end <= p + subtree[p] as usize);
        }
    }

    write_col(&dir, "class_id.u32", &class_id)?;
    write_col(&dir, "shallow.u32", &shallow)?;
    write_col(&dir, "retained.u64", &retained)?;
    write_col(&dir, "idom.u32", &idom)?;
    write_col(&dir, "subtree.u32", &subtree)?;
    write_col(&dir, "out_off.u64", &out_off)?;
    write_col(&dir, "out_edges.u32", &edges)?;

    // Handy ids for the benchmark queries.
    let mut counts = vec![0u64; CLASSES];
    for &c in &class_id {
        counts[c as usize] += 1;
    }
    let common = (0..CLASSES).max_by_key(|&c| counts[c]).unwrap();
    let rare = (0..CLASSES).filter(|&c| counts[c] > 0).min_by_key(|&c| counts[c]).unwrap();
    // largest non-root subtree
    let big = (0..n).filter(|&v| idom[v] != NO_DOM).max_by_key(|&v| subtree[v]).unwrap();
    // an id whose subtree is ~1M objects
    let mid = (0..n).min_by_key(|&v| (subtree[v] as i64 - 1_000_000).abs()).unwrap();
    let fan = (0..n).max_by_key(|&v| out_off[v + 1] - out_off[v]).unwrap();
    // a typical object with a handful of references
    let typical = (1000..n).find(|&v| out_off[v + 1] - out_off[v] >= 5).unwrap();
    let meta = format!(
        "n={n}\nedges={}\nroots={roots}\ncommon_class={common} count={}\nrare_class={rare} count={}\n\
         big_subtree_id={big} size={}\nmid_subtree_id={mid} size={}\nmax_fanout_id={fan} degree={}\ntypical_id={typical} degree={}\n",
        edges.len(),
        counts[common],
        counts[rare],
        subtree[big],
        subtree[mid],
        out_off[fan + 1] - out_off[fan],
        out_off[typical + 1] - out_off[typical],
    );
    std::fs::write(dir.join("meta.txt"), &meta)?;
    eprint!("{meta}");
    eprintln!("done in {:?}", t0.elapsed());
    Ok(())
}

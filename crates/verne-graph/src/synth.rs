//! Deterministic generator of heap-like graphs, for benchmarks and tests.
//!
//! Shape (per 46 million nodes): about 25,000 hubs ("classes") with Zipf-like popularity, and
//! every other node's first edge goes to its hub; ownership is tree-like with locality (most
//! nodes are referenced once, by a nearby earlier node); a few percent of nodes are shared by
//! several referrers, plus a pool of popular objects; arrays with thousands of children;
//! doubly-linked lists a million long held from both ends; chains 100,000 deep; some garbage;
//! about 7,000 roots, most of them hubs.
//!
//! The generator runs twice with the same seed: once to count degrees, once to fill targets,
//! so it never holds an edge list.

use verne_store::{Backing, HugePageArray};

use crate::Offsets;

/// A generated graph in the kernels' input form.
#[derive(Debug)]
pub struct SynthGraph {
    /// Out-degree per node.
    pub degree: HugePageArray<u32>,
    /// Concatenated adjacency lists.
    pub targets: HugePageArray<u32>,
    /// Shallow size per node (bytes).
    pub shallow: HugePageArray<u32>,
    /// GC roots.
    pub roots: Vec<u32>,
}

/// Generates a graph with `n` nodes (at least 16).
pub fn generate(n: u32, seed: u64, backing: Backing) -> SynthGraph {
    let n = n.max(16);
    let nu = n as usize;
    let mut degree = HugePageArray::<u32>::with_backing(nu, backing);
    let mut shallow = HugePageArray::<u32>::with_backing(nu, backing);
    let roots;
    {
        let mut g = Gen::new(n, seed, |s, _| degree[s as usize] += 1);
        g.shallow = Some(&mut shallow);
        g.run();
        roots = g.roots();
    }
    #[allow(clippy::expect_used)]
    let off = Offsets::from_degrees(&degree).expect("synthetic graph fits the offsets format");
    let total = crate::offsets::to_usize(off.num_edges());
    let mut targets = HugePageArray::<u32>::with_backing(total, backing);
    let mut fill = HugePageArray::<u32>::with_backing(nu, backing);
    {
        let mut g = Gen::new(n, seed, |s, d| {
            let i = s as usize;
            let pos = crate::offsets::to_usize(off.start(i)) + fill[i] as usize;
            fill[i] += 1;
            targets[pos] = d;
        });
        g.run();
    }
    SynthGraph {
        degree,
        targets,
        shallow,
        roots,
    }
}

struct Gen<'s, E: FnMut(u32, u32)> {
    rng: u64,
    n: u32,
    next: u32,
    hubs: u32,
    root_objs: u32,
    first_regular: u32,
    popular: u32,
    depth: Vec<u8>,
    shallow: Option<&'s mut [u32]>,
    emit: E,
}

const DEEP: u8 = u8::MAX;

impl<E: FnMut(u32, u32)> Gen<'_, E> {
    fn new(n: u32, seed: u64, emit: E) -> Self {
        let hubs = (n / 1840).max(1);
        let root_objs = (n / 46_000).clamp(1, 1000);
        let first_regular = hubs + root_objs;
        Self {
            rng: seed ^ 0x9E37_79B9_7F4A_7C15,
            n,
            next: 0,
            hubs,
            root_objs,
            first_regular,
            popular: (n / 560).max(1),
            depth: vec![0; n as usize],
            shallow: None,
            emit,
        }
    }

    fn roots(&self) -> Vec<u32> {
        let mut r: Vec<u32> = (0..self.hubs.min(6000)).collect();
        r.extend(self.hubs..self.first_regular);
        r
    }

    #[inline]
    fn rand(&mut self) -> u64 {
        // SplitMix64.
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..k` (`k > 0`).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn below(&mut self, k: u32) -> u32 {
        (((self.rand() >> 32) * u64::from(k)) >> 32) as u32
    }

    /// True with probability `per_mille / 1000`.
    #[inline]
    fn chance(&mut self, per_mille: u32) -> bool {
        self.below(1000) < per_mille
    }

    /// Zipf-like index in `0..k`: log-uniform, so `P(i)` is about proportional to `1/(i+1)`.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn zipf(&mut self, k: u32) -> u32 {
        let u = (self.rand() >> 11) as f64 / (1u64 << 53) as f64;
        let x = (u * f64::from(k + 1).ln()).exp() as u32;
        x.saturating_sub(1).min(k - 1)
    }

    fn remaining(&self) -> u32 {
        self.n - self.next
    }

    fn set_shallow(&mut self, node: u32, size: u32) {
        if let Some(s) = self.shallow.as_deref_mut() {
            s[node as usize] = size;
        }
    }

    /// Allocates the next node of class `class`, emitting its hub edge first.
    fn node(&mut self, class: u32, depth: u8) -> u32 {
        let id = self.next;
        self.next += 1;
        (self.emit)(id, class);
        self.depth[id as usize] = depth;
        let size = 16 + 8 * self.below(6);
        self.set_shallow(id, size);
        id
    }

    fn class(&mut self) -> u32 {
        let h = self.hubs;
        self.zipf(h)
    }

    fn popular_target(&mut self) -> u32 {
        let p = self.popular;
        let j = self.zipf(p);
        let span = self.n - self.first_regular;
        let h = u64::from(j).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 33;
        #[allow(clippy::cast_possible_truncation)]
        let off = (h % u64::from(span)) as u32;
        self.first_regular + off
    }

    fn shared_target(&mut self) -> u32 {
        let window = (self.next - self.first_regular).clamp(1, 50_000);
        let x = self.next - 1 - self.below(window);
        (x & !31).max(self.first_regular)
    }

    fn far_target(&mut self) -> u32 {
        let span = self.n - self.first_regular;
        self.first_regular + self.below(span)
    }

    /// Extra references of a freshly created node.
    fn extras(&mut self, node: u32, parent: Option<u32>) {
        if let Some(p) = parent
            && self.chance(100)
        {
            (self.emit)(node, p);
        }
        if self.chance(800) {
            let t = self.popular_target();
            (self.emit)(node, t);
        }
        if self.chance(60) {
            let t = self.shared_target();
            (self.emit)(node, t);
        }
        if self.chance(5) {
            let t = self.far_target();
            (self.emit)(node, t);
        }
    }

    fn owner(&mut self) -> Option<u32> {
        if self.chance(1) {
            return None; // garbage
        }
        if self.chance(30) {
            return Some(if self.chance(500) {
                let r = self.root_objs;
                self.hubs + self.below(r)
            } else {
                let h = self.hubs;
                self.zipf(h)
            });
        }
        let window = (self.next - self.first_regular).clamp(1, 4096);
        for _ in 0..3 {
            let x = self.next - 1 - self.below(window);
            if x >= self.first_regular && self.depth[x as usize] < 48 {
                return Some(x);
            }
        }
        let r = self.root_objs;
        Some(self.hubs + self.below(r))
    }

    fn depth_of(&self, owner: Option<u32>) -> u8 {
        owner.map_or(0, |o| self.depth[o as usize].saturating_add(1))
    }

    /// A small object tree laid out in DFS-like order. Returns its root.
    fn tree(&mut self, owner: Option<u32>, size: u32) -> u32 {
        let size = size.clamp(1, self.remaining());
        let class = self.class();
        let d0 = self.depth_of(owner);
        let root = self.node(class, d0);
        if let Some(o) = owner {
            (self.emit)(o, root);
        }
        self.extras(root, owner);
        for i in 1..size {
            let back = (self.rand() & 0xFF).trailing_ones().min(i - 1);
            let parent = root + i - 1 - back;
            let class = self.class();
            let d = self.depth[parent as usize].saturating_add(1);
            let x = self.node(class, d);
            (self.emit)(parent, x);
            self.extras(x, Some(parent));
        }
        root
    }

    fn array(&mut self, owner: Option<u32>, k: u32) {
        let class = self.class();
        let d = self.depth_of(owner);
        let arr = self.node(class, d);
        if let Some(o) = owner {
            (self.emit)(o, arr);
        }
        self.set_shallow(arr, 16 + 4 * k);
        for _ in 0..k {
            if self.remaining() == 0 {
                break;
            }
            let size = 1 + self.below(4);
            self.tree(Some(arr), size);
        }
    }

    fn linked_list(&mut self, owner: Option<u32>, len: u32) {
        let holder_class = self.class();
        let d = self.depth_of(owner);
        let holder = self.node(holder_class, d);
        if let Some(o) = owner {
            (self.emit)(o, holder);
        }
        let class = self.class();
        let mut prev: Option<u32> = None;
        for _ in 0..len {
            if self.remaining() == 0 {
                break;
            }
            let x = self.node(class, DEEP);
            match prev {
                None => (self.emit)(holder, x),
                Some(p) => {
                    (self.emit)(p, x); // next
                    (self.emit)(x, p); // prev
                }
            }
            if self.remaining() > 0 {
                let size = 1 + self.below(2);
                self.tree(Some(x), size);
            }
            prev = Some(x);
        }
        if let Some(last) = prev {
            (self.emit)(holder, last);
        }
    }

    fn chain(&mut self, owner: Option<u32>, len: u32) {
        let class = self.class();
        let mut prev = owner;
        for _ in 0..len {
            if self.remaining() == 0 {
                break;
            }
            let x = self.node(class, DEEP);
            if let Some(p) = prev {
                (self.emit)(p, x);
            }
            prev = Some(x);
        }
    }

    fn run(&mut self) {
        // Hubs: superclass and class-loader edges.
        for h in 0..self.hubs {
            self.next = h + 1;
            let size = 200 + self.below(800);
            self.set_shallow(h, size);
            if h > 0 {
                let sup = self.below(h);
                (self.emit)(h, sup);
            }
            let loader = self.hubs + h % self.root_objs;
            (self.emit)(h, loader);
        }
        // Root objects (threads, JNI globals).
        for _ in 0..self.root_objs {
            let class = self.class();
            self.node(class, 0);
        }
        // Special structures at evenly spaced points.
        let specials = (self.n / 11_500_000).max(1);
        let list_len = (self.n / 40).min(1_000_000);
        let chain_len = (self.n / 100).min(100_000);
        let mut due: Vec<u32> = (0..2 * specials)
            .map(|i| {
                let span = u64::from(self.n - self.first_regular);
                #[allow(clippy::cast_possible_truncation)]
                let at = (span * u64::from(i + 1) / u64::from(2 * specials + 1)) as u32;
                self.first_regular + at
            })
            .collect();
        due.reverse();
        let mut special_index = 0u32;
        while self.next < self.n {
            if let Some(&at) = due.last()
                && self.next >= at
            {
                due.pop();
                let owner = self.owner().or(Some(self.hubs));
                if special_index.is_multiple_of(2) {
                    self.linked_list(owner, list_len);
                } else {
                    self.chain(owner, chain_len);
                }
                special_index += 1;
                continue;
            }
            let owner = self.owner();
            if self.below(10_000) == 0 {
                let k = 1000 + self.below(9000);
                self.array(owner, k);
            } else {
                let size = 1 + (self.rand() & 0xFFFF_FFFF).trailing_ones() * 2 + self.below(4);
                self.tree(owner, size);
            }
        }
    }
}

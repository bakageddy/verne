//! Immediate dominators of a set (Eclipse MAT's "Immediate Dominators"): for each member, the
//! object that dominates it, skipping up the dominator tree while the dominator's class
//! matches a skip pattern (by default JDK classes, [`crate::JDK_CLASSES`], so that a
//! collection's owner shows rather than its internals; class objects have class
//! `java.lang.Class`, so they are skipped too). The result is grouped by the dominator's
//! class: how many distinct dominators, how many members they dominate, and the shallow sizes
//! of both. Members dominated from the GC roots directly count under `<ROOT>`.
//!
//! One pass over the members, split across workers; each worker has an array per class, and
//! a shared bitmap over objects (one bit each) tells whether a dominator was counted already.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use verne_graph::{NONE, VIRTUAL_ROOT};
use verne_index::HeapView as IndexView;

use crate::objects::QueryError;
use crate::pattern::Pattern;
use crate::sets::ObjectSet;

/// One dominator class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DominatorClassRow<'v> {
    /// The dominators' class; `None` for `<ROOT>`, members only the GC roots dominate.
    pub class_id: Option<u32>,
    /// The class name, or `<ROOT>`.
    pub class: &'v str,
    /// Distinct dominators of this class (0 for `<ROOT>`).
    pub dominators: u64,
    pub dominators_shallow_bytes: u64,
    /// Members they dominate.
    pub dominated: u64,
    pub dominated_shallow_bytes: u64,
}

/// The immediate dominators of a set, by class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImmediateDominators<'v> {
    /// Members not reachable from the GC roots (no dominator; not counted in the rows).
    pub unreachable_members: u64,
    /// Rows by dominated shallow bytes, largest first.
    pub rows: Vec<DominatorClassRow<'v>>,
}

/// `[dominators, their shallow, dominated, their shallow]` per class, plus `<ROOT>` last.
type Sums = Vec<[u64; 4]>;

/// The immediate dominators of `set`'s members, skipping dominators whose class name `skip`
/// matches (needs the full stage).
pub fn immediate_dominators<'v>(
    view: &IndexView<'v>,
    set: &ObjectSet,
    skip: Option<&Pattern>,
) -> Result<ImmediateDominators<'v>, QueryError> {
    let f = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let nc = view.classes.len();
    let skipped: Vec<bool> = (0..u32::try_from(nc).unwrap_or(u32::MAX))
        .map(|c| {
            let name = view.classes.get(c).map_or("", |i| i.name.as_str());
            skip.is_some_and(|p| p.is_match(name))
        })
        .collect();
    let skips = |d: u32| {
        view.class_of(d)
            .and_then(|c| skipped.get(c as usize).copied())
            .unwrap_or(false)
    };
    let idom = |v: u32| f.idom.get(v as usize).copied().unwrap_or(NONE);
    let seen: Vec<AtomicU64> = (0..(view.objects as usize).div_ceil(64))
        .map(|_| AtomicU64::new(0))
        .collect();
    let parts = set.map_ranges(|it| {
        let mut sums: Sums = vec![[0; 4]; nc + 1];
        let mut unreachable = 0u64;
        for m in it {
            if !f.is_reachable(m) {
                unreachable += 1;
                continue;
            }
            let mut d = idom(m);
            // The chain ends at the virtual root; it is at most as long as the tree is deep.
            while d != VIRTUAL_ROOT && d != NONE && skips(d) {
                d = idom(d);
            }
            let shallow = view.shallow_of(m).unwrap_or(0);
            let row = if d == VIRTUAL_ROOT || d == NONE {
                nc
            } else {
                let c = view.class_of(d).map_or(nc, |c| c as usize);
                let (w, bit) = (d as usize / 64, 1u64 << (d % 64));
                let new = seen
                    .get(w)
                    .is_some_and(|a| a.fetch_or(bit, Ordering::Relaxed) & bit == 0);
                if new && let Some(s) = sums.get_mut(c) {
                    s[0] += 1;
                    s[1] += view.shallow_of(d).unwrap_or(0);
                }
                c
            };
            if let Some(s) = sums.get_mut(row) {
                s[2] += 1;
                s[3] += shallow;
            }
        }
        (sums, unreachable)
    });
    let mut total: Sums = vec![[0; 4]; nc + 1];
    let mut unreachable_members = 0;
    for (p, u) in parts {
        unreachable_members += u;
        for (t, x) in total.iter_mut().zip(p) {
            for k in 0..4 {
                t[k] += x[k];
            }
        }
    }
    let mut rows: Vec<DominatorClassRow<'v>> = total
        .iter()
        .enumerate()
        .filter(|(_, s)| s[2] > 0)
        .map(|(c, s)| {
            let class_id = u32::try_from(c).ok().filter(|&c| (c as usize) < nc);
            DominatorClassRow {
                class_id,
                class: class_id
                    .and_then(|c| view.classes.get(c))
                    .map_or("<ROOT>", |i| i.name.as_str()),
                dominators: s[0],
                dominators_shallow_bytes: s[1],
                dominated: s[2],
                dominated_shallow_bytes: s[3],
            }
        })
        .collect();
    rows.sort_by(|x, y| {
        y.dominated_shallow_bytes
            .cmp(&x.dominated_shallow_bytes)
            .then(y.dominated.cmp(&x.dominated))
            .then(x.class.cmp(y.class))
    });
    Ok(ImmediateDominators {
        unreachable_members,
        rows,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::collections::{BTreeMap, BTreeSet};

    use verne_graph::VIRTUAL_ROOT;
    use verne_hprof::GcRootKind;

    use super::immediate_dominators;
    use crate::pattern::{JDK_CLASSES, Pattern};
    use crate::sets::ObjectSet;
    use crate::testheap::{C_OBJECT, Rng, TestHeap, random_heap};

    #[test]
    fn rows_match_brute_force() {
        let mut rng = Rng(0x1D0A);
        let skip = Pattern::whole(r"com\.example\.a\..*").unwrap();
        for case in 0..150 {
            let n = 1 + rng.below(60);
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let members: Vec<u32> = (0..v.objects).filter(|_| rng.below(3) == 0).collect();
            let set = ObjectSet::from_ids(v.objects, members.iter().copied()).unwrap();
            let got = immediate_dominators(&v, &set, Some(&skip)).unwrap();
            let name = |id: u32| {
                v.classes
                    .get(v.class_of(id).unwrap())
                    .unwrap()
                    .name
                    .as_str()
            };
            let mut want: BTreeMap<&str, (BTreeSet<u32>, u64)> = BTreeMap::new();
            let mut lost = 0;
            for &m in &members {
                if !f.is_reachable(m) {
                    lost += 1;
                    continue;
                }
                let mut d = f.idom[m as usize];
                while d != VIRTUAL_ROOT && skip.is_match(name(d)) {
                    d = f.idom[d as usize];
                }
                let e = want
                    .entry(if d == VIRTUAL_ROOT { "<ROOT>" } else { name(d) })
                    .or_default();
                if d != VIRTUAL_ROOT {
                    e.0.insert(d);
                }
                e.1 += 1;
            }
            assert_eq!(got.unreachable_members, lost, "case {case}");
            assert_eq!(got.rows.len(), want.len(), "case {case}");
            for r in &got.rows {
                let (ds, n) = &want[r.class];
                assert_eq!(
                    (r.dominators, r.dominated),
                    (ds.len() as u64, *n),
                    "case {case}"
                );
                let shallow: u64 = ds.iter().map(|&d| v.shallow_of(d).unwrap()).sum();
                assert_eq!(r.dominators_shallow_bytes, shallow);
            }
        }
    }

    #[test]
    fn jdk_dominators_are_skipped() {
        let mut h = TestHeap::new();
        let owner = h.class("com.example.Owner", C_OBJECT, &["list"]);
        let list = h.class("java.util.ArrayList", C_OBJECT, &["data"]);
        let item = h.class("com.example.Item", C_OBJECT, &[]);
        let i1 = h.object(item, &[]);
        let i2 = h.object(item, &[]);
        let arr = h.array(&[i1, i2]);
        let l = h.object(list, &[arr]);
        let o = h.object(owner, &[l]);
        h.root(GcRootKind::JniGlobal, o);
        let lone = h.object(item, &[]);
        h.root(GcRootKind::JniGlobal, lone);
        let built = h.build();
        let v = built.view();
        let items = ObjectSet::instances_of(&v, &[built.class(item)], true);
        let skip = Pattern::whole(JDK_CLASSES).unwrap();
        let r = immediate_dominators(&v, &items, Some(&skip)).unwrap();
        let rows: Vec<(&str, u64, u64)> = r
            .rows
            .iter()
            .map(|r| (r.class, r.dominators, r.dominated))
            .collect();
        assert_eq!(rows, [("com.example.Owner", 1, 2), ("<ROOT>", 0, 1)]);
        let r = immediate_dominators(&v, &items, None).unwrap();
        assert_eq!(r.rows[0].class, "java.lang.Object[]");
        assert!(immediate_dominators(&built.graph_view(), &items, None).is_err());
    }
}

//! Top consumers (Eclipse MAT's "Top Consumers"): the biggest objects, classes, class loaders
//! and packages by retained size, from the top of the dominator tree.
//!
//! MAT's definition, with its default threshold of 1%, in our words: take the top-level
//! dominators (for a set, its members that no other member dominates) and the total they
//! retain (the used heap, for the whole heap). Then list:
//!
//! - **Objects**: those retaining more than the threshold.
//! - **Classes**: the objects grouped by class (class objects under `java.lang.Class`), with
//!   count and shallow and retained sums, the groups retaining more than the threshold.
//! - **Class loaders**: grouped by loader: a class object under its own loader, a class
//!   loader under itself, anything else under its class's loader; more than the threshold.
//! - **Packages**: a tree of the class names split at `.` (class objects by the class they
//!   are), the class itself the last level; each node adds up the objects below it; nodes
//!   retaining at least the threshold.
//!
//! The objects are siblings or unrelated in the dominator tree, so their retained sets are
//! disjoint and the sums are exact. One pass over the top level (or the set).

use std::collections::HashMap;

use serde::Serialize;
use verne_graph::NONE;
use verne_index::HeapView as IndexView;

use crate::objects::QueryError;
use crate::sets::{ObjectSet, class_loader};

/// One object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopObject {
    pub id: u32,
    pub retained_bytes: u64,
}

/// A group of objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopGroup<'v> {
    /// The class, or the loader object.
    pub key_id: Option<u32>,
    /// The class name, or the loader's class name.
    pub label: &'v str,
    pub objects: u64,
    pub shallow_bytes: u64,
    pub retained_bytes: u64,
}

/// A node of the package tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopPackage<'v> {
    /// The name part (a package or, at the last level, the class's simple name).
    pub name: &'v str,
    /// The node this one is under (an index into the list), `None` at the top.
    pub parent: Option<usize>,
    pub depth: u32,
    pub objects: u64,
    pub retained_bytes: u64,
}

/// The top consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopConsumers<'v> {
    /// The objects considered and what they retain together.
    pub objects: u64,
    pub total_retained_bytes: u64,
    pub threshold_bytes: u64,
    /// Largest first.
    pub biggest_objects: Vec<TopObject>,
    pub classes: Vec<TopGroup<'v>>,
    pub class_loaders: Vec<TopGroup<'v>>,
    /// In preorder, children largest first.
    pub packages: Vec<TopPackage<'v>>,
}

/// The top consumers of the heap, or of `set` (needs the full stage).
pub fn top_consumers<'v>(
    view: &IndexView<'v>,
    set: Option<&ObjectSet>,
    percent: u32,
) -> Result<TopConsumers<'v>, QueryError> {
    let f = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let retained = |v: u32| f.retained.get(v as usize).copied().unwrap_or(0);
    let top = top_objects(f, set);
    let total: u64 = match set {
        None => f.reachable_bytes,
        Some(_) => top.iter().map(|&v| retained(v)).sum(),
    };
    let threshold = u64::from(percent).saturating_mul(total) / 100;

    let biggest = biggest_of(&top, threshold, retained);
    let name = |c: u32| view.classes.get(c).map_or("?", |i| i.name.as_str());
    let class_count = view.address_index.class_count();
    let is_loader_class = loader_class_mask(view);
    // Sums per class first (no hashing per object): by the object's class, by the class whose
    // name places it in the package tree, and by loader key, a class id for objects whose
    // loader is their class's (or the class object's own) and the object for loaders.
    let nc = view.classes.len();
    let mut by_class = vec![[0u64; 3]; nc];
    let mut by_name = vec![[0u64; 2]; nc];
    let mut by_loader_of = vec![[0u64; 3]; nc];
    let mut loader_objects: HashMap<u32, [u64; 3]> = HashMap::new();
    for &v in &top {
        let Some(c) = view.class_of(v) else { continue };
        let x = [1, view.shallow_of(v).unwrap_or(0), retained(v)];
        let add = |s: &mut [u64; 3]| {
            for k in 0..3 {
                s[k] += x[k];
            }
        };
        if let Some(s) = by_class.get_mut(c as usize) {
            add(s);
        }
        let own = if v < class_count { v } else { c };
        if let Some(s) = by_name.get_mut(own as usize) {
            s[0] += 1;
            s[1] += x[2];
        }
        if v >= class_count && is_loader_class.get(c as usize).copied().unwrap_or(false) {
            add(loader_objects.entry(v).or_default());
        } else if let Some(s) = by_loader_of.get_mut(own as usize) {
            add(s);
        }
    }
    let group = |key_id: Option<u32>, label: &'v str, s: [u64; 3]| TopGroup {
        key_id,
        label,
        objects: s[0],
        shallow_bytes: s[1],
        retained_bytes: s[2],
    };
    let mut classes: HashMap<u32, TopGroup<'v>> = HashMap::new();
    let mut loaders: HashMap<u32, TopGroup<'v>> = HashMap::new();
    let mut packages = PackageTree::default();
    let loader_group = |loaders: &mut HashMap<u32, TopGroup<'v>>, l: Option<u32>, s: [u64; 3]| {
        let g = loaders.entry(l.unwrap_or(NONE)).or_insert_with(|| {
            group(
                l,
                l.and_then(|l| view.class_of(l)).map_or("?", name),
                [0; 3],
            )
        });
        g.objects += s[0];
        g.shallow_bytes += s[1];
        g.retained_bytes += s[2];
    };
    for c in 0..u32::try_from(nc).unwrap_or(u32::MAX) {
        let i = c as usize;
        if let Some(&s) = by_class.get(i).filter(|s| s[0] > 0) {
            classes.insert(c, group(Some(c), name(c), s));
        }
        if let Some(&s) = by_loader_of.get(i).filter(|s| s[0] > 0) {
            loader_group(&mut loaders, class_loader(view, c), s);
        }
        if let Some(&[n, r]) = by_name.get(i).filter(|s| s[0] > 0) {
            packages.add(name(c), n, r);
        }
    }
    for (l, s) in loader_objects {
        loader_group(&mut loaders, Some(l), s);
    }
    let keep = |m: HashMap<u32, TopGroup<'v>>| {
        let mut v: Vec<TopGroup<'v>> = m
            .into_values()
            .filter(|g| g.retained_bytes > threshold)
            .collect();
        v.sort_by(|x, y| {
            y.retained_bytes
                .cmp(&x.retained_bytes)
                .then(x.label.cmp(y.label))
                .then(x.key_id.cmp(&y.key_id))
        });
        v
    };
    Ok(TopConsumers {
        objects: top.len() as u64,
        total_retained_bytes: total,
        threshold_bytes: threshold,
        biggest_objects: biggest,
        classes: keep(classes),
        class_loaders: keep(loaders),
        packages: packages.listed(threshold),
    })
}

/// Whether each class is `java.lang.ClassLoader` or a subclass.
fn loader_class_mask(view: &IndexView<'_>) -> Vec<bool> {
    let mut mask = vec![false; view.classes.len()];
    for c in crate::instances::classes_named(view, "java.lang.ClassLoader", true) {
        if let Some(x) = mask.get_mut(c as usize) {
            *x = true;
        }
    }
    mask
}

/// The objects retaining more than `threshold`, largest first.
fn biggest_of(top: &[u32], threshold: u64, retained: impl Fn(u32) -> u64) -> Vec<TopObject> {
    let mut biggest: Vec<TopObject> = top
        .iter()
        .filter(|&&v| retained(v) > threshold)
        .map(|&v| TopObject {
            id: v,
            retained_bytes: retained(v),
        })
        .collect();
    biggest.sort_by(|x, y| {
        y.retained_bytes
            .cmp(&x.retained_bytes)
            .then(x.id.cmp(&y.id))
    });

    biggest
}

/// The top objects: the top level, or the set's members no other member dominates.
fn top_objects(f: &verne_index::FullView<'_>, set: Option<&ObjectSet>) -> Vec<u32> {
    let mut top: Vec<u32> = Vec::new();
    match set {
        None => {
            let n = u32::try_from(f.dom_order.len()).unwrap_or(u32::MAX);
            let mut p = 0u32;
            while p < n {
                let v = f.dom_order.get(p as usize).copied().unwrap_or(NONE);
                top.push(v);
                p = p.saturating_add(f.subtree.get(v as usize).copied().unwrap_or(1));
            }
        }
        Some(s) => {
            // Copy: the reachable members with their positions (8 bytes each), sorted.
            let mut at: Vec<(u32, u32)> = s
                .iter()
                .filter_map(|v| {
                    let p = f.dom_pos.get(v as usize).copied().unwrap_or(NONE);
                    (p != NONE).then_some((p, v))
                })
                .collect();
            at.sort_unstable();
            let mut cover = 0u32;
            for (p, v) in at {
                if p < cover && !top.is_empty() {
                    continue;
                }
                cover = p.saturating_add(f.subtree.get(v as usize).copied().unwrap_or(1));
                top.push(v);
            }
        }
    }
    top
}

/// The package tree as it is built: nodes, and each node's children by name.
#[derive(Default)]
struct PackageTree<'v> {
    /// (name, parent, objects, retained)
    nodes: Vec<(&'v str, Option<usize>, u64, u64)>,
    index: HashMap<(Option<usize>, &'v str), usize>,
}

impl<'v> PackageTree<'v> {
    fn add(&mut self, class: &'v str, objects: u64, retained: u64) {
        let mut parent = None;
        for part in class.split('.') {
            let n = self.nodes.len();
            let i = *self.index.entry((parent, part)).or_insert(n);
            if i == n {
                self.nodes.push((part, parent, 0, 0));
            }
            if let Some(node) = self.nodes.get_mut(i) {
                node.2 += objects;
                node.3 += retained;
            }
            parent = Some(i);
        }
    }

    /// The nodes retaining at least `threshold`, in preorder, children largest first.
    fn listed(&self, threshold: u64) -> Vec<TopPackage<'v>> {
        let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
        for (i, n) in self.nodes.iter().enumerate() {
            if n.3 >= threshold {
                children.entry(n.1).or_default().push(i);
            }
        }
        for c in children.values_mut() {
            c.sort_by(|&x, &y| {
                let (a, b) = (&self.nodes[x], &self.nodes[y]);
                b.3.cmp(&a.3).then(a.0.cmp(b.0))
            });
        }
        let mut out: Vec<TopPackage<'v>> = Vec::new();
        // (node, parent row, depth)
        let mut stack: Vec<(usize, Option<usize>, u32)> = children
            .get(&None)
            .map_or_default(|c| c.iter().rev().map(|&i| (i, None, 0)).collect());
        while let Some((i, parent, depth)) = stack.pop() {
            let Some(&(name, _, objects, retained)) = self.nodes.get(i) else {
                continue;
            };
            out.push(TopPackage {
                name,
                parent,
                depth,
                objects,
                retained_bytes: retained,
            });
            let row = out.len() - 1;
            if let Some(c) = children.get(&Some(i)) {
                stack.extend(c.iter().rev().map(|&x| (x, Some(row), depth + 1)));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::GcRootKind;

    use super::top_consumers;
    use crate::sets::ObjectSet;
    use crate::testheap::{C_LOADER, C_OBJECT, Rng, TestHeap, random_heap};

    #[test]
    fn groups_add_up_over_the_top_level() {
        let mut rng = Rng(0x70C0);
        for case in 0..60 {
            let n = 1 + rng.below(80);
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let t = top_consumers(&v, None, 0).unwrap();
            // Threshold 0: every group with something retained shows, and they add up.
            assert_eq!(t.total_retained_bytes, f.reachable_bytes, "case {case}");
            let classes: u64 = t.classes.iter().map(|g| g.retained_bytes).sum();
            assert_eq!(classes, f.reachable_bytes, "case {case}");
            let loaders: u64 = t.class_loaders.iter().map(|g| g.retained_bytes).sum();
            assert_eq!(loaders, f.reachable_bytes, "case {case}");
            let top: u64 = t
                .packages
                .iter()
                .filter(|p| p.depth == 0)
                .map(|p| p.retained_bytes)
                .sum();
            assert_eq!(top, f.reachable_bytes, "case {case}");
            assert!(t.biggest_objects.len() as u64 <= t.objects);
            assert!(t.biggest_objects.iter().all(|o| o.retained_bytes > 0));
            // The whole heap as a set: the same.
            let all = ObjectSet::from_ids(v.objects, (0..v.objects).filter(|&i| f.is_reachable(i)))
                .unwrap();
            let s = top_consumers(&v, Some(&all), 0).unwrap();
            assert_eq!(s.classes, t.classes, "case {case}");
        }
    }

    #[test]
    fn loaders_classes_and_the_threshold() {
        let mut h = TestHeap::new();
        let lc = h.class("com.example.Loader", C_LOADER, &[]);
        let item = h.class("com.example.Item", C_OBJECT, &["data"]);
        let loader = h.object(lc, &[0]);
        h.set_loader(item, loader);
        let data = h.bytes(50_000);
        let i = h.object(item, &[data]);
        h.root(GcRootKind::JniGlobal, i);
        h.root(GcRootKind::JniGlobal, loader);
        let built = h.build();
        let v = built.view();
        let t = top_consumers(&v, None, 10).unwrap();
        assert_eq!(t.biggest_objects[0].id, built.id(i));
        let l = t
            .class_loaders
            .iter()
            .find(|g| g.key_id == Some(built.id(loader)))
            .unwrap();
        // The item (its class's loader) and the loader itself.
        assert_eq!(l.objects, 2);
        let names: Vec<&str> = t.packages.iter().map(|p| p.name).collect();
        assert_eq!(&names[..3], ["com", "example", "Item"]);
        assert!(
            t.classes
                .iter()
                .all(|g| g.retained_bytes > t.threshold_bytes)
        );
        assert!(top_consumers(&built.graph_view(), None, 1).is_err());
    }
}

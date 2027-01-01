//! The class histogram: objects and shallow bytes per class, superclass, class loader or
//! package, over the whole heap, an [`ObjectSet`], or the unreachable objects; with each
//! group's retained size as a lower bound (Eclipse MAT's minimum retained size).
//!
//! - **Whole heap**: the per-class counts the index stores (every object with the graph stage,
//!   reachable ones with the full stage, as MAT counts), so grouping costs one step per class.
//! - **A set**: one pass over its members' classes, split across workers.
//! - **Unreachable objects**: the per-class counts the full stage stores.
//!
//! Retained size of a group: the sum of the retained sizes of its (reachable) objects that no
//! other object of the same group dominates; what the group keeps alive together is at least
//! that. For classes over the whole heap it is stored (`class_retained`); otherwise one pass
//! over the dominator-tree order ([`verne_graph::group_retained`]), or, for a small set, over
//! its members sorted by their position in that order. Superclass groups overlap (an object
//! counts in its class and every superclass), so they get none.
//!
//! Memory: per-class arrays (per worker for a set), and for a small set its members'
//! positions (8 bytes each, at most a quarter of a bitmap over every object).

use std::collections::HashMap;

use serde::Serialize;
use verne_graph::NONE;
use verne_index::{FullView, HeapView as IndexView};

use crate::domtree::package;
use crate::objects::QueryError;
use crate::pattern::Pattern;
use crate::sets::{ObjectSet, class_loader};

/// How objects are grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistogramGrouping {
    /// By class.
    #[default]
    Class,
    /// By class and every superclass: a class's row counts its own objects and its
    /// subclasses'.
    Superclass,
    /// By the loader of the object's class.
    ClassLoader,
    /// By the package of the object's class (of the element class for arrays).
    Package,
}

/// Row order, largest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistogramSort {
    #[default]
    Shallow,
    Count,
    Retained,
}

/// Which objects are counted.
#[derive(Debug, Clone, Copy)]
pub enum HistogramScope<'s> {
    /// Every object (graph stage) or every reachable one (full stage).
    Heap,
    /// The members of a set, reachable or not.
    Set(&'s ObjectSet),
    /// The objects no GC root keeps alive (needs the full stage).
    Unreachable,
}

/// What to compute and list.
#[derive(Debug, Clone, Copy, Default)]
pub struct HistogramOptions<'p> {
    pub grouping: HistogramGrouping,
    pub sort: HistogramSort,
    /// Only groups whose label matches.
    pub filter: Option<&'p Pattern>,
    /// Only groups with at least this many objects.
    pub min_objects: u64,
    /// Only groups whose retained size is known and at least this (0: no condition).
    pub min_retained: u64,
    /// Compute retained sizes (with the full stage; never for superclass groups or
    /// unreachable objects).
    pub retained: bool,
}

/// One group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistogramRow<'v> {
    /// The class (class and superclass groups) or the loader object; `None` for packages.
    pub key_id: Option<u32>,
    /// The class name, the loader's class name, or the package (`""` for none).
    pub label: &'v str,
    /// For superclass groups, the superclass's class id.
    pub parent_id: Option<u32>,
    pub objects: u64,
    pub shallow_bytes: u64,
    /// The group's retained size, a lower bound (see the module documentation).
    pub retained_bytes: Option<u64>,
}

/// The histogram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Histogram<'v> {
    /// `all`, `reachable`, `set` or `unreachable`.
    pub objects_counted: &'static str,
    pub grouping: HistogramGrouping,
    /// Groups with objects counted, before the filters.
    pub groups: u64,
    /// Objects counted and their shallow bytes, before the filters.
    pub objects: u64,
    pub shallow_bytes: u64,
    /// The groups that pass the filters, in the order asked for.
    pub rows: Vec<HistogramRow<'v>>,
}

/// The histogram of `scope`.
pub fn histogram<'v>(
    view: &IndexView<'v>,
    scope: HistogramScope<'_>,
    opts: &HistogramOptions<'_>,
) -> Result<Histogram<'v>, QueryError> {
    let nc = view.classes.len();
    let full = view.full.as_ref();
    let (counted, per_class): (&'static str, PerClass<'_>) = match scope {
        HistogramScope::Heap => match full {
            Some(f) => ("reachable", PerClass::Stored(f.reachable_histogram)),
            None => ("all", PerClass::Stored(view.histogram.as_slice())),
        },
        HistogramScope::Set(set) => ("set", PerClass::Owned(set_counts(view, set, nc))),
        HistogramScope::Unreachable => {
            let f = full.ok_or(QueryError::NoFullStage)?;
            let mut v = vec![[0u64; 2]; nc];
            for u in f.unreachable {
                if let Some(e) = v.get_mut(u.class as usize) {
                    *e = [u.objects, u.shallow_bytes];
                }
            }
            ("unreachable", PerClass::Owned(v))
        }
    };
    let per_class = per_class.as_slice();
    let groups = Groups::new(view, opts.grouping);
    let mut rows = groups.rows(view, per_class);
    let objects = per_class.iter().map(|h| h[0]).sum();
    let shallow_bytes = per_class.iter().map(|h| h[1]).sum();
    let wants_retained = opts.retained
        && opts.grouping != HistogramGrouping::Superclass
        && !matches!(scope, HistogramScope::Unreachable);
    if wants_retained && let Some(f) = full {
        let sums = match (scope, opts.grouping) {
            (HistogramScope::Heap, HistogramGrouping::Class) => f.class_retained.to_vec(),
            (HistogramScope::Set(set), _) => {
                set_group_retained(view, f, set, groups.count, &groups.of_class)
            }
            _ => heap_group_retained(view, f, groups.count, &groups.of_class)?,
        };
        for r in &mut rows {
            r.1.retained_bytes = Some(sums.get(r.0).copied().unwrap_or(0));
        }
    }
    let group_count = rows.len() as u64;
    let mut rows: Vec<HistogramRow<'v>> = rows
        .into_iter()
        .map(|r| r.1)
        .filter(|r| {
            opts.filter.is_none_or(|p| p.is_match(r.label))
                && r.objects >= opts.min_objects
                && (opts.min_retained == 0
                    || r.retained_bytes.is_some_and(|x| x >= opts.min_retained))
        })
        .collect();
    let key = |r: &HistogramRow<'_>| match opts.sort {
        HistogramSort::Shallow => r.shallow_bytes,
        HistogramSort::Count => r.objects,
        HistogramSort::Retained => r.retained_bytes.unwrap_or(0),
    };
    rows.sort_by(|x, y| {
        key(y)
            .cmp(&key(x))
            .then(x.label.cmp(y.label))
            .then(x.key_id.cmp(&y.key_id))
    });
    Ok(Histogram {
        objects_counted: counted,
        grouping: opts.grouping,
        groups: group_count,
        objects,
        shallow_bytes,
        rows,
    })
}

/// `[objects, shallow bytes]` per class.
enum PerClass<'a> {
    Stored(&'a [[u64; 2]]),
    Owned(Vec<[u64; 2]>),
}

impl PerClass<'_> {
    fn as_slice(&self) -> &[[u64; 2]] {
        match self {
            Self::Stored(s) => s,
            Self::Owned(v) => v,
        }
    }
}

/// Per-class counts of a set's members: one pass, split by id range across workers, each with
/// its own per-class array.
fn set_counts(view: &IndexView<'_>, set: &ObjectSet, nc: usize) -> Vec<[u64; 2]> {
    let parts = set.map_ranges(|it| {
        let mut v = vec![[0u64; 2]; nc];
        for id in it {
            if let Some(e) = view.class_of(id).and_then(|c| v.get_mut(c as usize)) {
                e[0] += 1;
                e[1] += view.shallow_of(id).unwrap_or(0);
            }
        }
        v
    });
    let mut total = vec![[0u64; 2]; nc];
    for p in parts {
        for (t, x) in total.iter_mut().zip(p) {
            t[0] += x[0];
            t[1] += x[1];
        }
    }
    total
}

/// The groups of one grouping: each class's group and each group's key and label.
struct Groups<'v> {
    grouping: HistogramGrouping,
    /// Group of each class ([`NONE`] for none).
    of_class: Vec<u32>,
    count: usize,
    /// Per group: key id and label.
    keys: Vec<(Option<u32>, &'v str)>,
}

impl<'v> Groups<'v> {
    fn new(view: &IndexView<'v>, grouping: HistogramGrouping) -> Self {
        let classes = view.classes;
        let nc = u32::try_from(classes.len()).unwrap_or(u32::MAX);
        let name = |c: u32| classes.get(c).map_or("?", |i| i.name.as_str());
        let mut keys: Vec<(Option<u32>, &'v str)> = Vec::new();
        let of_class: Vec<u32> = match grouping {
            HistogramGrouping::Class | HistogramGrouping::Superclass => {
                keys = (0..nc).map(|c| (Some(c), name(c))).collect();
                (0..nc).collect()
            }
            HistogramGrouping::ClassLoader => {
                let mut index: HashMap<u32, u32> = HashMap::new();
                (0..nc)
                    .map(|c| {
                        let loader = class_loader(view, c).unwrap_or(NONE);
                        *index.entry(loader).or_insert_with(|| {
                            let label = view.class_of(loader).map_or("?", |lc| name(lc));
                            keys.push(((loader != NONE).then_some(loader), label));
                            u32::try_from(keys.len() - 1).unwrap_or(NONE)
                        })
                    })
                    .collect()
            }
            HistogramGrouping::Package => {
                let mut index: HashMap<&'v str, u32> = HashMap::new();
                (0..nc)
                    .map(|c| {
                        let p = package(name(c));
                        *index.entry(p).or_insert_with(|| {
                            keys.push((None, p));
                            u32::try_from(keys.len() - 1).unwrap_or(NONE)
                        })
                    })
                    .collect()
            }
        };
        Self {
            grouping,
            of_class,
            count: keys.len(),
            keys,
        }
    }

    /// The groups with objects, as `(group, row)`.
    fn rows(&self, view: &IndexView<'v>, per_class: &[[u64; 2]]) -> Vec<(usize, HistogramRow<'v>)> {
        let mut sums = vec![[0u64; 2]; self.count];
        for (c, h) in per_class.iter().enumerate() {
            if h[0] == 0 {
                continue;
            }
            if self.grouping == HistogramGrouping::Superclass {
                // The class and each superclass (the chain is at most as long as the table).
                let mut x = u32::try_from(c).ok();
                for _ in 0..=view.classes.len() {
                    let Some(k) = x else { break };
                    if let Some(s) = sums.get_mut(k as usize) {
                        s[0] += h[0];
                        s[1] += h[1];
                    }
                    x = superclass(view, k);
                }
                continue;
            }
            if let Some(s) = self.of_class.get(c).and_then(|&g| sums.get_mut(g as usize)) {
                s[0] += h[0];
                s[1] += h[1];
            }
        }
        sums.iter()
            .enumerate()
            .filter(|(_, s)| s[0] > 0)
            .map(|(g, s)| {
                let (key_id, label) = self.keys.get(g).copied().unwrap_or((None, "?"));
                let parent_id = match (self.grouping, key_id) {
                    (HistogramGrouping::Superclass, Some(c)) => superclass(view, c),
                    _ => None,
                };
                (
                    g,
                    HistogramRow {
                        key_id,
                        label,
                        parent_id,
                        objects: s[0],
                        shallow_bytes: s[1],
                        retained_bytes: None,
                    },
                )
            })
            .collect()
    }
}

fn superclass(view: &IndexView<'_>, class: u32) -> Option<u32> {
    view.classes
        .get(class)
        .and_then(|i| i.super_index.filter(|_| i.super_address != 0))
}

/// Lower-bound retained size of each group over the whole heap: one pass over the
/// dominator-tree order.
fn heap_group_retained(
    view: &IndexView<'_>,
    f: &FullView<'_>,
    groups: usize,
    of_class: &[u32],
) -> Result<Vec<u64>, QueryError> {
    let group = |v: u32| {
        view.class_of(v)
            .and_then(|c| of_class.get(c as usize).copied())
            .unwrap_or(NONE)
    };
    verne_graph::group_retained(
        f.dom_order,
        f.dom_pos,
        f.idom,
        f.subtree,
        f.retained,
        groups,
        group,
    )
    .map_err(|e| QueryError::Engine(e.into()))
}

/// Lower-bound retained size of each group over a set's members.
fn set_group_retained(
    view: &IndexView<'_>,
    f: &FullView<'_>,
    set: &ObjectSet,
    groups: usize,
    of_class: &[u32],
) -> Vec<u64> {
    let group_of = |v: u32| {
        view.class_of(v)
            .and_then(|c| of_class.get(c as usize).copied())
            .unwrap_or(NONE)
    };
    if set.is_bitmap() {
        // A large set: the pass over the whole order, counting members only.
        let group = |v: u32| if set.contains(v) { group_of(v) } else { NONE };
        return verne_graph::group_retained(
            f.dom_order,
            f.dom_pos,
            f.idom,
            f.subtree,
            f.retained,
            groups,
            group,
        )
        .unwrap_or_else(|_| vec![0; groups]);
    }
    // A small set: its reachable members in dominator-tree preorder; a member counts unless an
    // earlier member of its group covers its position (subtrees nest, as in the whole pass).
    // Copy: 8 bytes per member of a list-form set.
    let mut at: Vec<(u32, u32)> = set
        .iter()
        .filter_map(|v| {
            let p = f.dom_pos.get(v as usize).copied().unwrap_or(NONE);
            (p != NONE).then_some((p, v))
        })
        .collect();
    at.sort_unstable();
    let mut cover = vec![0u32; groups];
    let mut sum = vec![0u64; groups];
    for (p, v) in at {
        let g = group_of(v) as usize;
        let Some(c) = cover.get_mut(g) else { continue };
        if p < *c {
            continue;
        }
        *c = p.saturating_add(f.subtree.get(v as usize).copied().unwrap_or(1));
        if let Some(s) = sum.get_mut(g) {
            *s += f.retained.get(v as usize).copied().unwrap_or(0);
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_graph::{NONE, VIRTUAL_ROOT};
    use verne_hprof::GcRootKind;
    use verne_index::HeapView;

    use super::{
        HistogramGrouping as G, HistogramOptions, HistogramScope, HistogramSort, histogram,
    };
    use crate::pattern::Pattern;
    use crate::sets::ObjectSet;
    use crate::testheap::{C_OBJECT, Rng, random_heap};

    /// A group key per object for each grouping but superclass (brute force).
    fn key(v: &HeapView<'_>, id: u32, g: G) -> String {
        let c = v.class_of(id).unwrap();
        let name = v.classes.get(c).unwrap().name.as_str();
        match g {
            G::Class => name.to_owned(),
            G::Package => crate::domtree::package(name).to_owned(),
            G::ClassLoader => format!("{:?}", crate::sets::class_loader(v, c)),
            G::Superclass => unreachable!(),
        }
    }

    fn row_key(r: &super::HistogramRow<'_>, g: G) -> String {
        if g == G::ClassLoader {
            format!("{:?}", r.key_id)
        } else {
            r.label.to_owned()
        }
    }

    /// Lower bound by brute force: members whose dominator chain holds no member of the same
    /// group.
    fn lower_bound(v: &HeapView<'_>, members: &[u32], g: G, want: &str) -> u64 {
        let f = v.full.as_ref().unwrap();
        let inside = |x: u32| members.contains(&x) && key(v, x, g) == want;
        members
            .iter()
            .filter(|&&m| inside(m) && f.dom_pos[m as usize] != NONE)
            .filter(|&&m| {
                let mut u = f.idom[m as usize];
                while u != VIRTUAL_ROOT && u != NONE {
                    if inside(u) {
                        return false;
                    }
                    u = f.idom[u as usize];
                }
                true
            })
            .map(|&m| f.retained[m as usize])
            .sum()
    }

    #[test]
    fn groups_add_up_and_lower_bounds_match_brute_force() {
        let mut rng = Rng(0x0041_5706_42A4);
        for case in 0..120 {
            let n = 1 + rng.below(if case % 10 == 0 { 120 } else { 30 });
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let reachable: Vec<u32> = (0..v.objects)
                .filter(|&i| f.dom_pos[i as usize] != NONE)
                .collect();
            let some: Vec<u32> = (0..v.objects).filter(|_| rng.below(3) == 0).collect();
            let set = ObjectSet::from_ids(v.objects, some.iter().copied()).unwrap();
            for (scope, members) in [
                (HistogramScope::Heap, &reachable),
                (HistogramScope::Set(&set), &some),
            ] {
                for g in [G::Class, G::ClassLoader, G::Package, G::Superclass] {
                    let opts = HistogramOptions {
                        grouping: g,
                        retained: true,
                        ..HistogramOptions::default()
                    };
                    let hist = histogram(&v, scope, &opts).unwrap();
                    assert_eq!(hist.objects, members.len() as u64, "case {case}");
                    let shallow: u64 = members.iter().map(|&m| v.shallow_of(m).unwrap()).sum();
                    assert_eq!(hist.shallow_bytes, shallow);
                    if g == G::Superclass {
                        // java.lang.Object's row holds every instance; class objects are
                        // instances of java.lang.Class, a subclass.
                        let object = hist.rows.iter().find(|r| r.label == "java.lang.Object");
                        assert_eq!(object.map_or(0, |r| r.objects), hist.objects);
                        assert!(hist.rows.iter().all(|r| r.retained_bytes.is_none()));
                        continue;
                    }
                    assert_eq!(
                        hist.rows.iter().map(|r| r.objects).sum::<u64>(),
                        hist.objects
                    );
                    assert_eq!(
                        hist.rows.iter().map(|r| r.shallow_bytes).sum::<u64>(),
                        shallow
                    );
                    for r in &hist.rows {
                        let k = row_key(r, g);
                        let n = members.iter().filter(|&&m| key(&v, m, g) == k).count() as u64;
                        assert_eq!(r.objects, n, "case {case} {g:?} {k}");
                        assert_eq!(
                            r.retained_bytes,
                            Some(lower_bound(&v, members, g, &k)),
                            "case {case} {g:?} {k}"
                        );
                    }
                }
            }
            // Whole heap by class: the stored figures.
            let all = ObjectSet::from_ids(v.objects, reachable.iter().copied()).unwrap();
            let opts = HistogramOptions {
                retained: true,
                ..HistogramOptions::default()
            };
            let a = histogram(&v, HistogramScope::Heap, &opts).unwrap();
            let b = histogram(&v, HistogramScope::Set(&all), &opts).unwrap();
            assert_eq!(a.rows, b.rows, "case {case}");
        }
    }

    #[test]
    fn filters_sorting_unreachable_and_the_graph_stage() {
        let mut h = crate::testheap::TestHeap::new();
        let map = h.class("com.example.Map", C_OBJECT, &["next"]);
        let list = h.class("com.example.List", C_OBJECT, &["next"]);
        let m2 = h.object(map, &[0]);
        let m1 = h.object(map, &[m2]);
        let l1 = h.object(list, &[m1]);
        let _lost = h.object(list, &[0]);
        h.root(GcRootKind::JniGlobal, l1);
        let built = h.build();
        let v = built.view();
        let find = Pattern::find("example").unwrap();
        let opts = HistogramOptions {
            filter: Some(&find),
            retained: true,
            sort: HistogramSort::Count,
            ..HistogramOptions::default()
        };
        let hist = histogram(&v, HistogramScope::Heap, &opts).unwrap();
        let labels: Vec<&str> = hist.rows.iter().map(|r| r.label).collect();
        assert_eq!(labels, ["com.example.Map", "com.example.List"]);
        assert!(hist.groups > 2, "groups counts before the filter");
        let map_row = &hist.rows[0];
        assert_eq!(map_row.objects, 2);
        // m1 dominates m2: the class retains m1's subtree once.
        let f = v.full.as_ref().unwrap();
        assert_eq!(
            map_row.retained_bytes,
            Some(f.retained[built.id(m1) as usize])
        );
        let min = HistogramOptions {
            min_objects: 2,
            ..opts
        };
        assert_eq!(
            histogram(&v, HistogramScope::Heap, &min)
                .unwrap()
                .rows
                .len(),
            1
        );
        let min = HistogramOptions {
            min_retained: u64::MAX,
            ..opts
        };
        assert_eq!(histogram(&v, HistogramScope::Heap, &min).unwrap().rows, []);

        let un = histogram(&v, HistogramScope::Unreachable, &opts).unwrap();
        assert_eq!(un.objects_counted, "unreachable");
        assert_eq!(un.rows.len(), 1);
        assert_eq!(un.rows[0].label, "com.example.List");
        assert_eq!(un.rows[0].retained_bytes, None);

        let g = built.graph_view();
        let all = histogram(&g, HistogramScope::Heap, &opts).unwrap();
        assert_eq!(all.objects_counted, "all");
        assert_eq!(
            all.rows[1].objects, 2,
            "both lists, the unreachable one too"
        );
        assert!(all.rows.iter().all(|r| r.retained_bytes.is_none()));
        assert!(histogram(&g, HistogramScope::Unreachable, &opts).is_err());

        let empty = ObjectSet::empty(v.objects);
        let e = histogram(&v, HistogramScope::Set(&empty), &opts).unwrap();
        assert_eq!((e.objects, e.rows.len()), (0, 0));
    }
}

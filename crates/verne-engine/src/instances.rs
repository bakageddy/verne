//! The objects of a class: one pass over every object's first reference (its class), split
//! across workers. With the full stage, reachable objects only (as the histogram counts them)
//! and largest retained size first; with the graph stage, every object in id (file) order.
//!
//! Memory: a flag per class and, per worker, the best `offset + limit` objects.
//!
//! [`instances_of`] and [`sort_instances`] are the building blocks of a list a view pages
//! through: every instance's id (one `u32` each), in the order asked for.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use serde::Serialize;
use verne_graph::NONE;
use verne_index::HeapView as IndexView;

use crate::inspect::{ObjectBrief, brief};
use crate::objects::{Objects, QueryError};
use crate::pattern::Pattern;

/// Objects per task of the instance scan.
const SCAN_CHUNK: u32 = 1 << 20;

/// The objects whose class is `class`, ascending ids (class objects are instances of
/// `java.lang.Class`). With `reachable_only` and the full stage, reachable ones only. One pass
/// over every object's first outbound edge, split across the workers; no per-class index is
/// built. The result holds one `u32` per instance.
pub fn instances_of(view: &IndexView<'_>, class: u32, reachable_only: bool) -> Vec<u32> {
    let n = view.objects;
    let full = view.full.as_ref().filter(|_| reachable_only);
    let tasks = n.div_ceil(SCAN_CHUNK) as usize;
    let parts = crate::par::map_tasks(tasks, |t| {
        let lo = u32::try_from(t)
            .unwrap_or(u32::MAX)
            .saturating_mul(SCAN_CHUNK);
        let hi = lo.saturating_add(SCAN_CHUNK).min(n);
        (lo..hi)
            .filter(|&id| view.class_of(id) == Some(class))
            .filter(|&id| full.is_none_or(|f| f.is_reachable(id)))
            .collect::<Vec<u32>>()
    });
    parts.concat()
}

/// The order of an instance list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceOrder {
    /// Object id (file order).
    Id,
    Shallow,
    /// Retained size (0 for every object without the full stage).
    Retained,
}

/// Sorts `ids` by `order`, ties by id ascending.
pub fn sort_instances(
    view: &IndexView<'_>,
    ids: &mut [u32],
    order: InstanceOrder,
    descending: bool,
) {
    let retained = view.full.as_ref().map_or(&[][..], |f| f.retained);
    let key = |id: u32| match order {
        InstanceOrder::Id => u64::from(id),
        InstanceOrder::Shallow => view.shallow_of(id).unwrap_or(0),
        InstanceOrder::Retained => retained.get(id as usize).copied().unwrap_or(0),
    };
    // Parallel for many ids (a comparison reads two keys at random, so a long list is bound
    // by memory latency, which more threads hide); the same order either way, as keys are
    // unique with the id.
    #[cfg(feature = "parallel")]
    if ids.len() >= PARALLEL_SORT_MIN {
        use rayon::slice::ParallelSliceMut;
        if order == InstanceOrder::Id {
            ids.par_sort_unstable();
            if descending {
                ids.reverse();
            }
        } else if descending {
            ids.par_sort_unstable_by_key(|&id| (Reverse(key(id)), id));
        } else {
            ids.par_sort_unstable_by_key(|&id| (key(id), id));
        }
        return;
    }
    if order == InstanceOrder::Id {
        ids.sort_unstable();
        if descending {
            ids.reverse();
        }
    } else if descending {
        ids.sort_unstable_by_key(|&id| (Reverse(key(id)), id));
    } else {
        ids.sort_unstable_by_key(|&id| (key(id), id));
    }
}

/// Ids from which [`sort_instances`] sorts in parallel.
#[cfg(feature = "parallel")]
const PARALLEL_SORT_MIN: usize = if cfg!(test) { 4 } else { 1 << 16 };

/// What to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstanceOptions {
    /// Also the instances of subclasses.
    pub subclasses: bool,
    pub offset: u64,
    pub limit: usize,
    /// Characters of each string shown (0: none read).
    pub string_chars: usize,
}

impl Default for InstanceOptions {
    fn default() -> Self {
        Self {
            subclasses: false,
            offset: 0,
            limit: 25,
            string_chars: 0,
        }
    }
}

/// A class whose instances are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClassCount<'v> {
    pub class_id: u32,
    pub class: &'v str,
    /// Objects counted (reachable ones with the full stage, all otherwise).
    pub objects: u64,
    pub shallow_bytes: u64,
    /// With the full stage: the class's retained size as the index stores it (instances not
    /// dominated by another instance of the class).
    pub retained_bytes: Option<u64>,
}

/// A page of instances.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstancePage<'v> {
    /// `reachable` with the full stage, `all` with the graph stage only.
    pub objects_counted: &'static str,
    /// `retained` (largest first) or `id`.
    pub order: &'static str,
    /// The classes matched, largest count first.
    pub classes: Vec<ClassCount<'v>>,
    /// Objects of those classes.
    pub total: u64,
    pub total_shallow_bytes: u64,
    pub offset: u64,
    pub instances: Vec<ObjectBrief<'v>>,
}

/// The classes named `name` (several loaders may define one), with their subclasses if asked.
pub fn classes_named(view: &IndexView<'_>, name: &str, subclasses: bool) -> Vec<u32> {
    let named: Vec<u32> = view.classes.by_name(name).collect();
    if !subclasses || named.is_empty() {
        return named;
    }
    let classes = view.classes;
    (0..u32::try_from(classes.len()).unwrap_or(u32::MAX))
        .filter(|&c| {
            let mut x = Some(c);
            for _ in 0..=classes.len() {
                match x {
                    Some(v) if named.contains(&v) => return true,
                    Some(v) => {
                        x = classes
                            .get(v)
                            .and_then(|i| i.super_index.filter(|_| i.super_address != 0));
                    }
                    None => return false,
                }
            }
            false
        })
        .collect()
}

/// One worker's share of the pass.
struct Part {
    count: u64,
    shallow: u64,
    /// Full stage: min-heap of the best `(retained, Reverse(id))`. Graph stage: the first ids.
    best: BinaryHeap<Reverse<(u64, Reverse<u32>)>>,
    first: Vec<u32>,
}

/// The instances of the classes named `name`.
#[allow(clippy::too_many_lines)]
pub fn instances<'v>(
    objects: &Objects<'v, '_>,
    name: &str,
    opts: &InstanceOptions,
) -> Result<InstancePage<'v>, QueryError> {
    instances_where(objects, name, opts, &RowFilter::default())
}

/// Which rows a list keeps, as the histogram's `filter` and `min_retained` do.
#[derive(Debug, Clone, Copy, Default)]
pub struct RowFilter<'p> {
    /// Rows whose name (an object's class name, a group's label) matches.
    pub name: Option<&'p Pattern>,
    /// Rows retaining at least this many bytes (needs the full stage).
    pub min_retained: u64,
}

impl RowFilter<'_> {
    /// Whether it keeps a row of this name and retained size.
    pub fn keeps(&self, name: &str, retained: u64) -> bool {
        retained >= self.min_retained && self.name.is_none_or(|p| p.is_match(name))
    }
}

/// [`instances`], of the classes whose name `filter` matches (with `subclasses`, a class
/// named `name` need not match), and only instances retaining at least its `min_retained`
/// (with the full stage). `total` counts the instances kept; `classes` lists the classes kept.
pub fn instances_where<'v>(
    objects: &Objects<'v, '_>,
    name: &str,
    opts: &InstanceOptions,
    filter: &RowFilter<'_>,
) -> Result<InstancePage<'v>, QueryError> {
    let view = objects.view;
    let mut matched = classes_named(view, name, opts.subclasses);
    if matched.is_empty() {
        return Err(QueryError::NoClass(name.to_owned()));
    }
    if let Some(p) = filter.name {
        matched.retain(|&c| p.is_match(objects.class_name(c)));
    }
    let mut wanted = vec![false; view.classes.len()];
    for &c in &matched {
        if let Some(w) = wanted.get_mut(c as usize) {
            *w = true;
        }
    }
    let full = view.full.as_ref();
    let keep = usize::try_from(opts.offset)
        .unwrap_or(usize::MAX)
        .saturating_add(opts.limit);
    let n = view.objects;
    let tasks = (crate::par::workers() * 4).clamp(1, (n as usize / (1 << 16)).max(1));
    let chunk = n.div_ceil(u32::try_from(tasks).unwrap_or(1)).max(1);
    let out = view.outbound;
    let parts = crate::par::map_tasks(tasks, |t| {
        let lo = u32::try_from(t)
            .unwrap_or(u32::MAX)
            .saturating_mul(chunk)
            .min(n);
        let hi = lo.saturating_add(chunk).min(n);
        let mut p = Part {
            count: 0,
            shallow: 0,
            best: BinaryHeap::new(),
            first: Vec::new(),
        };
        for id in lo..hi {
            let s = out.offsets.start(id as usize);
            if s == out.offsets.start(id as usize + 1) {
                continue;
            }
            let class = usize::try_from(s)
                .ok()
                .and_then(|s| out.targets.get(s))
                .copied()
                .unwrap_or(NONE);
            if !wanted.get(class as usize).copied().unwrap_or(false) {
                continue;
            }
            if let Some(f) = full {
                if f.dom_pos.get(id as usize).is_none_or(|&p| p == NONE) {
                    continue;
                }
                let r = f.retained.get(id as usize).copied().unwrap_or(0);
                if r < filter.min_retained {
                    continue;
                }
                p.best.push(Reverse((r, Reverse(id))));
                if p.best.len() > keep {
                    p.best.pop();
                }
            } else if p.first.len() < keep {
                p.first.push(id);
            }
            p.count += 1;
            p.shallow += view.shallow_of(id).unwrap_or(0);
        }
        p
    });
    let total = parts.iter().map(|p| p.count).sum();
    let total_shallow_bytes = parts.iter().map(|p| p.shallow).sum();
    let ids: Vec<u32> = if full.is_some() {
        let mut all: Vec<(u64, u32)> = parts
            .into_iter()
            .flat_map(|p| p.best.into_iter().map(|Reverse((r, Reverse(id)))| (r, id)))
            .collect();
        all.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        all.into_iter().map(|e| e.1).collect()
    } else {
        parts.into_iter().flat_map(|p| p.first).collect()
    };
    let mut instances = Vec::with_capacity(opts.limit.min(ids.len()));
    for &id in ids
        .iter()
        .skip(usize::try_from(opts.offset).unwrap_or(usize::MAX))
        .take(opts.limit)
    {
        instances.push(brief(objects, id, opts.string_chars)?);
    }
    let classes = class_counts(objects, &matched, filter.name.is_some());
    Ok(InstancePage {
        objects_counted: if full.is_some() { "reachable" } else { "all" },
        order: if full.is_some() { "retained" } else { "id" },
        classes,
        total,
        total_shallow_bytes,
        offset: opts.offset,
        instances,
    })
}

/// The figures of the classes `matched`, largest count first; those without objects are left
/// out, unless the one class asked for is (and no filter chose it).
fn class_counts<'v>(
    objects: &Objects<'v, '_>,
    matched: &[u32],
    filtered: bool,
) -> Vec<ClassCount<'v>> {
    let view = objects.view;
    let full = view.full.as_ref();
    let mut classes: Vec<ClassCount<'v>> = matched
        .iter()
        .map(|&c| {
            let (objects_n, shallow) = match full {
                Some(f) => f
                    .reachable_histogram
                    .get(c as usize)
                    .map_or((0, 0), |h| (h[0], h[1])),
                None => (view.histogram.instances(c), view.histogram.shallow_bytes(c)),
            };
            ClassCount {
                class_id: c,
                class: objects.class_name(c),
                objects: objects_n,
                shallow_bytes: shallow,
                retained_bytes: full
                    .map(|f| f.class_retained.get(c as usize).copied().unwrap_or(0)),
            }
        })
        .filter(|c| c.objects > 0 || (matched.len() == 1 && !filtered))
        .collect();
    classes.sort_by(|a, b| b.objects.cmp(&a.objects).then(a.class_id.cmp(&b.class_id)));
    classes
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::cmp::Reverse;

    use super::{InstanceOrder, sort_instances};
    use crate::testheap::{Rng, random_heap};

    #[test]
    fn sorts_match_sequential_sorts() {
        let mut rng = Rng(0x0502_71D5);
        for case in 0..200 {
            let n = 1 + rng.below(if case % 10 == 0 { 600 } else { 60 });
            let (h, _) = random_heap(&mut rng, n);
            let built = h.build();
            let v = built.view();
            let f = v.full.as_ref().unwrap();
            let mut ids: Vec<u32> = (0..v.objects).filter(|_| rng.below(3) > 0).collect();
            for i in (1..ids.len()).rev() {
                let j = rng.below(u32::try_from(i + 1).unwrap()) as usize;
                ids.swap(i, j);
            }
            for order in [
                InstanceOrder::Id,
                InstanceOrder::Shallow,
                InstanceOrder::Retained,
            ] {
                for descending in [false, true] {
                    let key = |id: u32| match order {
                        InstanceOrder::Id => u64::from(id),
                        InstanceOrder::Retained => f.retained[id as usize],
                        InstanceOrder::Shallow => v.shallow_of(id).unwrap(),
                    };
                    let mut want = ids.clone();
                    if descending {
                        want.sort_by_key(|&id| (Reverse(key(id)), id));
                    } else {
                        want.sort_by_key(|&id| (key(id), id));
                    }
                    let mut got = ids.clone();
                    sort_instances(&v, &mut got, order, descending);
                    assert_eq!(got, want, "case {case}");
                }
            }
        }
    }
}

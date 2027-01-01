//! Big drops in the dominator tree (Eclipse MAT's "Big Drops in Dominator Tree"): the
//! accumulation points, objects whose retained size is much more than any one of their
//! children's, where many small objects add up.
//!
//! MAT's definition, with its defaults (threshold 1% of the used heap, skip pattern
//! [`crate::JDK_CLASSES`]), described in our words: walk down from the virtual root. At a
//! node, compare its retained size with its largest child's. If the difference (what the
//! node keeps apart from that child) is above the threshold, the node is a drop: it is listed
//! (unless the walk is still on the single path down from the root, the first level, which
//! MAT does not list), and every child above the threshold is walked, its drops nested
//! under this one. Otherwise the walk moves on to the largest child in the node's place, at
//! the same level. A node without children above the threshold is listed when it is itself
//! above it (below the first level).
//!
//! Each listed node has a "dominator": the first object, starting at the node itself and
//! going up the dominator tree, whose technical name (`name @ 0xaddress`, `class name @
//! 0xaddress` for class objects) the skip pattern does not match, or none (the root) when
//! every one matches.
//!
//! One walk over the dominator-tree order: children are found from subtree sizes, the stack
//! holds one entry per level, and nothing is allocated per object.

use serde::Serialize;
use verne_graph::{NONE, VIRTUAL_ROOT};
use verne_index::HeapView as IndexView;

use crate::objects::QueryError;
use crate::pattern::Pattern;

/// One accumulation point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BigDrop {
    pub object: u32,
    pub retained_bytes: u64,
    /// Objects it dominates directly.
    pub children: u64,
    /// Its dominator (see the module documentation); `None` for the root.
    pub dominator: Option<u32>,
    /// The dominator's retained size (the used heap for the root).
    pub dominator_retained_bytes: u64,
    /// Nesting: 0 for the outermost drops.
    pub depth: u32,
    /// The drop this one is nested under (an index into the list).
    pub parent: Option<usize>,
}

/// The big drops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BigDrops {
    /// The used heap (reachable objects' shallow sizes) and the threshold in bytes.
    pub used_heap_bytes: u64,
    pub threshold_bytes: u64,
    /// In walk order (a drop before the ones nested in it).
    pub drops: Vec<BigDrop>,
}

/// A node of the walk.
struct Entry {
    node: u32,
    size: u64,
    /// Positions of the children: the next one to walk, and the end.
    next: u32,
    end: u32,
    started: bool,
}

/// The big drops of the heap (needs the full stage): threshold `percent` of the used heap,
/// dominators found with `skip`.
pub fn big_drops(
    view: &IndexView<'_>,
    percent: u32,
    skip: Option<&Pattern>,
) -> Result<BigDrops, QueryError> {
    let f = view.full.as_ref().ok_or(QueryError::NoFullStage)?;
    let used = f.reachable_bytes;
    let threshold = u64::from(percent).saturating_mul(used) / 100;
    let n = u32::try_from(f.dom_order.len()).unwrap_or(u32::MAX);
    let at = |p: u32| f.dom_order.get(p as usize).copied().unwrap_or(NONE);
    let retained = |v: u32| f.retained.get(v as usize).copied().unwrap_or(0);
    let subtree = |v: u32| f.subtree.get(v as usize).copied().unwrap_or(1);
    let entry = |v: u32| {
        let p = f.dom_pos.get(v as usize).copied().unwrap_or(NONE);
        Entry {
            node: v,
            size: retained(v),
            next: p.saturating_add(1),
            end: p.saturating_add(subtree(v)).min(n),
            started: false,
        }
    };
    let children = |e: &Entry| {
        let (mut p, mut k) = (e.next, 0u64);
        while p < e.end {
            k += 1;
            p = p.saturating_add(subtree(at(p)));
        }
        k
    };
    let mut drops: Vec<BigDrop> = Vec::new();
    // The open drops (indexes into `drops`); the walk's root is below them all.
    let mut open: Vec<usize> = Vec::new();
    let mut stack = vec![Entry {
        node: VIRTUAL_ROOT,
        size: used,
        next: 0,
        end: n,
        started: false,
    }];
    let report = |e: &Entry, open: &[usize], drops: &mut Vec<BigDrop>| -> usize {
        let dominator = dominator_of(view, f.idom, skip, e.node);
        drops.push(BigDrop {
            object: e.node,
            retained_bytes: e.size,
            children: children(e),
            dominator,
            dominator_retained_bytes: dominator.map_or(used, retained),
            depth: u32::try_from(open.len()).unwrap_or(u32::MAX),
            parent: open.last().copied(),
        });
        drops.len() - 1
    };
    let depth = |stack: &Vec<Entry>| stack.len();
    while !stack.is_empty() {
        let levels = depth(&stack);
        let Some(e) = stack.last_mut() else { break };
        if !e.started {
            e.started = true;
            if e.next >= e.end {
                if e.size > threshold && levels > 1 {
                    report(e, &open, &mut drops);
                }
                stack.pop();
                continue;
            }
            let first = at(e.next);
            if e.size.saturating_sub(retained(first)) > threshold {
                if levels > 1 {
                    let i = report(e, &open, &mut drops);
                    open.push(i);
                }
            } else {
                *e = entry(first);
                continue;
            }
        }
        if e.next < e.end {
            let c = at(e.next);
            if retained(c) > threshold {
                e.next = e.next.saturating_add(subtree(c));
                stack.push(entry(c));
                continue;
            }
        }
        let node = e.node;
        stack.pop();
        if open
            .last()
            .and_then(|&i| drops.get(i))
            .is_some_and(|d| d.object == node)
        {
            open.pop();
        }
    }
    Ok(BigDrops {
        used_heap_bytes: used,
        threshold_bytes: threshold,
        drops,
    })
}

/// The first object from `v` up whose technical name `skip` does not match.
fn dominator_of(view: &IndexView<'_>, idom: &[u32], skip: Option<&Pattern>, v: u32) -> Option<u32> {
    let Some(skip) = skip else { return Some(v) };
    let mut x = v;
    let mut name = String::new();
    // At most as many steps as the tree is deep.
    for _ in 0..=idom.len() {
        if x == VIRTUAL_ROOT || x == NONE {
            return None;
        }
        name.clear();
        technical_name(view, x, &mut name);
        if !skip.is_match(&name) {
            return Some(x);
        }
        x = idom.get(x as usize).copied().unwrap_or(NONE);
    }
    None
}

/// MAT's technical name of an object: `name @ 0xaddress`, `class name @ 0xaddress` for
/// class objects.
pub(crate) fn technical_name(view: &IndexView<'_>, id: u32, out: &mut String) {
    use std::fmt::Write as _;
    let name = |c: u32| view.classes.get(c).map_or("?", |i| i.name.as_str());
    let address = view.address_of(id).unwrap_or(0);
    if id < view.address_index.class_count() {
        let _ = write!(out, "class {} @ 0x{address:x}", name(id));
    } else {
        let _ = write!(
            out,
            "{} @ 0x{address:x}",
            view.class_of(id).map_or("?", name)
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use verne_hprof::GcRootKind;

    use super::big_drops;
    use crate::pattern::{JDK_CLASSES, Pattern};
    use crate::testheap::{C_OBJECT, TestHeap};

    #[test]
    fn accumulation_points_nest_and_find_their_dominators() {
        let mut h = TestHeap::new();
        let holder = h.class("com.example.Holder", C_OBJECT, &["a", "b"]);
        let list = h.class("java.util.ArrayList", C_OBJECT, &["data"]);
        // A holder of a list of many small objects (the drop: the array), and a big array
        // held alone (a leaf above the threshold).
        let items: Vec<u64> = (0..400).map(|_| h.bytes(16)).collect();
        let arr = h.array(&items);
        let l = h.object(list, &[arr]);
        let big = h.bytes(20_000);
        let o = h.object(holder, &[l, big]);
        h.root(GcRootKind::JniGlobal, o);
        // Another root, so that the first level has two branches.
        let other = h.bytes(30_000);
        h.root(GcRootKind::JniGlobal, other);
        let built = h.build();
        let v = built.view();
        let skip = Pattern::whole(JDK_CLASSES).unwrap();
        let d = big_drops(&v, 1, Some(&skip)).unwrap();
        let ids: Vec<u32> = d.drops.iter().map(|x| x.object).collect();
        let (arr, big, o, other) = (built.id(arr), built.id(big), built.id(o), built.id(other));
        // The root drops (the top level is several objects); the holder keeps two children
        // above 1%, so it is a drop; below it the array of many small objects, and the big
        // byte array, a leaf; the other root is a leaf too.
        assert!(ids.contains(&o), "{ids:?}");
        assert!(ids.contains(&arr), "{ids:?}");
        assert!(ids.contains(&big), "{ids:?}");
        assert!(ids.contains(&other), "{ids:?}");
        let get = |id: u32| d.drops.iter().find(|x| x.object == id).unwrap();
        // The items and the array class object (array classes get no synthesized root).
        assert_eq!(get(arr).children, 401);
        assert_eq!(get(arr).parent.map(|i| d.drops[i].object), Some(o));
        assert_eq!(get(arr).depth, 1);
        // The array's dominator skips the JDK list and stops at the holder... starting at the
        // array itself, whose name (`java.lang.Object[] @ ...`) matches.
        assert_eq!(get(arr).dominator, Some(o));
        // The holder is not a JDK class: its own dominator.
        assert_eq!(get(o).dominator, Some(o));
        assert!(d.drops.iter().all(|x| x.retained_bytes > d.threshold_bytes));
        assert!(big_drops(&built.graph_view(), 1, None).is_err());
        // A threshold of 100% finds nothing.
        assert_eq!(big_drops(&v, 100, Some(&skip)).unwrap().drops.len(), 0);
    }
}

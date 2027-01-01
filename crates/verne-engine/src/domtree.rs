//! The dominator tree: its top, or what one object dominates, largest retained size first, a
//! few levels deep; and the same grouped by class, class loader or package, as Eclipse MAT's
//! dominator tree offers.
//!
//! Cost: the children of a node are a walk of its slice of the dominator-tree order that skips
//! each child's subtree, so listing them costs one step per child; grouping visits every child
//! of every expanded node once.

use std::collections::HashMap;

use serde::Serialize;
use verne_graph::{NONE, VIRTUAL_ROOT};

use crate::analyze::{Ctx, thread_objects};
use crate::instances::RowFilter;
use crate::objects::QueryError;
use crate::paths::AllReferences;
use crate::report::ObjectRef;
use crate::view::HeapView;

/// How the rows are grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grouping {
    /// One row per object.
    None,
    /// By the object's class.
    Class,
    /// By the loader of the object's class.
    ClassLoader,
    /// By the package of the object's class (of the element class for arrays).
    Package,
}

/// What to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DomOptions {
    /// Levels below the starting point listed (1: its children only).
    pub depth: u32,
    /// Rows listed per parent, largest first.
    pub limit: usize,
    pub grouping: Grouping,
}

impl Default for DomOptions {
    fn default() -> Self {
        Self {
            depth: 1,
            limit: 25,
            grouping: Grouping::None,
        }
    }
}

/// One object of the tree.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomRow<'a> {
    /// Position of the parent row (`None` at the first level).
    pub parent: Option<u64>,
    /// 1 for the first level.
    pub depth: u32,
    /// Its retained objects count itself, so it has children exactly when that is above 1.
    pub object: ObjectRef<'a>,
}

/// A group of sibling objects.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomGroup<'a> {
    pub parent: Option<u64>,
    pub depth: u32,
    /// The class, the package (`""` for none), or the class of the loader object `key_id`.
    pub label: &'a str,
    /// The class or loader object id (for packages, `None`).
    pub key_id: Option<u32>,
    pub objects: u64,
    pub shallow_bytes: u64,
    /// The objects' retained sizes added up (they are siblings, so their retained sets are
    /// disjoint).
    pub retained_bytes: u64,
    pub retained_percent: f64,
}

/// The listing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomTree<'a> {
    /// The object whose subtree is listed, or `None` for the top of the tree.
    pub root: Option<ObjectRef<'a>>,
    pub grouping: Grouping,
    /// Children of the starting point (objects, before grouping).
    pub children: u64,
    /// With no grouping, the rows in preorder.
    pub rows: Vec<DomRow<'a>>,
    /// With a grouping, the groups in preorder (a group's rows are the groups of its members'
    /// children).
    pub groups: Vec<DomGroup<'a>>,
    /// Whether some parent listed has more children (or groups) than `limit`.
    pub more: bool,
}

fn children_of<'a>(view: &HeapView<'a>, id: Option<u32>) -> crate::Children<'a> {
    match id {
        Some(v) => view.children(v),
        None => view.top_level(),
    }
}

/// Children between two remembered positions of [`DomChildren`].
pub const CHILD_CHECKPOINT: u64 = 64;

/// The children of one dominator-tree node by number, largest retained size first, for a view
/// that shows any part of a long list. Built with one walk over the children (which skips each
/// child's subtree), remembering the position of every [`CHILD_CHECKPOINT`]th one, so any child
/// is found by skipping at most that many subtrees. Memory: 4 bytes per [`CHILD_CHECKPOINT`]
/// children. Holds no borrow: each call takes the view.
#[derive(Debug, Clone)]
pub struct DomChildren {
    count: u64,
    /// Positions in the dominator order of children `0, STEP, 2 STEP, ...`.
    marks: Vec<u32>,
}

impl DomChildren {
    /// The children of `node`, or of the virtual root (the top of the tree) for `None`.
    pub fn new(view: &HeapView<'_>, node: Option<u32>) -> Self {
        let (start, end) = match node {
            None => (0usize, view.dom_order.len()),
            Some(id) => match view.dom_pos.get(id as usize) {
                Some(&p) if p != NONE => {
                    let p = p as usize;
                    (p + 1, p + view.subtree_of(id).max(1) as usize)
                }
                _ => (0, 0),
            },
        };
        let (mut count, mut marks, mut p) = (0u64, Vec::new(), start);
        while p < end.min(view.dom_order.len()) {
            if count % CHILD_CHECKPOINT == 0 {
                marks.push(u32::try_from(p).unwrap_or(u32::MAX));
            }
            count += 1;
            let child = view.dom_order.get(p).copied().unwrap_or(NONE);
            p += view.subtree_of(child).max(1) as usize;
        }
        Self { count, marks }
    }

    pub fn len(&self) -> u64 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Child number `i`.
    pub fn get(&self, view: &HeapView<'_>, i: u64) -> Option<u32> {
        if i >= self.count {
            return None;
        }
        let mut p = *self
            .marks
            .get(usize::try_from(i / CHILD_CHECKPOINT).ok()?)? as usize;
        for _ in 0..i % CHILD_CHECKPOINT {
            let child = *view.dom_order.get(p)?;
            p += view.subtree_of(child).max(1) as usize;
        }
        view.dom_order.get(p).copied()
    }
}

/// The dominators of `id` from the top of the dominator tree down to `id` itself: the first
/// is dominated only by the virtual root, each next one is dominated by the previous, the last
/// is `id`. `None` when `id` is unreachable (or not an object). Holds one id per level.
pub fn dominator_chain(view: &HeapView<'_>, id: u32) -> Option<Vec<u32>> {
    let mut chain = vec![id];
    let mut cur = id;
    // A chain is never longer than the number of objects; the bound guards a corrupt array.
    for _ in 0..=view.objects() {
        match view.idom_of(cur) {
            VIRTUAL_ROOT => {
                chain.reverse();
                return Some(chain);
            }
            NONE => return None,
            d => {
                chain.push(d);
                cur = d;
            }
        }
    }
    None
}

/// The package of a class name: up to its last `.`, after taking off array brackets.
pub(crate) fn package(name: &str) -> &str {
    let base = name.trim_end_matches("[]");
    base.rfind('.').map_or("", |i| base.get(..i).unwrap_or(""))
}

/// The dominator tree below `root` (the top of the tree when `None`).
pub fn dominators<'a>(
    view: &HeapView<'a>,
    root: Option<u32>,
    opts: &DomOptions,
) -> Result<DomTree<'a>, QueryError> {
    dominators_where(view, root, opts, &RowFilter::default())
}

/// [`dominators`], listing only the rows `filter` keeps (objects by class name, groups by
/// label; both by retained size). A row left out is left out with the rows below it; `limit`
/// counts the rows kept, and `children` counts the first level's objects kept (for groups, the
/// objects of the groups kept).
pub fn dominators_where<'a>(
    view: &HeapView<'a>,
    root: Option<u32>,
    opts: &DomOptions,
    filter: &RowFilter<'_>,
) -> Result<DomTree<'a>, QueryError> {
    if let Some(r) = root
        && r >= view.objects()
    {
        return Err(QueryError::NoObject(r));
    }
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, None, None, &AllReferences);
    let keeps = |id: u32| {
        filter.keeps(
            view.classes
                .name(view.class_of(id).unwrap_or(NONE))
                .unwrap_or("?"),
            view.retained_of(id),
        )
    };
    let all = filter.name.is_none() && filter.min_retained == 0;
    let children = if all || opts.grouping != Grouping::None {
        children_of(view, root).count() as u64
    } else {
        children_of(view, root).filter(|&c| keeps(c)).count() as u64
    };
    let mut tree = DomTree {
        root: root.map(|r| ctx.object(r)),
        grouping: opts.grouping,
        children,
        rows: Vec::new(),
        groups: Vec::new(),
        more: false,
    };
    if opts.grouping == Grouping::None {
        // Preorder with an explicit stack: (object, parent row, depth).
        let mut stack: Vec<(Option<u32>, Option<u64>, u32)> = vec![(root, None, 0)];
        while let Some((id, parent, depth)) = stack.pop() {
            if depth > 0 {
                let Some(v) = id else { continue };
                tree.rows.push(DomRow {
                    parent,
                    depth,
                    object: ctx.object(v),
                });
            }
            if depth >= opts.depth {
                continue;
            }
            let at = (depth > 0).then(|| tree.rows.len() as u64 - 1);
            // Largest retained first: past --min-retained, none is kept.
            let mut kept = children_of(view, id)
                .take_while(|&c| view.retained_of(c) >= filter.min_retained)
                .filter(|&c| keeps(c));
            let kids: Vec<u32> = kept.by_ref().take(opts.limit).collect();
            tree.more |= kept.next().is_some();
            for &c in kids.iter().rev() {
                stack.push((Some(c), at, depth + 1));
            }
        }
        return Ok(tree);
    }
    // Groups, in preorder: a group's children are the groups of its members' children.
    let members: Vec<u32> = children_of(view, root).collect();
    let (mut stack, more, kept) = group(&ctx, &members, None, 1, opts, filter);
    tree.more |= more;
    if !all {
        tree.children = kept;
    }
    stack.reverse();
    while let Some((g, members)) = stack.pop() {
        let depth = g.depth;
        let at = tree.groups.len() as u64;
        tree.groups.push(g);
        if depth >= opts.depth {
            continue;
        }
        let kids: Vec<u32> = members.iter().flat_map(|&m| view.children(m)).collect();
        let (mut next, more, _) = group(&ctx, &kids, Some(at), depth + 1, opts, filter);
        tree.more |= more;
        next.reverse();
        stack.extend(next);
    }
    Ok(tree)
}

/// `members` grouped, largest retained first, at most `opts.limit` groups, each with its
/// members (kept only when the groups are expanded further), of the groups `filter` keeps;
/// whether there were more, and the objects of all the groups kept.
fn group<'a>(
    ctx: &Ctx<'_, 'a>,
    members: &[u32],
    parent: Option<u64>,
    depth: u32,
    opts: &DomOptions,
    filter: &RowFilter<'_>,
) -> (Vec<(DomGroup<'a>, Vec<u32>)>, bool, u64) {
    let view = ctx.view;
    let keep = depth < opts.depth;
    let mut groups: HashMap<(u32, &'a str), (DomGroup<'a>, Vec<u32>)> = HashMap::new();
    for &m in members {
        let class = view.class_of(m).unwrap_or(NONE);
        let name: &'a str = view.classes.name(class).unwrap_or("?");
        let key = match opts.grouping {
            Grouping::Class => (class, ""),
            Grouping::ClassLoader => (view.loader_of(class).unwrap_or(NONE), ""),
            Grouping::Package | Grouping::None => (NONE, package(name)),
        };
        let e = groups.entry(key).or_insert_with(|| {
            let (label, key_id) = match opts.grouping {
                Grouping::Class => (name, Some(class)),
                Grouping::ClassLoader => (ctx.object(key.0).class, Some(key.0)),
                Grouping::Package | Grouping::None => (key.1, None),
            };
            (
                DomGroup {
                    parent,
                    depth,
                    label,
                    key_id,
                    objects: 0,
                    shallow_bytes: 0,
                    retained_bytes: 0,
                    retained_percent: 0.0,
                },
                Vec::new(),
            )
        });
        e.0.objects += 1;
        e.0.shallow_bytes += view.shallow_of(m);
        e.0.retained_bytes += view.retained_of(m);
        if keep {
            e.1.push(m);
        }
    }
    let mut list: Vec<(DomGroup<'a>, Vec<u32>)> = groups
        .into_values()
        .filter(|(g, _)| filter.keeps(g.label, g.retained_bytes))
        .collect();
    let kept = list.iter().map(|(g, _)| g.objects).sum();
    for (g, _) in &mut list {
        g.retained_percent = crate::analyze::percent(g.retained_bytes, view.reachable_bytes);
    }
    list.sort_by(|a, b| {
        b.0.retained_bytes
            .cmp(&a.0.retained_bytes)
            .then_with(|| a.0.label.cmp(b.0.label))
            .then_with(|| a.0.key_id.cmp(&b.0.key_id))
    });
    let more = list.len() > opts.limit;
    list.truncate(opts.limit);
    (list, more, kept)
}

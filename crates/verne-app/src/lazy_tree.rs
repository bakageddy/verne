//! A lazy tree flattened into rows for the tree-table.
//!
//! Only expanded nodes are stored. An expanded node keeps its child list (computed once, when
//! it is expanded, and kept while it stays expanded), its expanded children by child index, and
//! `total`, the number of visible rows below it. So:
//! - row `k` to node is a walk down the expanded nodes (depth x expanded siblings per level);
//! - expanding or collapsing updates `total` on the path to the root (depth);
//! - a collapsed child is never stored: it is `children[i]` of its parent.
//!
//! A node is addressed by its [`Path`], the child indices from the root. Paths do not change
//! when other nodes expand or collapse, so selection and the scroll anchor are kept as paths.
//!
//! Child lists may be computed in the background: [`LazyTree::toggle`] inserts the node as
//! "loading" (no rows yet) and returns an [`Expanding`] ticket; [`LazyTree::fill`] delivers the
//! list. A fill for a node collapsed (or collapsed and expanded again) in the meantime is stale
//! and dropped.

use std::collections::BTreeMap;

/// Child indices from the root to a node.
pub(crate) type Path = Vec<u32>;

/// A node's child list as the tree reads it: by index. A `Vec` is a list computed once; a
/// view over borrowed data (the references of an object with millions of them) answers each
/// index without storing the list.
pub(crate) trait ChildList<N> {
    fn count(&self) -> u64;
    fn at(&self, i: u32) -> Option<N>;
    /// Entries held in memory (0 for a view over borrowed data).
    fn stored(&self) -> u64 {
        self.count()
    }
}

impl<N: Copy> ChildList<N> for Vec<N> {
    fn count(&self) -> u64 {
        self.len() as u64
    }

    fn at(&self, i: u32) -> Option<N> {
        self.as_slice().get(i as usize).copied()
    }
}

#[derive(Debug)]
struct Expanded<N, L> {
    node: N,
    /// `None` while the child list is being computed.
    children: Option<L>,
    ticket: u64,
    /// Visible rows below this node: its children and their visible descendants.
    total: u64,
    kids: BTreeMap<u32, Expanded<N, L>>,
}

impl<N, L: ChildList<N>> Expanded<N, L> {
    fn loading(node: N, ticket: u64) -> Self {
        Self {
            node,
            children: None,
            ticket,
            total: 0,
            kids: BTreeMap::new(),
        }
    }

    fn stored(&self) -> (u64, u64) {
        let own = self.children.as_ref().map_or(0, ChildList::stored);
        self.kids.values().fold((1, own), |(n, c), k| {
            let (kn, kc) = k.stored();
            (n + kn, c + kc)
        })
    }
}

/// One visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowRef<N> {
    pub node: N,
    pub parent: N,
    /// 0 for the root's children.
    pub depth: u32,
    pub expanded: bool,
    /// Expanded, child list not there yet.
    pub loading: bool,
}

/// A node was marked as expanding; compute its children and call [`LazyTree::fill`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expanding<N> {
    pub path: Path,
    pub node: N,
    pub ticket: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Toggle<N> {
    /// Collapsed; the row count changed by this much.
    Collapsed(i64),
    Expanding(Expanding<N>),
    /// Not expandable (or no such row).
    Nothing,
}

#[derive(Debug)]
pub(crate) struct LazyTree<N, L = Vec<N>> {
    root: Expanded<N, L>,
    next_ticket: u64,
}

fn delta_of(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl<N: Copy, L: ChildList<N>> LazyTree<N, L> {
    /// A tree whose root (never shown) is `root`, its child list not computed yet: fill it with
    /// [`LazyTree::root_ticket`].
    pub(crate) fn new(root: N) -> Self {
        Self {
            root: Expanded::loading(root, 0),
            next_ticket: 1,
        }
    }

    pub(crate) fn root_ticket(&self) -> Expanding<N> {
        Expanding {
            path: Vec::new(),
            node: self.root.node,
            ticket: self.root.ticket,
        }
    }

    pub(crate) fn root_loaded(&self) -> bool {
        self.root.children.is_some()
    }

    pub(crate) fn row_count(&self) -> u64 {
        self.root.total
    }

    /// `(expanded nodes, child-list entries)` held, the root included: the tree's memory.
    pub(crate) fn stored(&self) -> (u64, u64) {
        self.root.stored()
    }

    /// Row `k`, calling `step` with each child index on the way down (the row's path).
    fn walk(&self, mut k: u64, mut step: impl FnMut(u32)) -> Option<RowRef<N>> {
        if k >= self.root.total {
            return None;
        }
        let mut cur = &self.root;
        let mut depth = 0;
        'descend: loop {
            let children = cur.children.as_ref()?;
            let mut next_plain = 0u64;
            for (&ci, kid) in &cur.kids {
                let plain = u64::from(ci) - next_plain;
                if k < plain {
                    break;
                }
                k -= plain;
                if k == 0 {
                    step(ci);
                    return Some(RowRef {
                        node: kid.node,
                        parent: cur.node,
                        depth,
                        expanded: true,
                        loading: kid.children.is_none(),
                    });
                }
                k -= 1;
                if k < kid.total {
                    step(ci);
                    cur = kid;
                    depth += 1;
                    continue 'descend;
                }
                k -= kid.total;
                next_plain = u64::from(ci) + 1;
            }
            let ci = u32::try_from(next_plain + k).ok()?;
            let node = children.at(ci)?;
            step(ci);
            return Some(RowRef {
                node,
                parent: cur.node,
                depth,
                expanded: false,
                loading: false,
            });
        }
    }

    pub(crate) fn row(&self, k: u64) -> Option<RowRef<N>> {
        self.walk(k, |_| {})
    }

    pub(crate) fn path_of(&self, k: u64) -> Option<Path> {
        let mut path = Vec::new();
        self.walk(k, |ci| path.push(ci))?;
        Some(path)
    }

    /// The row of the node at `path`, or of its deepest ancestor that is visible (a collapsed
    /// ancestor hides the rest of the path). `None` for an empty path or a missing first node.
    pub(crate) fn row_of_path(&self, path: &[u32]) -> Option<u64> {
        let mut cur = &self.root;
        let mut base = 0u64;
        let mut last = None;
        for (level, &ci) in path.iter().enumerate() {
            let Some(children) = cur.children.as_ref() else {
                break;
            };
            if u64::from(ci) >= children.count() {
                break;
            }
            let hidden: u64 = cur.kids.range(..ci).map(|(_, k)| k.total).sum();
            let row = base + u64::from(ci) + hidden;
            last = Some(row);
            if level + 1 == path.len() {
                break;
            }
            match cur.kids.get(&ci) {
                Some(kid) => {
                    cur = kid;
                    base = row + 1;
                }
                None => break,
            }
        }
        last
    }

    fn expanded_at(&self, path: &[u32]) -> Option<&Expanded<N, L>> {
        let mut cur = &self.root;
        for ci in path {
            cur = cur.kids.get(ci)?;
        }
        Some(cur)
    }

    /// Whether the node at `path` is expanded (`Some`), and then whether its child list has
    /// arrived. The root (`[]`) is always expanded.
    pub(crate) fn expansion(&self, path: &[u32]) -> Option<bool> {
        self.expanded_at(path).map(|x| x.children.is_some())
    }

    /// The index of the first child of the expanded node at `path` that `is` accepts, looking at
    /// the first `limit` children (one step each).
    pub(crate) fn find_child(
        &self,
        path: &[u32],
        limit: u64,
        is: impl Fn(N) -> bool,
    ) -> Option<u32> {
        let list = self.expanded_at(path)?.children.as_ref()?;
        let n = u32::try_from(list.count().min(limit)).unwrap_or(u32::MAX);
        (0..n).find(|&i| list.at(i).is_some_and(&is))
    }

    /// The expanded nodes below the root (the root itself left out), in no order.
    pub(crate) fn expanded_nodes(&self) -> Vec<N> {
        fn walk<N: Copy, L>(x: &Expanded<N, L>, out: &mut Vec<N>) {
            for k in x.kids.values() {
                out.push(k.node);
                walk(k, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out
    }

    /// The node at child index `i` of the expanded node at `path`, if its list is there.
    pub(crate) fn child_at(&self, path: &[u32], i: u32) -> Option<N> {
        self.expanded_at(path)?.children.as_ref()?.at(i)
    }

    /// The number of children of the expanded node at `path`, once its list is there.
    pub(crate) fn child_count(&self, path: &[u32]) -> Option<u64> {
        Some(self.expanded_at(path)?.children.as_ref()?.count())
    }

    /// Expands or collapses row `k`. `expandable` says whether a node has children at all.
    pub(crate) fn toggle(&mut self, k: u64, expandable: impl Fn(N) -> bool) -> Toggle<N> {
        let Some(row) = self.row(k) else {
            return Toggle::Nothing;
        };
        let Some(path) = self.path_of(k) else {
            return Toggle::Nothing;
        };
        let Some((&last, parents)) = path.split_last() else {
            return Toggle::Nothing;
        };
        if row.expanded {
            let delta = adjust(&mut self.root, parents, |kids| {
                kids.remove(&last).map(|gone| -delta_of(gone.total))
            });
            return delta.map_or(Toggle::Nothing, Toggle::Collapsed);
        }
        if !expandable(row.node) {
            return Toggle::Nothing;
        }
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        adjust(&mut self.root, parents, |kids| {
            kids.insert(last, Expanded::loading(row.node, ticket));
            Some(0)
        });
        Toggle::Expanding(Expanding {
            path,
            node: row.node,
            ticket,
        })
    }

    /// Delivers the child list of an expanding node. Returns the change in row count, or `None`
    /// when the request is stale (the node was collapsed or re-expanded since).
    pub(crate) fn fill(&mut self, e: &Expanding<N>, children: L) -> Option<i64> {
        let n = children.count();
        let apply = |x: &mut Expanded<N, L>| {
            if x.ticket != e.ticket || x.children.is_some() {
                return None;
            }
            x.children = Some(children);
            x.total = n;
            Some(delta_of(n))
        };
        let Some((&last, parents)) = e.path.split_last() else {
            let delta = apply(&mut self.root)?;
            return Some(delta);
        };
        adjust(&mut self.root, parents, |kids| {
            kids.get_mut(&last).and_then(apply)
        })
    }
}

/// Runs `f` on the expanded children of the node at `parents` and adds the row-count change it
/// returns to every node on the way (the root included).
fn adjust<N, L>(
    cur: &mut Expanded<N, L>,
    parents: &[u32],
    f: impl FnOnce(&mut BTreeMap<u32, Expanded<N, L>>) -> Option<i64>,
) -> Option<i64> {
    let delta = match parents.split_first() {
        None => f(&mut cur.kids)?,
        Some((ci, rest)) => adjust(cur.kids.get_mut(ci)?, rest, f)?,
    };
    cur.total = cur.total.checked_add_signed(delta)?;
    Some(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node `n` has `n % 5` children `n * 10 + 1 ..`; node 0 (the root) has 1000.
    fn children(n: u64) -> Vec<u64> {
        let k = if n == 0 { 1000 } else { n % 5 };
        (1..=k).map(|i| n * 10 + i).collect()
    }

    fn expandable(n: u64) -> bool {
        n == 0 || !n.is_multiple_of(5)
    }

    fn tree() -> LazyTree<u64> {
        let mut t = LazyTree::new(0);
        let root = t.root_ticket();
        assert_eq!(t.fill(&root, children(0)), Some(1000));
        t
    }

    fn expand(t: &mut LazyTree<u64>, k: u64) -> i64 {
        match t.toggle(k, expandable) {
            Toggle::Expanding(e) => t.fill(&e, children(e.node)).unwrap_or(0),
            other => panic!("row {k}: {other:?}"),
        }
    }

    #[test]
    fn rows_follow_expansion() {
        let mut t = tree();
        assert_eq!(t.row_count(), 1000);
        assert_eq!(t.row(0).map(|r| r.node), Some(1));
        // Row 3 is node 4: 4 children.
        assert_eq!(expand(&mut t, 3), 4);
        assert_eq!(t.row_count(), 1004);
        let kid = t.row(4).unwrap();
        assert_eq!((kid.node, kid.parent, kid.depth), (41, 4, 1));
        assert_eq!(t.row(8).map(|r| r.node), Some(5));
        // Expand node 41 (row 4): 1 child.
        assert_eq!(expand(&mut t, 4), 1);
        assert_eq!(t.row(5).map(|r| (r.node, r.depth)), Some((411, 2)));
        assert_eq!(t.path_of(5), Some(vec![3, 0, 0]));
        // Collapse node 4: its whole subtree goes.
        assert_eq!(t.toggle(3, expandable), Toggle::Collapsed(-5));
        assert_eq!(t.row_count(), 1000);
        assert_eq!(t.row(4).map(|r| r.node), Some(5));
    }

    #[test]
    fn leaves_do_not_expand() {
        let mut t = tree();
        assert_eq!(t.toggle(4, expandable), Toggle::Nothing); // node 5: no children
        assert_eq!(t.toggle(5000, expandable), Toggle::Nothing);
    }

    #[test]
    fn paths_survive_expansion_above() {
        let mut t = tree();
        let path = t.path_of(500).unwrap();
        expand(&mut t, 3);
        expand(&mut t, 10);
        // Node 4 added 4 rows, node 7 (row 10) added 2.
        assert_eq!(t.row_of_path(&path), Some(506));
        assert_eq!(
            t.row(t.row_of_path(&path).unwrap()).map(|r| r.node),
            Some(501)
        );
        // A path inside a collapsed subtree resolves to the visible ancestor.
        let deep = t.path_of(4).unwrap(); // node 41
        t.toggle(3, expandable);
        assert_eq!(t.row_of_path(&deep), Some(3));
        assert_eq!(t.row_of_path(&[]), None);
    }

    #[test]
    fn stale_fills_are_dropped() {
        let mut t = tree();
        let Toggle::Expanding(first) = t.toggle(3, expandable) else {
            panic!()
        };
        assert!(t.row(3).unwrap().loading);
        assert_eq!(t.row_count(), 1000, "no rows while loading");
        assert_eq!(t.toggle(3, expandable), Toggle::Collapsed(0));
        let Toggle::Expanding(second) = t.toggle(3, expandable) else {
            panic!()
        };
        assert_eq!(t.fill(&first, children(4)), None, "old ticket");
        assert_eq!(t.fill(&second, children(4)), Some(4));
        assert_eq!(t.fill(&second, children(4)), None, "filled once");
        assert_eq!(t.stored(), (2, 1004));
    }

    #[test]
    fn finds_children_and_expansion_state_by_path() {
        let mut t = tree();
        assert_eq!(t.expansion(&[]), Some(true));
        assert_eq!(t.expansion(&[3]), None);
        assert_eq!(t.find_child(&[], 1000, |n| n == 4), Some(3));
        assert_eq!(t.find_child(&[], 3, |n| n == 4), None, "beyond the limit");
        let Toggle::Expanding(e) = t.toggle(3, expandable) else {
            panic!()
        };
        assert_eq!(t.expansion(&[3]), Some(false), "loading");
        t.fill(&e, children(4));
        assert_eq!(t.expansion(&[3]), Some(true));
        assert_eq!(t.find_child(&[3], 10, |n| n == 43), Some(2));
    }

    /// A child list computed per index, like an object's references read in place.
    struct Counted(u64);

    impl ChildList<u64> for Counted {
        fn count(&self) -> u64 {
            self.0
        }

        fn at(&self, i: u32) -> Option<u64> {
            (u64::from(i) < self.0).then_some(u64::from(i) * 2)
        }

        fn stored(&self) -> u64 {
            0
        }
    }

    #[test]
    fn a_computed_child_list_stores_nothing() {
        let mut t: LazyTree<u64, Counted> = LazyTree::new(0);
        let root = t.root_ticket();
        assert_eq!(t.fill(&root, Counted(5_000_000)), Some(5_000_000));
        assert_eq!(t.row(4_999_999).map(|r| r.node), Some(9_999_998));
        assert_eq!(t.stored(), (1, 0));
    }

    #[test]
    fn a_million_children_cost_one_list() {
        let mut t: LazyTree<u64> = LazyTree::new(0);
        let root = t.root_ticket();
        t.fill(&root, (1..=1_000_000).collect());
        assert_eq!(t.row(999_999).map(|r| r.node), Some(1_000_000));
        assert_eq!(t.row_of_path(&[999_999]), Some(999_999));
    }
}

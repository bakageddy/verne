//! Lazy tree-table model for a dominator-tree-like view.
//!
//! Only *expanded* nodes are stored. Each expanded node caches `total`, the
//! number of visible rows below it, so:
//! - row `k` -> node is a walk down the expanded nodes (O(depth x expanded siblings)),
//! - expand/collapse updates `total` on the path to the root (O(depth)),
//! - children are never materialised; a row's node is derived from (parent, index).
//!
//! Nothing here is proportional to the number of visible rows, so expanding a
//! node with 1,000,000 children costs the same as expanding one with 3.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui_kit::*;

use crate::data::{ClassPool, group_digits, mix};
use crate::vtable::{ColumnSpec, TableModel, TreeInfo};

pub const TOP_LEVEL: u64 = 100_000;
pub const BIG_CHILDREN: u64 = 1_000_000;
pub const CHAIN_DEPTH: u32 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Root,
    Top(u64),
    BigChild(u64),
    /// Link `d` (1-based) of the 50-deep chain under `Top(1)`.
    Chain(u32),
    Leaf(u64),
    Generic(u64, u32),
}

impl Node {
    pub fn child_count(self) -> u64 {
        match self {
            Node::Root => TOP_LEVEL,
            Node::Top(0) => BIG_CHILDREN,
            Node::Top(1) => 3,
            Node::Chain(d) if d < CHAIN_DEPTH => 3,
            Node::Chain(_) | Node::BigChild(_) | Node::Leaf(_) => 0,
            Node::Top(i) => mix(i) % 6,
            Node::Generic(h, depth) => if depth >= 6 { 0 } else { h % 5 },
        }
    }

    pub fn child(self, i: u64) -> Node {
        match self {
            Node::Root => Node::Top(i),
            Node::Top(0) => Node::BigChild(i),
            Node::Top(1) if i == 0 => Node::Chain(1),
            Node::Chain(d) if i == 0 => Node::Chain(d + 1),
            Node::Top(1) | Node::Chain(_) => Node::Leaf(mix(i ^ 0xC4A1)),
            Node::Top(t) => Node::Generic(mix(t << 20 | i), 2),
            Node::Generic(h, d) => Node::Generic(mix(h ^ i), d + 1),
            Node::BigChild(_) | Node::Leaf(_) => unreachable!("leaf has no children"),
        }
    }

    fn key(self) -> u64 {
        match self {
            Node::Root => 0,
            Node::Top(i) => i,
            Node::BigChild(i) => i ^ 0xB16,
            Node::Chain(d) => d as u64 ^ 0xC4A1,
            Node::Leaf(h) | Node::Generic(h, _) => h,
        }
    }
}

struct Expanded {
    node: Node,
    /// Visible rows below this node (children + their visible descendants).
    total: u64,
    /// Expanded children by child index.
    kids: BTreeMap<u64, Expanded>,
}

impl Expanded {
    fn new(node: Node) -> Self {
        Self { node, total: node.child_count(), kids: BTreeMap::new() }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RowRef {
    pub node: Node,
    pub depth: u32,
    pub expanded: bool,
    /// Retained size of the row's parent, used for synthetic sizes.
    pub index: u64,
}

pub struct TreeModel {
    root: Expanded,
    classes: Arc<ClassPool>,
}

impl TreeModel {
    pub fn new(classes: Arc<ClassPool>) -> Self {
        Self { root: Expanded::new(Node::Root), classes }
    }

    /// Row `k` (0-based among visible rows) -> node.
    pub fn row(&self, mut k: u64) -> Option<RowRef> {
        if k >= self.root.total {
            return None;
        }
        let mut cur = &self.root;
        let mut depth = 0;
        'descend: loop {
            let mut next_plain = 0; // first child index not yet accounted for
            for (&ci, kid) in &cur.kids {
                let plain = ci - next_plain;
                if k < plain {
                    break;
                }
                k -= plain;
                if k == 0 {
                    return Some(RowRef { node: kid.node, depth, expanded: true, index: ci });
                }
                k -= 1;
                if k < kid.total {
                    cur = kid;
                    depth += 1;
                    continue 'descend;
                }
                k -= kid.total;
                next_plain = ci + 1;
            }
            let ci = next_plain + k;
            return Some(RowRef { node: cur.node.child(ci), depth, expanded: false, index: ci });
        }
    }

    /// Expand or collapse row `k`. Returns the change in visible row count.
    pub fn toggle_row(&mut self, k: u64) -> Option<i64> {
        fn walk(cur: &mut Expanded, mut k: u64) -> Option<i64> {
            let mut next_plain = 0;
            let mut target = None;
            for (&ci, kid) in &cur.kids {
                let plain = ci - next_plain;
                if k < plain {
                    break;
                }
                k -= plain;
                if k == 0 {
                    target = Some((ci, true));
                    break;
                }
                k -= 1;
                if k < kid.total {
                    target = Some((ci, false));
                    break;
                }
                k -= kid.total;
                next_plain = ci + 1;
            }
            let delta = match target {
                Some((ci, true)) => {
                    let gone = cur.kids.remove(&ci)?; // collapse
                    -(gone.total as i64)
                }
                Some((ci, false)) => walk(cur.kids.get_mut(&ci)?, k)?,
                None => {
                    let ci = next_plain + k;
                    let node = cur.node.child(ci);
                    if node.child_count() == 0 {
                        return None;
                    }
                    let e = Expanded::new(node);
                    let d = e.total as i64;
                    cur.kids.insert(ci, e);
                    d
                }
            };
            cur.total = (cur.total as i64 + delta) as u64;
            Some(delta)
        }
        if k >= self.root.total {
            return None;
        }
        walk(&mut self.root, k)
    }

    pub fn visible_rows(&self) -> u64 {
        self.root.total
    }
}

impl TableModel for TreeModel {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![
            ColumnSpec::new("Class name", 520., false),
            ColumnSpec::new("Children", 110., true),
            ColumnSpec::new("Shallow", 100., true),
            ColumnSpec::new("Retained", 140., true),
        ]
    }
    fn row_count(&self) -> u64 {
        self.root.total
    }
    fn cell(&self, row: u64, col: usize) -> Option<SharedString> {
        let r = self.row(row)?;
        let key = r.node.key();
        let shallow = 16 + (mix(key) % 64) * 8;
        let retained = shallow + (1u64 << 40 >> r.depth.min(39)) / (r.index + 1);
        Some(match col {
            0 => {
                let label = match r.node {
                    Node::Top(0) => "BigNode (1,000,000 children)".into(),
                    Node::Top(1) => "Chain root (50 deep)".into(),
                    Node::Chain(d) => format!("chain link depth {d}"),
                    _ => self.classes.get(key).to_string(),
                };
                format!("{label} @ 0x{:010x}", key & 0xff_ffff_ffff).into()
            }
            1 => group_digits(r.node.child_count()).into(),
            2 => group_digits(shallow).into(),
            _ => group_digits(retained).into(),
        })
    }
    fn tree_info(&self, row: u64) -> Option<TreeInfo> {
        let r = self.row(row)?;
        Some(TreeInfo { depth: r.depth, expandable: r.node.child_count() > 0, expanded: r.expanded })
    }
    fn toggle(&mut self, row: u64) -> Option<i64> {
        self.toggle_row(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test] // plain #[test] resolves to gpui_kit::test via the glob import
    fn expand_collapse_counts_and_positions() {
        let mut t = TreeModel::new(Arc::new(ClassPool::new()));
        assert_eq!(t.visible_rows(), TOP_LEVEL);
        assert_eq!(t.toggle_row(0), Some(BIG_CHILDREN as i64));
        assert_eq!(t.row(1).unwrap().node, Node::BigChild(0));
        assert_eq!(t.row(BIG_CHILDREN).unwrap().node, Node::BigChild(BIG_CHILDREN - 1));
        let chain_row = BIG_CHILDREN + 1;
        assert_eq!(t.row(chain_row).unwrap().node, Node::Top(1));
        for d in 0..CHAIN_DEPTH as u64 {
            assert_eq!(t.toggle_row(chain_row + d), Some(3));
            assert_eq!(t.row(chain_row + d + 1).unwrap().depth, d as u32 + 1);
        }
        let deepest = t.row(chain_row + CHAIN_DEPTH as u64).unwrap();
        assert_eq!(deepest.node, Node::Chain(CHAIN_DEPTH));
        assert_eq!(deepest.depth, CHAIN_DEPTH);
        // Row after the chain subtree is Top(2).
        let after = chain_row + 1 + 3 * CHAIN_DEPTH as u64;
        assert_eq!(t.row(after).unwrap().node, Node::Top(2));
        assert_eq!(t.toggle_row(0), Some(-(BIG_CHILDREN as i64)));
        assert_eq!(t.row(1).unwrap().node, Node::Top(1));
        assert_eq!(t.visible_rows(), TOP_LEVEL + 3 * CHAIN_DEPTH as u64);
    }
}

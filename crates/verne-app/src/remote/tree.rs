//! The server's trees: a [`FromTreeSpec`] source and its flattened state, changed at once by
//! each request (no background work).

use std::collections::HashSet;
use std::sync::Arc;

use super::FromTreeSpec;
use super::proto::{Handle, TreeHead, TreeRow, encode};
use crate::lazy_tree::{LazyTree, Path, Toggle};
use crate::ui::tree_table::{REEXPAND_SCAN, TreeSource};

/// An open tree of any [`FromTreeSpec`] type, as the server holds it.
pub(super) trait OpenTree: Send {
    /// Its head, under `handle`.
    fn head(&self, handle: Handle) -> Result<TreeHead, String>;
    /// Visible rows `start..end`, clamped to the row count.
    fn page(&self, start: u64, end: u64) -> Vec<TreeRow>;
    /// Visible rows.
    fn row_count(&self) -> u64;
    /// Expands or collapses visible row `row` (a leaf stays as it is).
    fn toggle(&mut self, row: u64);
    /// Orders every level by `col`, keeping the expanded nodes expanded; `false` (nothing
    /// changed) when the column does not sort or the order is fixed.
    fn sort(&mut self, col: usize, descending: bool) -> bool;
    /// Expands the nodes down to the one that stands for `object` and returns its row; `None`,
    /// nothing changed, when the tree does not show it.
    fn reveal(&mut self, object: u32) -> Option<u64>;
}

/// A tree the server serves: its source and which nodes are expanded.
pub(super) struct ServedTree<S: TreeSource> {
    src: Arc<S>,
    tree: LazyTree<S::Node, S::Kids>,
}

impl<S: FromTreeSpec> ServedTree<S> {
    /// The tree of `src` with its first level listed.
    pub(super) fn new(src: Arc<S>) -> Self {
        let mut tree = LazyTree::new(src.root());
        let root = tree.root_ticket();
        tree.fill(&root, src.children(root.node));
        Self { src, tree }
    }

    /// Expands visible row `row` when it is collapsed and expandable; whether it did.
    fn expand(&mut self, row: u64) -> bool {
        if self.tree.row(row).is_none_or(|r| r.expanded) {
            return false;
        }
        let src = &self.src;
        match self.tree.toggle(row, |n| src.expandable(n)) {
            Toggle::Expanding(e) => self.tree.fill(&e, src.children(e.node)).is_some(),
            Toggle::Collapsed(_) | Toggle::Nothing => false,
        }
    }

    /// Expands again the nodes of `want` among the first [`REEXPAND_SCAN`] children of each
    /// expanded list, from the root down (as a table does after a sort).
    fn reexpand(&mut self, mut want: HashSet<S::Node>) {
        let mut todo: Vec<Path> = vec![Vec::new()];
        while let Some(mut path) = todo.pop() {
            if want.is_empty() {
                return;
            }
            let n = self.tree.child_count(&path).unwrap_or(0).min(REEXPAND_SCAN);
            for i in 0..u32::try_from(n).unwrap_or(u32::MAX) {
                let Some(node) = self.tree.child_at(&path, i) else {
                    break;
                };
                if !want.remove(&node) {
                    continue;
                }
                path.push(i);
                if let Some(row) = self.tree.row_of_path(&path)
                    && self.expand(row)
                {
                    todo.push(path.clone());
                }
                path.pop();
            }
        }
    }

    /// Collapses the nodes at `opened` (paths), the deepest first.
    fn collapse(&mut self, opened: &[Path]) {
        for path in opened.iter().rev() {
            if let Some(row) = self.tree.row_of_path(path) {
                let src = &self.src;
                self.tree.toggle(row, |n| src.expandable(n));
            }
        }
    }
}

impl<S: FromTreeSpec> OpenTree for ServedTree<S> {
    fn head(&self, handle: Handle) -> Result<TreeHead, String> {
        let columns = self.src.columns();
        let sortable = (0..columns.len()).map(|c| self.src.sortable(c)).collect();
        let sort_order = self
            .src
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap_or(u32::MAX), d));
        let info = encode(&self.src.info()).map_err(|e| format!("cannot encode the info: {e}"))?;
        Ok(TreeHead {
            handle,
            columns,
            row_count: self.tree.row_count(),
            sortable,
            sort_order,
            info,
        })
    }

    fn page(&self, start: u64, end: u64) -> Vec<TreeRow> {
        let end = end.min(self.tree.row_count());
        let start = start.min(end);
        let rows: Vec<_> = (start..end)
            .filter_map(|k| Some((self.tree.row(k)?, self.tree.path_of(k)?)))
            .collect();
        let pairs: Vec<_> = rows.iter().map(|(r, _)| (r.node, r.parent)).collect();
        self.src
            .cells_batch(&pairs)
            .into_iter()
            .zip(rows)
            .map(|(row, (r, path))| TreeRow {
                row,
                depth: r.depth,
                expandable: self.src.expandable(r.node),
                expanded: r.expanded,
                path,
                target: self.src.target(r.node),
            })
            .collect()
    }

    fn row_count(&self) -> u64 {
        self.tree.row_count()
    }

    fn toggle(&mut self, row: u64) {
        let src = &self.src;
        if let Toggle::Expanding(e) = self.tree.toggle(row, |n| src.expandable(n)) {
            self.tree.fill(&e, src.children(e.node));
        }
    }

    fn sort(&mut self, col: usize, descending: bool) -> bool {
        if !self.src.sortable(col) {
            return false;
        }
        let Some(src) = self.src.sorted_by(col, descending) else {
            return false;
        };
        let expanded: HashSet<S::Node> = self.tree.expanded_nodes().into_iter().collect();
        *self = Self::new(Arc::new(src));
        self.reexpand(expanded);
        true
    }

    fn reveal(&mut self, object: u32) -> Option<u64> {
        let chain = self.src.chain_to(object)?;
        let mut path: Path = Vec::new();
        // The nodes this reveal expanded, collapsed again when it fails.
        let mut opened: Vec<Path> = Vec::new();
        for (level, &want) in chain.iter().enumerate() {
            if level > 0 && self.tree.expansion(&path).is_none() {
                let expanded = self
                    .tree
                    .row_of_path(&path)
                    .is_some_and(|row| self.expand(row));
                if !expanded {
                    self.collapse(&opened);
                    return None;
                }
                opened.push(path.clone());
            }
            let Some(ci) = self.tree.find_child(&path, u64::MAX, |n| n == want) else {
                self.collapse(&opened);
                return None;
            };
            path.push(ci);
        }
        if path.is_empty() {
            return None;
        }
        self.tree.row_of_path(&path)
    }
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;

    use super::super::FromTreeSpec;
    use super::super::proto::{Handle, Reply, Request, TreeHead, TreeRow, decode, encode};
    use super::super::server::Server;
    use super::super::server::tests::{call, failed, open as open_rows};
    use super::super::testheap::{heap_of, tiny_dump};
    use crate::adapter::{DOM_ROOT, DomNode, Heap};
    use crate::lazy_tree::ChildList;
    use crate::sources::{DomSpec, Dominators, HistQuery};
    use crate::ui::tree_table::TreeSource;

    /// A server over `heap`, and the ids of its calls.
    struct Fixture {
        server: Server,
        id: u64,
    }

    impl Fixture {
        fn new(heap: &Arc<Heap>) -> Self {
            let mut server = Server::new();
            server.set_heap(Arc::clone(heap));
            Self { server, id: 0 }
        }

        fn call(&mut self, req: Request) -> Reply {
            call(&mut self.server, &mut self.id, req)
        }

        fn open(&mut self, spec: DomSpec) -> TreeHead {
            let req = Request::OpenTree {
                kind: Dominators::KIND,
                spec: encode(&spec).unwrap(),
            };
            match self.call(req) {
                Reply::Tree(opened) => opened,
                r => panic!("{spec:?}: {r:?}"),
            }
        }

        fn rows(&mut self, tree: Handle, start: u64, end: u64) -> Vec<TreeRow> {
            match self.call(Request::TreeRows { tree, start, end }) {
                Reply::TreePage(rows) => rows,
                r => panic!("rows {start}..{end}: {r:?}"),
            }
        }

        fn toggle(&mut self, tree: Handle, row: u64) -> u64 {
            match self.call(Request::ToggleTree { tree, row }) {
                Reply::TreeChanged { row_count } => row_count,
                r => panic!("toggle {row}: {r:?}"),
            }
        }

        fn sort(&mut self, tree: Handle, col: u32, descending: bool) -> TreeHead {
            let req = Request::SortTree {
                tree,
                col,
                descending,
            };
            match self.call(req) {
                Reply::Tree(opened) => opened,
                r => panic!("sort by {col}: {r:?}"),
            }
        }

        fn reveal(&mut self, tree: Handle, object: u32) -> (Option<u64>, u64) {
            match self.call(Request::RevealInTree { tree, object }) {
                Reply::Revealed { row, row_count } => (row, row_count),
                r => panic!("reveal {object}: {r:?}"),
            }
        }
    }

    /// Checks `page` (the first visible rows) is `src`'s tree with the rows it marks expanded
    /// expanded: each row's cells, kind, depth, path and target, in `src`'s order.
    pub(in crate::remote) fn check_flat(page: &[TreeRow], src: &Dominators) {
        fn walk(
            page: &[TreeRow],
            src: &Dominators,
            parent: DomNode,
            path: &mut Vec<u32>,
            k: &mut usize,
        ) {
            let kids = src.children(parent);
            for j in 0..u32::try_from(kids.count()).unwrap() {
                let Some(got) = page.get(*k) else {
                    return;
                };
                let node = kids.at(j).unwrap();
                path.push(j);
                let want = src.cells(node, parent);
                assert_eq!(got.row.cells, want.cells, "row {k}");
                assert_eq!(got.row.kind, want.kind, "row {k}");
                assert_eq!(got.path, *path, "row {k}");
                assert_eq!(got.depth as usize + 1, path.len(), "row {k}");
                assert_eq!(got.expandable, src.expandable(node), "row {k}");
                assert_eq!(got.target, src.target(node), "row {k}");
                *k += 1;
                if got.expanded {
                    walk(page, src, node, path, k);
                }
                path.pop();
            }
        }
        let mut k = 0;
        walk(page, src, DOM_ROOT, &mut Vec::new(), &mut k);
        assert_eq!(k, page.len(), "rows past the end of the tree");
    }

    /// The first expandable child of `node` with its index.
    pub(in crate::remote) fn first_expandable(
        src: &Dominators,
        node: DomNode,
    ) -> Option<(u32, DomNode)> {
        let kids = src.children(node);
        let n = u32::try_from(kids.count().min(10_000)).unwrap();
        (0..n)
            .filter_map(|i| Some((i, kids.at(i)?)))
            .find(|&(_, c)| src.expandable(c))
    }

    /// The row a page shows `node` in.
    fn row_of(page: &[TreeRow], src: &Dominators, node: DomNode) -> Option<usize> {
        let target = src.target(node);
        page.iter().position(|r| r.target == target)
    }

    /// Sorts the tree by every sortable column both ways; after each the first level is the
    /// sorted source's, and `kept` (expanded before) are expanded still.
    fn check_sorts(f: &mut Fixture, direct: &Dominators, opened: &TreeHead, kept: &[DomNode]) {
        let shown = 500;
        for col in 0..opened.columns.len() {
            if !direct.sortable(col) {
                continue;
            }
            for descending in [false, true] {
                let c = u32::try_from(col).unwrap();
                let sorted = direct.sorted_by(col, descending).unwrap();
                let after = f.sort(opened.handle, c, descending);
                assert_eq!(after.handle, opened.handle);
                assert_eq!(after.sort_order, Some((c, descending)));
                let page = f.rows(opened.handle, 0, shown);
                assert_eq!(page.len() as u64, after.row_count.min(shown));
                check_flat(&page, &sorted);
                // A reveal of a node the sort expanded again finds it without expanding more.
                for &node in kept {
                    let (row, count) = f.reveal(opened.handle, node);
                    let row = row.unwrap_or_else(|| panic!("{node} by {col} {descending}"));
                    assert_eq!(count, after.row_count, "{node} by {col} {descending}");
                    let got = f.rows(opened.handle, row, row + 1);
                    assert_eq!(got[0].target, sorted.target(node));
                    assert!(got[0].expanded, "{node} by {col} {descending}");
                }
            }
        }
    }

    /// Reveals the last node of `chain` (from the first level down) in a new tree.
    fn check_reveal(f: &mut Fixture, direct: &Dominators, chain: &[DomNode]) {
        let &object = chain.last().unwrap();
        assert_eq!(direct.chain_to(object).as_deref(), Some(chain));
        let opened = f.open(DomSpec::default());
        let (row, row_count) = f.reveal(opened.handle, object);
        let row = usize::try_from(row.unwrap()).unwrap();
        let page = f.rows(opened.handle, 0, u64::MAX);
        assert_eq!(page.len() as u64, row_count);
        check_flat(&page, direct);
        let got = &page[row];
        assert_eq!(got.target, direct.target(object));
        assert_eq!(got.path.len(), chain.len());
        for ancestor in &chain[..chain.len() - 1] {
            let r = row_of(&page, direct, *ancestor).unwrap();
            assert!(page[r].expanded);
            assert!(got.path.starts_with(&page[r].path));
        }
        // Not in the tree: nothing changes.
        assert_eq!(f.reveal(opened.handle, u32::MAX), (None, row_count));
        assert_eq!(f.rows(opened.handle, 0, u64::MAX).len(), page.len());
    }

    #[test]
    fn open_lists_the_first_level() {
        let heap = heap_of(tiny_dump());
        let direct = Dominators::new(Arc::clone(&heap));
        let mut f = Fixture::new(&heap);
        let opened = f.open(DomSpec::default());
        let kids = direct.children(DOM_ROOT);
        assert_eq!(opened.row_count, kids.count());
        assert_eq!(opened.columns.len(), direct.columns().len());
        let sortable: Vec<bool> = (0..opened.columns.len())
            .map(|c| direct.sortable(c))
            .collect();
        assert_eq!(opened.sortable, sortable);
        assert_eq!(opened.sort_order, Some((3, true)));
        decode::<()>(&opened.info).unwrap();
        let page = f.rows(opened.handle, 0, u64::MAX);
        assert_eq!(page.len() as u64, kids.count());
        assert!(page.iter().all(|r| r.depth == 0 && !r.expanded));
        assert!(page.iter().any(|r| r.expandable));
        check_flat(&page, &direct);
        // A page past the end is clamped.
        assert!(
            f.rows(opened.handle, opened.row_count, opened.row_count + 5)
                .is_empty()
        );
        // A spec with an order opens in it.
        let sorted = f.open(DomSpec {
            sort: Some((0, false)),
        });
        assert_eq!(sorted.sort_order, Some((0, false)));
        assert_ne!(sorted.handle, opened.handle);
    }

    #[test]
    fn a_toggle_shows_and_hides_the_children() {
        let heap = heap_of(tiny_dump());
        let direct = Dominators::new(Arc::clone(&heap));
        let mut f = Fixture::new(&heap);
        let opened = f.open(DomSpec::default());
        let before = f.rows(opened.handle, 0, u64::MAX);
        let (i, node) = first_expandable(&direct, DOM_ROOT).unwrap();
        let kids = direct.children(node);
        // The tiny tree's first expandable node (the array) has several children.
        assert!(kids.count() >= 2);
        let n = f.toggle(opened.handle, u64::from(i));
        assert_eq!(n, opened.row_count + kids.count());
        let after = f.rows(opened.handle, 0, u64::MAX);
        assert_eq!(after.len() as u64, n);
        check_flat(&after, &direct);
        let (i, c) = (i as usize, usize::try_from(kids.count()).unwrap());
        assert!(after[i].expanded);
        for (j, r) in after[i + 1..=i + c].iter().enumerate() {
            assert_eq!(r.depth, 1);
            assert_eq!(
                r.path,
                [u32::try_from(i).unwrap(), u32::try_from(j).unwrap()]
            );
        }
        for (a, b) in after[i + c + 1..].iter().zip(&before[i + 1..]) {
            assert_eq!(a.path, b.path);
            assert_eq!(a.target, b.target);
        }
        // A leaf does not change.
        let leaf = after.iter().position(|r| !r.expandable).unwrap();
        assert_eq!(f.toggle(opened.handle, leaf as u64), n);
        check_flat(&f.rows(opened.handle, 0, u64::MAX), &direct);
        // Toggled again, the children go.
        assert_eq!(f.toggle(opened.handle, i as u64), opened.row_count);
        let again = f.rows(opened.handle, 0, u64::MAX);
        assert_eq!(again.len(), before.len());
        assert!(again.iter().all(|r| r.depth == 0 && !r.expanded));
        check_flat(&again, &direct);
    }

    #[test]
    fn a_sort_keeps_the_expanded_nodes() {
        let heap = heap_of(tiny_dump());
        let direct = Dominators::new(Arc::clone(&heap));
        let mut f = Fixture::new(&heap);
        let opened = f.open(DomSpec::default());
        let (i, top) = first_expandable(&direct, DOM_ROOT).unwrap();
        f.toggle(opened.handle, u64::from(i));
        let (j, below) = first_expandable(&direct, top).unwrap();
        f.toggle(opened.handle, u64::from(i + 1 + j));
        check_sorts(&mut f, &direct, &opened, &[top, below]);
        // A column that does not sort.
        let req = Request::SortTree {
            tree: opened.handle,
            col: 9,
            descending: false,
        };
        assert!(failed(&f.call(req)));
    }

    #[test]
    fn a_reveal_expands_the_ancestors() {
        let heap = heap_of(tiny_dump());
        let direct = Dominators::new(Arc::clone(&heap));
        let mut f = Fixture::new(&heap);
        // Three levels: the array, `a1`, `a2`.
        let (_, a) = first_expandable(&direct, DOM_ROOT).unwrap();
        let (_, b) = first_expandable(&direct, a).unwrap();
        let (_, c) = first_expandable(&direct, b).unwrap();
        check_reveal(&mut f, &direct, &[a, b, c]);
    }

    #[test]
    fn what_a_tree_cannot_serve_fails() {
        let heap = heap_of(tiny_dump());
        let mut f = Fixture {
            server: Server::new(),
            id: 0,
        };
        let spec = encode(&DomSpec::default()).unwrap();
        let open = Request::OpenTree {
            kind: Dominators::KIND,
            spec: spec.clone(),
        };
        // No heap yet.
        assert!(failed(&f.call(open)));
        f.server.set_heap(Arc::clone(&heap));
        // Unknown handles.
        let all = |tree| {
            [
                Request::TreeRows {
                    tree,
                    start: 0,
                    end: 9,
                },
                Request::ToggleTree { tree, row: 0 },
                Request::SortTree {
                    tree,
                    col: 0,
                    descending: false,
                },
                Request::RevealInTree { tree, object: 0 },
                Request::CloseTree { tree },
            ]
        };
        for req in all(99) {
            assert!(failed(&f.call(req)));
        }
        // Trees and rows share the handles but not the requests.
        let tree = f.open(DomSpec::default()).handle;
        let rows = open_rows(&mut f.server, &mut f.id, &HistQuery::default()).handle;
        assert_ne!(tree, rows);
        let fetch = Request::Fetch {
            rows: tree,
            start: 0,
            end: 9,
        };
        assert!(failed(&f.call(fetch)));
        assert!(failed(&f.call(Request::CloseRows { rows: tree })));
        for req in all(rows) {
            assert!(failed(&f.call(req)));
        }
        // Closed.
        assert!(matches!(f.call(Request::CloseTree { tree }), Reply::Closed));
        for req in all(tree) {
            assert!(failed(&f.call(req)));
        }
        // A new heap drops the trees.
        let second = f.open(DomSpec::default()).handle;
        f.server.set_heap(Arc::clone(&heap));
        assert!(failed(&f.call(Request::CloseTree { tree: second })));
        // A spec that does not decode.
        let req = Request::OpenTree {
            kind: Dominators::KIND,
            spec: vec![0xff, 0xff, 0xff],
        };
        assert!(failed(&f.call(req)));
        let third = f.open(DomSpec::default()).handle;
        assert!(![tree, rows, second].contains(&third));
    }

    /// Open, expand, sort and reveal over `${VERNE_FIXTURES}/graph-g1.hprof`.
    #[test]
    #[ignore = "needs VERNE_FIXTURES"]
    fn fixture_tree_through_the_server_matches() {
        let dir = std::env::var("VERNE_FIXTURES")
            .expect("set VERNE_FIXTURES to the folder that holds graph-g1.hprof");
        let path = std::path::Path::new(&dir).join("graph-g1.hprof");
        let dump =
            std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let heap = heap_of(dump);
        let direct = Dominators::new(Arc::clone(&heap));
        let mut f = Fixture::new(&heap);
        let opened = f.open(DomSpec::default());
        check_flat(&f.rows(opened.handle, 0, 500), &direct);
        let (i, top) = first_expandable(&direct, DOM_ROOT).unwrap();
        let n = f.toggle(opened.handle, u64::from(i));
        assert_eq!(n, opened.row_count + direct.children(top).count());
        check_flat(&f.rows(opened.handle, 0, 500), &direct);
        check_sorts(&mut f, &direct, &opened, &[top]);
        let kids = direct.children(top);
        let second = kids.at(0).unwrap();
        check_reveal(&mut f, &direct, &[top, second]);
    }
}

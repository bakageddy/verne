//! Lists and small trees of precomputed rows: what the engine's summaries return (GC roots by
//! kind and class, class loaders, duplicate classes, top consumers, big drops, immediate
//! dominators). One [`Records`] holds the summary's numbers, not its text: names are formatted
//! when their rows are drawn, a page at a time, on the background executor.
//!
//! The rows a summary holds are bounded by what it summarises (classes, loaders, root kinds,
//! packages, the objects above a threshold), not by the object count; the objects under a row
//! (the objects a GC root kind holds, of one class) are read when the row is expanded.

use std::cmp::Ordering;
use std::sync::Arc;

use gpui_kit::SharedString;

use crate::adapter::Heap;
use crate::format::{group_digits, percent, signed_count, signed_size, size};
use crate::objects::{labelled, target_in};
use crate::ui::style::Kind;
use crate::ui::tree_table::TreeSource;
use crate::ui::vtable::{ColumnSpec, Row, Target};

/// A value cell.
#[derive(Debug, Clone)]
pub(crate) enum Val {
    Blank,
    Num(u64),
    /// Bytes (exact or in binary units, as the size switch says).
    Bytes(u64),
    /// A size in bytes not known yet (retained sizes with the graph stage).
    Maybe(Option<u64>),
    /// The share of [`Records::total`] these bytes are.
    Share(u64),
    Text(SharedString),
    /// A signed difference in counts (`+12`).
    Delta(i64),
    /// A signed difference in bytes.
    DeltaBytes(i64),
    /// A signed difference not known (retained sizes without the full stage on both sides).
    MaybeDelta(Option<i64>),
}

impl Val {
    fn text(&self, total: u64) -> SharedString {
        match self {
            Self::Blank | Self::Maybe(None) | Self::MaybeDelta(None) => SharedString::default(),
            Self::Num(n) => group_digits(*n).into(),
            Self::Bytes(n) | Self::Maybe(Some(n)) => size(*n).into(),
            Self::Share(n) => percent(*n, total).into(),
            Self::Text(t) => t.clone(),
            Self::Delta(d) => signed_count(*d).into(),
            Self::DeltaBytes(d) | Self::MaybeDelta(Some(d)) => signed_size(*d).into(),
        }
    }

    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (
                Self::Delta(a) | Self::DeltaBytes(a) | Self::MaybeDelta(Some(a)),
                Self::Delta(b) | Self::DeltaBytes(b) | Self::MaybeDelta(Some(b)),
            ) => a.cmp(b),
            _ => self.number().cmp(&other.number()),
        }
    }

    fn number(&self) -> u64 {
        match self {
            Self::Num(n) | Self::Bytes(n) | Self::Maybe(Some(n)) | Self::Share(n) => *n,
            _ => 0,
        }
    }
}

/// What a row's first cell names.
#[derive(Debug, Clone)]
pub(crate) enum Name {
    Text(SharedString),
    /// A class, by its index.
    Class(u32),
    /// An object, by its id (its label is read from the dump when drawn).
    Object(u32),
}

/// The objects under a row, read when it is expanded (on the background executor when there
/// are many).
pub(crate) type ReadObjects = Arc<dyn Fn(&Heap) -> Vec<u32> + Send + Sync>;

/// What is under a row.
pub(crate) enum Kids {
    None,
    /// Other records, by index.
    Recs(Box<[u32]>),
    /// Objects, known when the summary was made.
    Objects(Box<[u32]>),
    /// Objects read on expansion; `count` bounds the work.
    Read {
        count: u64,
        read: ReadObjects,
    },
}

pub(crate) struct Rec {
    pub name: Name,
    pub kind: Option<Kind>,
    pub target: Option<Target>,
    /// One per column after the first.
    pub vals: Box<[Val]>,
    pub kids: Kids,
}

impl Rec {
    pub(crate) fn new(name: Name, kind: Option<Kind>, vals: impl Into<Box<[Val]>>) -> Self {
        Self {
            name,
            kind,
            target: None,
            vals: vals.into(),
            kids: Kids::None,
        }
    }

    pub(crate) fn target(mut self, t: Option<Target>) -> Self {
        self.target = t;
        self
    }

    pub(crate) fn kids(mut self, k: Kids) -> Self {
        self.kids = k;
        self
    }
}

/// What an object row under a record shows in each column after the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjCol {
    Blank,
    Shallow,
    Retained,
    /// Its retained size as a share of [`Records::total`].
    Share,
}

/// A node of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RNode {
    Root,
    Rec(u32),
    /// Object `id` under record `parent`.
    Obj {
        id: u32,
        parent: u32,
    },
}

/// A summary's rows as a tree (a list is a tree of one level).
pub(crate) struct Records {
    heap: Arc<Heap>,
    columns: Arc<[ColumnSpec]>,
    obj_cols: Arc<[ObjCol]>,
    recs: Arc<[Rec]>,
    top: Arc<[u32]>,
    /// The bytes share columns divide by.
    pub total: u64,
    /// `(column, descending)`; `None` keeps the summary's order.
    sort: Option<(usize, bool)>,
    /// Keeps the first level in the summary's order (its groups), sorting the levels under it.
    fixed_top: bool,
}

/// Rows formatted for objects: labels of strings cut to this many characters.
const STRING_CHARS: usize = 80;

impl Records {
    pub(crate) fn new(
        heap: Arc<Heap>,
        columns: Vec<ColumnSpec>,
        obj_cols: Vec<ObjCol>,
        recs: Vec<Rec>,
        top: Vec<u32>,
        total: u64,
    ) -> Self {
        Self {
            heap,
            columns: columns.into(),
            obj_cols: obj_cols.into(),
            recs: recs.into(),
            top: top.into(),
            total,
            sort: None,
            fixed_top: false,
        }
    }

    /// How many records there are (the self-check compares them with the engine's rows).
    pub(crate) fn len(&self) -> usize {
        self.recs.len()
    }

    /// The sum of the numbers in value column `col` (0: the column after the name).
    pub(crate) fn sum(&self, col: usize) -> u64 {
        self.recs
            .iter()
            .filter_map(|r| match r.vals.get(col)? {
                Val::Num(n) | Val::Bytes(n) | Val::Share(n) | Val::Maybe(Some(n)) => Some(*n),
                _ => None,
            })
            .sum()
    }

    /// A flat list: every record on the first level, in order.
    pub(crate) fn list(
        heap: Arc<Heap>,
        columns: Vec<ColumnSpec>,
        recs: Vec<Rec>,
        total: u64,
    ) -> Self {
        let n = u32::try_from(recs.len()).unwrap_or(u32::MAX);
        let cols = columns.len().saturating_sub(1);
        Self::new(
            heap,
            columns,
            vec![ObjCol::Blank; cols],
            recs,
            (0..n).collect(),
            total,
        )
    }

    pub(crate) fn fixed_top(mut self) -> Self {
        self.fixed_top = true;
        self
    }

    pub(crate) fn rec(&self, i: u32) -> Option<&Rec> {
        self.recs.get(i as usize)
    }

    fn sorted(&self, ids: &[u32], top: bool) -> Vec<RNode> {
        let mut ids = ids.to_vec();
        if let Some((col, desc)) = self.sort
            && !(top && self.fixed_top)
        {
            let v = self.heap.session.index().ok();
            let name = |i: u32| -> String {
                match self.recs.get(i as usize).map(|r| &r.name) {
                    Some(Name::Text(t)) => t.to_string(),
                    Some(Name::Class(c)) => v
                        .as_ref()
                        .and_then(|v| v.classes.get(*c))
                        .map_or_else(String::new, |c| c.name.clone()),
                    _ => String::new(),
                }
            };
            ids.sort_by(|&a, &b| {
                let o = if col == 0 {
                    name(a).cmp(&name(b))
                } else {
                    let va = self.recs.get(a as usize).and_then(|r| r.vals.get(col - 1));
                    let vb = self.recs.get(b as usize).and_then(|r| r.vals.get(col - 1));
                    match (va, vb) {
                        (Some(x), Some(y)) => x.cmp(y),
                        _ => Ordering::Equal,
                    }
                };
                if desc { o.reverse() } else { o }
            });
        }
        ids.into_iter().map(RNode::Rec).collect()
    }

    fn objects(&self, parent: u32, mut ids: Vec<u32>) -> Vec<RNode> {
        if let Some((col, desc)) = self.sort
            && col > 0
            && let Ok(v) = self.heap.session.index()
        {
            let key = |id: u32| match self.obj_cols.get(col - 1) {
                Some(ObjCol::Shallow) => v.shallow_of(id).unwrap_or(0),
                Some(ObjCol::Retained | ObjCol::Share) => v
                    .full
                    .as_ref()
                    .and_then(|f| f.retained.get(id as usize).copied())
                    .unwrap_or(0),
                _ => 0,
            };
            ids.sort_by_key(|&id| key(id));
            if desc {
                ids.reverse();
            }
        }
        ids.into_iter()
            .map(|id| RNode::Obj { id, parent })
            .collect()
    }
}

impl TreeSource for Records {
    type Node = RNode;
    type Kids = Vec<RNode>;

    fn columns(&self) -> Vec<ColumnSpec> {
        self.columns.to_vec()
    }

    fn root(&self) -> RNode {
        RNode::Root
    }

    fn expandable(&self, node: RNode) -> bool {
        match node {
            RNode::Root => true,
            RNode::Rec(i) => self.rec(i).is_some_and(|r| match &r.kids {
                Kids::None => false,
                Kids::Recs(k) | Kids::Objects(k) => !k.is_empty(),
                Kids::Read { count, .. } => *count > 0,
            }),
            RNode::Obj { .. } => false,
        }
    }

    fn cost(&self, node: RNode) -> u64 {
        match node {
            RNode::Root => self.top.len() as u64,
            RNode::Rec(i) => self.rec(i).map_or(0, |r| match &r.kids {
                Kids::None => 0,
                Kids::Recs(k) | Kids::Objects(k) => k.len() as u64,
                // Reading goes over the summary's source (the roots of a kind, say).
                Kids::Read { .. } => u64::MAX,
            }),
            RNode::Obj { .. } => 0,
        }
    }

    fn children(&self, node: RNode) -> Vec<RNode> {
        match node {
            RNode::Root => self.sorted(&self.top, true),
            RNode::Rec(i) => match self.rec(i).map(|r| &r.kids) {
                Some(Kids::Recs(k)) => self.sorted(k, false),
                Some(Kids::Objects(k)) => self.objects(i, k.to_vec()),
                Some(Kids::Read { read, .. }) => self.objects(i, read(&self.heap)),
                _ => Vec::new(),
            },
            RNode::Obj { .. } => Vec::new(),
        }
    }

    fn cells(&self, node: RNode, parent: RNode) -> Row {
        self.cells_batch(&[(node, parent)])
            .pop()
            .unwrap_or_default()
    }

    fn cells_batch(&self, rows: &[(RNode, RNode)]) -> Vec<Row> {
        let blank = || Row::from(vec![SharedString::default(); self.columns.len()]);
        let r = self.heap.with(|q| {
            rows.iter()
                .map(|&(node, _)| match node {
                    RNode::Root => blank(),
                    RNode::Rec(i) => {
                        let Some(r) = self.rec(i) else {
                            return blank();
                        };
                        let (name, kind) = match &r.name {
                            Name::Text(t) => (t.clone(), r.kind),
                            Name::Class(c) => (
                                q.index
                                    .classes
                                    .get(*c)
                                    .map_or_else(|| "?".into(), |c| c.name.clone().into()),
                                r.kind,
                            ),
                            Name::Object(id) => {
                                let (l, k) = labelled(q, *id, STRING_CHARS);
                                (l.into(), r.kind.or(k))
                            }
                        };
                        let mut cells = Vec::with_capacity(self.columns.len());
                        cells.push(name);
                        cells.extend(r.vals.iter().map(|v| v.text(self.total)));
                        cells.resize(self.columns.len(), SharedString::default());
                        Row::from(cells).with_kind(kind)
                    }
                    RNode::Obj { id, .. } => {
                        let (l, k) = labelled(q, id, STRING_CHARS);
                        let shallow = q.index.shallow_of(id).unwrap_or(0);
                        let retained = q
                            .index
                            .full
                            .as_ref()
                            .and_then(|f| f.retained.get(id as usize).copied());
                        let mut cells = Vec::with_capacity(self.columns.len());
                        cells.push(l.into());
                        cells.extend(self.obj_cols.iter().map(|c| match c {
                            ObjCol::Blank => SharedString::default(),
                            ObjCol::Shallow => size(shallow).into(),
                            ObjCol::Retained => {
                                retained.map_or_else(SharedString::default, |r| size(r).into())
                            }
                            ObjCol::Share => retained.map_or_else(SharedString::default, |r| {
                                percent(r, self.total).into()
                            }),
                        }));
                        cells.resize(self.columns.len(), SharedString::default());
                        Row::from(cells).with_kind(k)
                    }
                })
                .collect::<Vec<_>>()
        });
        r.unwrap_or_else(|_| rows.iter().map(|_| blank()).collect())
    }

    fn slow_cells(&self) -> bool {
        true
    }

    fn target(&self, node: RNode) -> Option<Target> {
        match node {
            RNode::Rec(i) => self.rec(i)?.target,
            RNode::Obj { id, .. } => self.heap.with(|q| target_in(q, id)).ok(),
            RNode::Root => None,
        }
    }

    fn same_nodes(&self, other: &Self) -> bool {
        let same_name = |a: &Name, b: &Name| match (a, b) {
            (Name::Text(x), Name::Text(y)) => x == y,
            (Name::Class(x), Name::Class(y)) | (Name::Object(x), Name::Object(y)) => x == y,
            _ => false,
        };
        self.sort == other.sort
            && self.top == other.top
            && self.recs.len() == other.recs.len()
            && self
                .recs
                .iter()
                .zip(other.recs.iter())
                .all(|(a, b)| same_name(&a.name, &b.name))
    }

    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        Some(Self {
            heap: self.heap.clone(),
            columns: self.columns.clone(),
            obj_cols: self.obj_cols.clone(),
            recs: self.recs.clone(),
            top: self.top.clone(),
            total: self.total,
            sort: Some((col, descending)),
            fixed_top: self.fixed_top,
        })
    }
}

//! Data sources for the views of single objects: the reference trees, the paths from GC roots,
//! the instances of a class, the threads, and the leak report's lines. Each asks the engine
//! (through [`Heap::with`]) and formats only the rows asked for; what each one holds is said on
//! its type. Rows that read the dump (field names, string text) are formatted on the background
//! executor.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use verne_engine::{
    AllReferences, Excludes, InstanceOrder, MergedPaths, ObjectBrief, ObjectKind, Options,
    PathFilter, PathOptions, PathStatus, Query, RefCursor, Referrers, brief, dominator_chain,
    instances_of, merged_paths, path_to_root, root_kinds, sort_instances, thread_frame, threads,
    vias_to,
};
use verne_index::verne_graph::NONE;

use crate::adapter::Heap;
use crate::format::{group_digits, percent, size};
use crate::lazy_tree::ChildList;
use crate::remote::FromTreeSpec;
use crate::remote::proto::TreeKind;
use crate::sources::Window;
use crate::ui::paged::RowSource;
use crate::ui::style::Kind;
use crate::ui::tree_table::TreeSource;
use crate::ui::vtable::{ColumnSpec, Row, SortKey, TableModel, Target, VTable};

/// Characters of a string shown in a row that names an object.
pub(crate) const ROW_STRING_CHARS: usize = 80;

/// `class <name> @ 0x...` or `<class> @ 0x... "text"`: how every view names an object.
pub(crate) fn brief_label(b: &ObjectBrief<'_>) -> String {
    let mut s = match b.describes {
        Some(d) => format!("class {d} @ {:#x}", b.address),
        None => format!("{} @ {:#x}", b.class, b.address),
    };
    if let Some(t) = &b.string {
        s.push_str(" \"");
        s.push_str(&t.text);
        if !t.complete {
            s.push('\u{2026}');
        }
        s.push('"');
    }
    s
}

/// The label of object `id` ([`brief_label`]); strings show up to `string_chars` characters
/// (reads the dump; 0 reads nothing).
pub(crate) fn object_label(q: &Query<'_, '_>, id: u32, string_chars: usize) -> String {
    labelled(q, id, string_chars).0
}

/// The label of object `id` with its kind (what its row's marker shows).
pub(crate) fn labelled(q: &Query<'_, '_>, id: u32, string_chars: usize) -> (String, Option<Kind>) {
    brief(&q.objects, id, string_chars).map_or_else(
        |_| (format!("object {id}"), None),
        |b| (brief_label(&b), Some(Kind::of(b.kind))),
    )
}

/// The object `id` as a row target.
pub(crate) fn target_in(q: &Query<'_, '_>, id: u32) -> Target {
    Target {
        object: id,
        class: q.index.class_of(id),
    }
}

/// The GC root kinds of `id`, joined (empty when it is not a root).
pub(crate) fn root_kinds_of(heap: &Heap, id: u32) -> String {
    heap.session.index().map_or_else(
        |_| String::new(),
        |v| root_kinds(&v.roots.entries, id).join(", "),
    )
}

/// The dominators from the top of the tree down to `id` (needs the full stage).
pub(crate) fn dominators_of(heap: &Heap, id: u32) -> Option<Vec<u32>> {
    heap.with(|q| dominator_chain(q.heap.as_ref()?, id)).ok()?
}

/// The size columns every object list shares.
pub(crate) fn size_columns() -> [ColumnSpec; 3] {
    [
        ColumnSpec::number("Shallow bytes", 130.),
        ColumnSpec::number("Retained bytes", 150.),
        ColumnSpec::share("% of reachable", 150.),
    ]
}

/// Shallow, retained (`...` without the full stage) and its share of `base` bytes.
pub(crate) fn size_cells(q: &Query<'_, '_>, id: u32, base: u64) -> [SharedString; 3] {
    let shallow = q.index.shallow_of(id).unwrap_or(0);
    match q.index.full.as_ref() {
        Some(f) => {
            let retained = f.retained.get(id as usize).copied().unwrap_or(0);
            [
                size(shallow).into(),
                size(retained).into(),
                percent(retained, base).into(),
            ]
        }
        None => [
            size(shallow).into(),
            "\u{2026}".into(),
            SharedString::default(),
        ],
    }
}

fn empty_row(n: usize) -> Row {
    vec![SharedString::default(); n].into()
}

// ---- references ----

/// Which references a tree follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Dir {
    /// The objects an object refers to (its first reference is its class).
    Outgoing,
    /// The objects that refer to it (reachable referrers only; needs the full stage).
    Incoming,
}

/// A row of a reference tree: object `id`, reached as reference number `slot` of `from`
/// (outgoing), or as referrer number `slot` of `from` (incoming). `from` is [`NONE`] for the
/// tree's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RefNode {
    pub id: u32,
    pub from: u32,
    pub slot: u32,
}

/// The references of one object by number: outgoing ones read in place from the index's
/// outbound list; incoming ones are the distinct referrers, found by number through
/// [`Referrers`]. Holds a window of [`crate::sources::WINDOW`] ids, so an array with millions
/// of elements costs what the rows on screen cost.
pub(crate) struct RefKids {
    heap: Arc<Heap>,
    of: u32,
    dir: Dir,
    len: u64,
    referrers: Option<Referrers>,
    window: Mutex<Window>,
    /// Sorted by a column: `(id, slot)` of each child in display order (8 bytes a child);
    /// `None` keeps the index's order, read through the window.
    sorted: Option<Vec<(u32, u32)>>,
}

impl RefKids {
    fn fill(&self, start: u64, count: u64) -> Vec<u32> {
        let Ok(v) = self.heap.session.index() else {
            return Vec::new();
        };
        match (self.dir, &self.referrers, v.full.as_ref()) {
            (Dir::Outgoing, _, _) => {
                let out = v.outbound_of(self.of);
                let s = usize::try_from(start).unwrap_or(usize::MAX).min(out.len());
                let e = usize::try_from(start + count)
                    .unwrap_or(usize::MAX)
                    .min(out.len());
                out.get(s..e).unwrap_or_default().to_vec()
            }
            (Dir::Incoming, Some(r), Some(f)) => {
                let sources = f.inbound_of(self.of);
                (start..start + count)
                    .filter_map(|i| r.get(sources, i))
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

impl ChildList<RefNode> for RefKids {
    fn count(&self) -> u64 {
        self.len
    }

    fn at(&self, i: u32) -> Option<RefNode> {
        if let Some(v) = &self.sorted {
            let &(id, slot) = v.get(i as usize)?;
            return Some(RefNode {
                id,
                from: self.of,
                slot,
            });
        }
        let id = Window::get(&self.window, u64::from(i), self.len, |s, n| self.fill(s, n))?;
        Some(RefNode {
            id,
            from: self.of,
            slot: i,
        })
    }

    fn stored(&self) -> u64 {
        self.sorted
            .as_ref()
            .map_or_else(|| Window::len(&self.window), |v| v.len() as u64)
    }
}

/// Cursors kept per reference tree (the arrays whose rows were formatted last).
const CURSORS: usize = 8;

/// The outgoing or incoming references of `subject`, as a tree: expanding a row follows that
/// object's own references in the same direction. Each row says how the reference is held
/// (the field, array index, static or thread root; for a referrer, each of its references to
/// the object). Keeps a [`RefCursor`] per array recently shown ([`CURSORS`] of them), so
/// paging deep into one costs what the page costs.
pub(crate) struct RefTree {
    pub heap: Arc<Heap>,
    pub subject: u32,
    pub dir: Dir,
    base: u64,
    cursors: Mutex<Vec<RefCursor>>,
    /// The order of each level: `(column, descending)`; `None` is the index's order
    /// (field order outgoing, referrer ids ascending incoming).
    sort: Option<(usize, bool)>,
}

/// Columns of a reference tree.
const REF_NAME: usize = 0;
const REF_HOW: usize = 1;

/// How an outgoing reference is held, as a sort key: an array's elements by index (their
/// order in the index), any other reference by its text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HowKey {
    Element(u64),
    Text(Box<str>),
}

impl RefTree {
    pub(crate) fn new(heap: Arc<Heap>, subject: u32, dir: Dir) -> Self {
        let base = heap.reachable_bytes();
        Self {
            heap,
            subject,
            dir,
            base,
            cursors: Mutex::default(),
            sort: None,
        }
    }

    /// The columns of a tree in direction `dir` (what a table shows before the tree opens).
    pub(crate) fn column_specs(dir: Dir) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        let (first, how) = match dir {
            Dir::Outgoing => ("Refers to", "Held in"),
            Dir::Incoming => ("Referred to by", "Through"),
        };
        vec![
            ColumnSpec::name(first, 360.),
            ColumnSpec::mono(how, 170.),
            s,
            r,
            p,
        ]
    }

    /// How each outgoing reference of `from` is held (one walk of its references; an array's
    /// elements are in index order already, so only its class is told apart).
    fn how_keys(q: &Query<'_, '_>, from: u32, len: usize) -> Vec<HowKey> {
        let array = brief(&q.objects, from, 0).is_ok_and(|b| b.kind == ObjectKind::Array);
        if array {
            return (0..len as u64)
                .map(|s| {
                    if s == 0 {
                        HowKey::Text("<class>".into())
                    } else {
                        HowKey::Element(s)
                    }
                })
                .collect();
        }
        let mut keys = vec![HowKey::Text("".into()); len];
        let mut cursor = RefCursor::new(q.index, from);
        let _ = cursor.visit(&q.objects, 0, |k, via, _| {
            if let Some(x) = usize::try_from(k).ok().and_then(|k| keys.get_mut(k)) {
                *x = HowKey::Text(via.to_string().into());
            }
            true
        });
        keys
    }

    /// References (outgoing) or referrer entries (incoming) of `id` in the index.
    fn degree(&self, id: u32) -> u64 {
        let Ok(v) = self.heap.session.index() else {
            return 0;
        };
        match self.dir {
            Dir::Outgoing => v.outbound_of(id).len() as u64,
            Dir::Incoming => v.full.as_ref().map_or(0, |f| f.inbound_of(id).len() as u64),
        }
    }

    /// How each of `slots` (outgoing references of `from`, by number) is held: one walk of the
    /// cursor over the range they span.
    fn outgoing_vias(&self, q: &Query<'_, '_>, from: u32, slots: &[u32]) -> Vec<String> {
        let blank = || vec![String::new(); slots.len()];
        let (Some(&lo), Some(&hi)) = (slots.iter().min(), slots.iter().max()) else {
            return Vec::new();
        };
        let Ok(mut cursors) = self.cursors.lock() else {
            return blank();
        };
        let i = if let Some(i) = cursors.iter().position(|c| c.object() == from) {
            i
        } else {
            if cursors.len() >= CURSORS {
                cursors.remove(0);
            }
            cursors.push(RefCursor::new(q.index, from));
            cursors.len() - 1
        };
        let Some(cursor) = cursors.get_mut(i) else {
            return blank();
        };
        let span = usize::try_from(hi - lo).unwrap_or(0) + 1;
        let mut got: Vec<Option<String>> = vec![None; span];
        let _ = cursor.visit(&q.objects, u64::from(lo), |k, via, _| {
            if let Some(slot) = usize::try_from(k - u64::from(lo))
                .ok()
                .and_then(|j| got.get_mut(j))
            {
                *slot = Some(via.to_string());
            }
            k < u64::from(hi)
        });
        slots
            .iter()
            .map(|&s| {
                got.get((s - lo) as usize)
                    .and_then(Clone::clone)
                    .unwrap_or_default()
            })
            .collect()
    }

    fn how_held(&self, q: &Query<'_, '_>, rows: &[(RefNode, RefNode)]) -> Vec<String> {
        let mut how: Vec<String> = vec![String::new(); rows.len()];
        match self.dir {
            Dir::Outgoing => {
                let mut parents: Vec<u32> = rows
                    .iter()
                    .map(|r| r.0.from)
                    .filter(|&f| f != NONE)
                    .collect();
                parents.sort_unstable();
                parents.dedup();
                for from in parents {
                    let idx: Vec<usize> = (0..rows.len())
                        .filter(|&i| rows.get(i).is_some_and(|r| r.0.from == from))
                        .collect();
                    let slots: Vec<u32> = idx
                        .iter()
                        .filter_map(|&i| rows.get(i).map(|r| r.0.slot))
                        .collect();
                    for (i, v) in idx.into_iter().zip(self.outgoing_vias(q, from, &slots)) {
                        if let Some(h) = how.get_mut(i) {
                            *h = v;
                        }
                    }
                }
            }
            Dir::Incoming => {
                for (h, (n, _)) in how.iter_mut().zip(rows) {
                    if n.from == NONE {
                        continue;
                    }
                    *h = vias_to(&q.objects, n.id, n.from).map_or_else(
                        |_| String::new(),
                        |v| {
                            v.iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        },
                    );
                }
            }
        }
        how
    }

    /// The children of `of`, `(id, slot)`, sorted by column `col` (ties by slot).
    fn sorted_kids(&self, of: u32, col: usize, desc: bool) -> Vec<(u32, u32)> {
        let heap = &self.heap;
        let Ok(view) = heap.session.index() else {
            return Vec::new();
        };
        let ids: Vec<u32> = match (self.dir, view.full.as_ref()) {
            (Dir::Outgoing, _) => view.outbound_of(of).to_vec(),
            // The distinct referrers, ascending (the inbound list is sorted).
            (Dir::Incoming, Some(f)) => {
                let mut v = f.inbound_of(of).to_vec();
                v.dedup();
                v
            }
            (Dir::Incoming, None) => Vec::new(),
        };
        let mut v: Vec<(u32, u32)> = ids.into_iter().zip(0u32..).collect();
        match col {
            REF_HOW => {
                let keys = heap
                    .with(|q| Self::how_keys(q, of, v.len()))
                    .unwrap_or_default();
                let key = |slot: u32| keys.get(slot as usize);
                v.sort_by(|a, b| {
                    let o = key(a.1).cmp(&key(b.1));
                    (if desc { o.reverse() } else { o }).then(a.1.cmp(&b.1))
                });
            }
            REF_NAME => {
                let ranks = heap.class_ranks();
                crate::sources::sort_by_key_par(&mut v, desc, |&(id, s)| {
                    (Heap::name_key(&view, ranks, id), s)
                });
            }
            2 => crate::sources::sort_by_key_par(&mut v, desc, |&(id, s)| {
                (view.shallow_of(id).unwrap_or(0), s)
            }),
            _ => {
                let retained = view.full.as_ref().map_or(&[][..], |f| f.retained);
                crate::sources::sort_by_key_par(&mut v, desc, |&(id, s)| {
                    (retained.get(id as usize).copied().unwrap_or(0), s)
                });
            }
        }
        v
    }
}

impl TreeSource for RefTree {
    type Node = RefNode;
    type Kids = RefKids;

    fn columns(&self) -> Vec<ColumnSpec> {
        Self::column_specs(self.dir)
    }

    fn root(&self) -> RefNode {
        RefNode {
            id: self.subject,
            from: NONE,
            slot: 0,
        }
    }

    fn expandable(&self, node: RefNode) -> bool {
        self.degree(node.id) > 0
    }

    /// Outgoing: a window is read when asked for. Incoming: one pass over the referrer entries.
    /// Sorted: every child is read, and sorted.
    fn cost(&self, node: RefNode) -> u64 {
        match (self.dir, self.sort) {
            (_, Some(_)) => self
                .degree(node.id)
                .saturating_mul(crate::sources::SORT_COST),
            (Dir::Outgoing, None) => 1,
            (Dir::Incoming, None) => self.degree(node.id),
        }
    }

    fn children(&self, node: RefNode) -> RefKids {
        let (len, referrers) = match self.dir {
            Dir::Outgoing => (self.degree(node.id), None),
            Dir::Incoming => {
                let r = self
                    .heap
                    .session
                    .index()
                    .ok()
                    .and_then(|v| v.full.map(|f| Referrers::new(f.inbound_of(node.id))));
                (r.as_ref().map_or(0, Referrers::len), r)
            }
        };
        let mut kids = RefKids {
            heap: self.heap.clone(),
            of: node.id,
            dir: self.dir,
            len,
            referrers,
            window: Mutex::default(),
            sorted: None,
        };
        if let Some((col, desc)) = self.sort {
            kids.sorted = Some(self.sorted_kids(node.id, col, desc));
        }
        kids
    }

    fn slow_cells(&self) -> bool {
        true
    }

    fn cells(&self, node: RefNode, parent: RefNode) -> Row {
        self.cells_batch(&[(node, parent)])
            .pop()
            .unwrap_or_else(|| empty_row(5))
    }

    fn cells_batch(&self, rows: &[(RefNode, RefNode)]) -> Vec<Row> {
        self.heap
            .with(|q| {
                let how = self.how_held(q, rows);
                rows.iter()
                    .zip(how)
                    .map(|((n, _), h)| {
                        let [a, b, c] = size_cells(q, n.id, self.base);
                        let (label, kind) = labelled(q, n.id, ROW_STRING_CHARS);
                        let cells: [SharedString; 5] = [label.into(), h.into(), a, b, c];
                        Row::from(cells).with_kind(kind)
                    })
                    .collect()
            })
            .unwrap_or_else(|_| rows.iter().map(|_| empty_row(5)).collect())
    }

    fn target(&self, node: RefNode) -> Option<Target> {
        self.heap.with(|q| target_in(q, node.id)).ok()
    }

    /// Every column; how a referrer holds the object ("Through") would read every
    /// referrer of a level from the dump, so that one keeps the index's order.
    fn sortable(&self, col: usize) -> bool {
        col < 5 && (col != REF_HOW || self.dir == Dir::Outgoing)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.sort
    }

    fn sort_key(&self, node: RefNode, col: usize) -> Option<SortKey> {
        match col {
            REF_HOW => {
                if node.from == NONE {
                    return None;
                }
                let keys = self
                    .heap
                    .with(|q| {
                        let n = q.index.outbound_of(node.from).len();
                        Self::how_keys(q, node.from, n)
                    })
                    .ok()?;
                Some(match keys.get(node.slot as usize)? {
                    HowKey::Element(i) => SortKey::Num(i128::from(*i)),
                    HowKey::Text(t) => SortKey::Text(t.to_string()),
                })
            }
            c => object_key(&self.heap, node.id, c.saturating_sub(1)),
        }
    }

    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        Some(Self {
            heap: self.heap.clone(),
            subject: self.subject,
            dir: self.dir,
            base: self.base,
            cursors: Mutex::default(),
            sort: Some((col, descending)),
        })
    }
}

// ---- paths from GC roots ----

/// A node of the merged paths, formatted.
#[derive(Debug)]
pub(crate) struct PathRow {
    pub id: u32,
    pub parent: Option<u32>,
    pub cells: Row,
}

/// What a client opens a reference tree with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RefSpec {
    /// The tree's root object.
    pub subject: u32,
    pub dir: Dir,
}

impl FromTreeSpec for RefTree {
    const KIND: TreeKind = TreeKind::References;
    type Spec = RefSpec;
    type Info = ();

    fn build(heap: &Arc<Heap>, spec: &RefSpec) -> Self {
        Self::new(Arc::clone(heap), spec.subject, spec.dir)
    }

    fn info(&self) {}
}

/// The merged shortest paths from GC roots to one object, as a tree from the object down to
/// the roots. Built in the background; holds one formatted row per node, at most
/// [`PathOptions::max_paths`] paths' worth.
pub(crate) struct PathTree {
    pub object: u32,
    pub include_weak: bool,
    pub status: PathStatus,
    pub paths: u64,
    pub truncated: bool,
    pub rows: Vec<PathRow>,
    /// Per node, its children (referrers one step closer to the roots).
    kids: Vec<Vec<u32>>,
    /// The objects of the shortest path (root first), from [`path_to_root`].
    pub shortest: Vec<u32>,
    /// How the thread at the start of the shortest path holds the next object.
    pub held: Option<String>,
    /// The error met, if the search could not finish.
    pub error: Option<String>,
}

/// Levels of the first path expanded when the paths arrive (a path can be thousands of
/// objects long; each level expanded is a row the tree walks).
pub(crate) const REVEAL_LEVELS: usize = 200;

/// The virtual root of a [`PathTree`].
pub(crate) const PATH_ROOT: u32 = u32::MAX;

fn path_rows(q: &Query<'_, '_>, m: &MergedPaths<'_, '_>, base: u64) -> Vec<PathRow> {
    m.nodes
        .iter()
        .map(|n| {
            let id = n.object.id;
            let via = n.via.as_ref().map_or_else(String::new, ToString::to_string);
            let mut root = n.root_kinds.join(", ");
            if let Some(t) = &n.thread {
                let name = t
                    .name
                    .as_deref()
                    .map_or_else(String::new, |x| format!(" \"{x}\""));
                let frame = t
                    .frame
                    .as_ref()
                    .map_or_else(String::new, |f| format!(", {f}"));
                root = format!("{root}: thread{name}{frame}");
            }
            let [shallow, retained, share] = size_cells(q, id, base);
            let cells: [SharedString; 6] = [
                brief_label(&n.object).into(),
                via.into(),
                root.into(),
                shallow,
                retained,
                share,
            ];
            PathRow {
                id,
                parent: n.parent.and_then(|p| u32::try_from(p).ok()),
                cells: Row::from(cells).with_kind(Some(if n.root_kinds.is_empty() {
                    Kind::of(n.object.kind)
                } else {
                    Kind::GcRoot
                })),
            }
        })
        .collect()
}

impl PathTree {
    /// The columns of a path tree (what a table shows before the tree arrives).
    pub(crate) fn column_specs() -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![
            ColumnSpec::name("Object, then what refers to it", 360.),
            ColumnSpec::mono("Through", 150.),
            ColumnSpec::text("GC root", 280.),
            s,
            r,
            p,
        ]
    }

    fn empty(object: u32, include_weak: bool) -> Self {
        Self {
            object,
            include_weak,
            status: PathStatus::NotFound,
            paths: 0,
            truncated: false,
            rows: Vec::new(),
            kids: Vec::new(),
            shortest: Vec::new(),
            held: None,
            error: None,
        }
    }

    /// Searches (on the background executor: it may visit [`PathOptions::search_limit`]
    /// objects). Leaves out weak, soft and phantom referents as Eclipse MAT does unless
    /// `include_weak`.
    pub(crate) fn find(heap: &Heap, object: u32, include_weak: bool) -> Self {
        let base = heap.reachable_bytes();
        let mut t = Self::empty(object, include_weak);
        let r = heap.with(|q| -> Result<(), verne_engine::QueryError> {
            let heap_view = q.heap()?;
            let stacks = q.stacks;
            let frames = |th: u32, d: u32| thread_frame(heap_view, stacks, th, d);
            let mat = Excludes::new(q.objects);
            let filter: &dyn PathFilter = if include_weak { &AllReferences } else { &mat };
            let opts = PathOptions::default();
            let m = merged_paths(&q.objects, filter, !include_weak, &frames, object, &opts)?;
            let p = path_to_root(&q.objects, filter, !include_weak, &frames, object, &opts)?;
            if let Some(e) = mat.take_error() {
                return Err(e);
            }
            t.status = m.status;
            t.paths = m.paths;
            t.truncated = m.truncated;
            t.rows = path_rows(q, &m, base);
            t.shortest = p.steps.iter().map(|s| s.object.id).collect();
            t.held = p.thread.map(|th| {
                let name = th.name.map_or_else(String::new, |n| format!(" \"{n}\""));
                let frame = th
                    .frame
                    .map_or_else(String::new, |f| format!(", frame {f}"));
                let kind = th.root_kind.map_or_else(String::new, |k| format!(" ({k})"));
                format!("held by thread{name}{frame}{kind}")
            });
            Ok(())
        });
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => t.error = Some(e.to_string()),
        }
        t.kids = vec![Vec::new(); t.rows.len()];
        for (i, r) in (0u32..).zip(&t.rows) {
            if let Some(p) = r.parent
                && let Some(k) = t.kids.get_mut(p as usize)
            {
                k.push(i);
            }
        }
        t
    }

    /// The nodes from the object down to its nearest GC root (the first child each time).
    pub(crate) fn first_path(&self) -> Vec<u32> {
        let mut chain = Vec::new();
        if self.rows.is_empty() {
            return chain;
        }
        let mut n = 0u32;
        loop {
            chain.push(n);
            match self.kids.get(n as usize).and_then(|k| k.first()) {
                Some(&c) => n = c,
                None => return chain,
            }
        }
    }

    /// The objects of the rows of [`first_path`](Self::first_path), the object first.
    pub(crate) fn first_path_objects(&self) -> Vec<u32> {
        self.first_path()
            .iter()
            .filter_map(|&n| self.rows.get(n as usize).map(|r| r.id))
            .collect()
    }

    pub(crate) fn status_text(&self) -> String {
        let weak = if self.include_weak {
            "every reference followed"
        } else {
            "weak, soft and phantom referents left out"
        };
        if let Some(e) = &self.error {
            return format!("The search failed: {e}");
        }
        match self.status {
            PathStatus::Found => format!(
                "{} path{} from GC roots{}; the shortest has {} objects{}; {weak}",
                self.paths,
                if self.paths == 1 { "" } else { "s" },
                if self.truncated {
                    " (more exist; the first ones are shown)"
                } else {
                    ""
                },
                self.shortest.len(),
                self.held
                    .as_deref()
                    .map_or_else(String::new, |h| format!(", {h}")),
            ),
            PathStatus::SearchLimit => format!(
                "No path found within {} objects visited; {weak}",
                group_digits(PathOptions::default().search_limit as u64)
            ),
            PathStatus::NotFound if self.include_weak => {
                "No path from a GC root (unreachable object)".into()
            }
            PathStatus::NotFound => format!(
                "No path from a GC root through strong references; {weak} (the object may be \
                 held only weakly)"
            ),
        }
    }
}

/// What a client opens a path tree with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PathSpec {
    /// The object the paths lead to.
    pub object: u32,
    /// Follow weak, soft and phantom references.
    pub include_weak: bool,
}

impl FromTreeSpec for PathTree {
    const KIND: TreeKind = TreeKind::Paths;
    type Spec = PathSpec;
    /// What the search found, as the panel tells it.
    type Info = String;

    fn build(heap: &Arc<Heap>, spec: &PathSpec) -> Self {
        Self::find(heap, spec.object, spec.include_weak)
    }

    fn info(&self) -> String {
        self.status_text()
    }

    /// The first path (its first [`REVEAL_LEVELS`] levels) when `object` is the tree's own.
    fn chain_to(&self, object: u32) -> Option<Vec<u32>> {
        if object != self.object {
            return None;
        }
        let mut chain = self.first_path();
        chain.truncate(REVEAL_LEVELS);
        (!chain.is_empty()).then_some(chain)
    }
}

impl TreeSource for PathTree {
    type Node = u32;
    type Kids = Vec<u32>;

    fn columns(&self) -> Vec<ColumnSpec> {
        Self::column_specs()
    }

    fn root(&self) -> u32 {
        PATH_ROOT
    }

    fn expandable(&self, node: u32) -> bool {
        match node {
            PATH_ROOT => !self.rows.is_empty(),
            n => self.kids.get(n as usize).is_some_and(|k| !k.is_empty()),
        }
    }

    fn cost(&self, _node: u32) -> u64 {
        1
    }

    fn children(&self, node: u32) -> Vec<u32> {
        match node {
            PATH_ROOT if self.rows.is_empty() => Vec::new(),
            PATH_ROOT => vec![0],
            n => self.kids.get(n as usize).cloned().unwrap_or_default(),
        }
    }

    fn cells(&self, node: u32, _parent: u32) -> Row {
        self.rows
            .get(node as usize)
            .map_or_else(|| empty_row(6), |r| r.cells.clone())
    }

    fn target(&self, node: u32) -> Option<Target> {
        let r = self.rows.get(node as usize)?;
        Some(Target {
            object: r.id,
            class: None,
        })
    }
}

// ---- instances ----

/// The objects of one class in display order: one `u32` per instance, the one allocation the
/// view needs (its sort order). With the full stage, reachable objects, largest retained first
/// (as `verne instances`); with the graph stage, every object, largest shallow first. Built on
/// the background executor.
pub(crate) struct Instances {
    heap: Arc<Heap>,
    pub class: u32,
    pub ids: Vec<u32>,
    /// The column the ids are ordered by, and whether largest first.
    pub sort: (usize, bool),
    /// Whether the list has the full stage's view (reachable objects, retained sizes).
    pub full: bool,
    /// Seconds the scan and the sort took.
    pub seconds: f64,
    base: u64,
}

/// Sorts objects by column `col` of an object list (name, shallow, retained, share of
/// retained), ties by id: the name by class rank then address, in parallel when long.
pub(crate) fn sort_objects(heap: &Heap, ids: &mut [u32], col: usize, descending: bool) {
    let Ok(v) = heap.session.index() else {
        return;
    };
    if col == 0 {
        let ranks = heap.class_ranks();
        crate::sources::sort_by_key_par(ids, descending, |&id| (Heap::name_key(&v, ranks, id), id));
    } else {
        let order = if col == 1 {
            InstanceOrder::Shallow
        } else {
            InstanceOrder::Retained
        };
        sort_instances(&v, ids, order, descending);
    }
}

/// The key of object `id` in column `col` of an object list (name, shallow, retained, share).
pub(crate) fn object_key(heap: &Heap, id: u32, col: usize) -> Option<SortKey> {
    let v = heap.session.index().ok()?;
    Some(match col {
        0 => {
            let (r, a) = Heap::name_key(&v, heap.class_ranks(), id);
            SortKey::Name(r, a)
        }
        1 => SortKey::Num(i128::from(v.shallow_of(id).unwrap_or(0))),
        _ => SortKey::Num(i128::from(
            v.full
                .as_ref()
                .and_then(|f| f.retained.get(id as usize).copied())
                .unwrap_or(0),
        )),
    })
}

impl Instances {
    /// Scans the heap for `class`'s objects.
    pub(crate) fn build(heap: Arc<Heap>, class: u32) -> Self {
        let sort = if heap.has_full() {
            (2, true)
        } else {
            (1, true)
        };
        Self::build_sorted(heap, class, sort)
    }

    /// Scans the heap for `class`'s objects in the order `sort` (column, descending).
    pub(crate) fn build_sorted(heap: Arc<Heap>, class: u32, sort: (usize, bool)) -> Self {
        let t = web_time::Instant::now();
        let full = heap.has_full();
        let sort = if full || sort.0 < 2 { sort } else { (1, true) };
        let mut ids = heap
            .session
            .index()
            .map_or_else(|_| Vec::new(), |v| instances_of(&v, class, full));
        sort_objects(&heap, &mut ids, sort.0, sort.1);
        let base = heap.reachable_bytes();
        Self {
            heap,
            class,
            ids,
            sort,
            full,
            seconds: t.elapsed().as_secs_f64(),
            base,
        }
    }

    /// The same instances in another order: a copy of the ids, sorted (the current list stays
    /// on screen, and its pages in flight, until the new one replaces it). No rescan.
    pub(crate) fn sorted(&self, col: usize, descending: bool) -> Self {
        let t = web_time::Instant::now();
        let mut ids = self.ids.clone();
        sort_objects(&self.heap, &mut ids, col, descending);
        Self {
            heap: self.heap.clone(),
            class: self.class,
            ids,
            sort: (col, descending),
            full: self.full,
            seconds: t.elapsed().as_secs_f64(),
            base: self.base,
        }
    }

    pub(crate) fn class_name(&self) -> String {
        self.heap.class_name(self.class)
    }
}

impl RowSource for Instances {
    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![ColumnSpec::name("Object", 360.), s, r, p]
    }

    fn row_count(&self) -> u64 {
        self.ids.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        self.heap
            .with(|q| {
                rows.filter_map(|r| self.ids.get(usize::try_from(r).ok()?).copied())
                    .map(|id| {
                        let [a, b, c] = size_cells(q, id, self.base);
                        let (label, kind) = labelled(q, id, ROW_STRING_CHARS);
                        let cells: [SharedString; 4] = [label.into(), a, b, c];
                        Row::from(cells).with_kind(kind)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        self.ids.get(usize::try_from(row).ok()?).copied()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        self.ids.iter().position(|&id| id == key).map(|p| p as u64)
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = *self.ids.get(usize::try_from(row).ok()?)?;
        Some(Target {
            object: id,
            class: Some(self.class),
        })
    }

    /// Every column; the retained ones with the full stage.
    fn sortable(&self, col: usize) -> bool {
        col < 2 || (col < 4 && self.full)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        object_key(&self.heap, *self.ids.get(usize::try_from(row).ok()?)?, col)
    }

    /// The view sorts (it keeps the list while the sorted copy is made).
    fn owner_sorts(&self) -> bool {
        true
    }
}

/// What a client lists a class's instances with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct InstSpec {
    pub class: u32,
    /// The order: `(column, descending)`; `None` for the largest first.
    pub sort: Option<(u32, bool)>,
}

/// What the instances view reads of the built list besides the rows.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct InstInfo {
    /// Whether the list has the full stage's view (reachable objects, retained sizes).
    pub full: bool,
    pub class_name: String,
    /// Seconds the scan and the sort took.
    pub seconds: f64,
}

impl crate::remote::FromSpec for Instances {
    const KIND: crate::remote::proto::RowsKind = crate::remote::proto::RowsKind::Instances;
    type Spec = InstSpec;
    type Info = InstInfo;

    fn build(heap: &Arc<Heap>, spec: &InstSpec) -> Self {
        let heap = Arc::clone(heap);
        match spec.sort {
            Some((col, desc)) => Self::build_sorted(
                heap,
                spec.class,
                (usize::try_from(col).unwrap_or(usize::MAX), desc),
            ),
            None => Self::build(heap, spec.class),
        }
    }

    fn info(&self) -> InstInfo {
        InstInfo {
            full: self.full,
            class_name: self.class_name(),
            seconds: self.seconds,
        }
    }
}

// ---- threads ----

/// An object a frame holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Held {
    pub id: u32,
    pub root_kind: &'static str,
    /// Whether the thread retains it (the thread is its immediate dominator).
    pub retained_by_thread: bool,
}

/// One stack frame and what it holds.
#[derive(Debug)]
pub(crate) struct FrameRow {
    /// `class.method(Source.java:12)`, or a note for objects held outside any frame.
    pub label: SharedString,
    pub held: Vec<Held>,
}

#[derive(Debug)]
pub(crate) struct ThreadRow {
    pub id: u32,
    pub name: SharedString,
    pub class: SharedString,
    pub frames: Vec<FrameRow>,
}

/// Every thread with its frames and what each holds, from the engine's thread query, taken out
/// of it (it borrows the index): ids, and one string per thread name, class and frame. Largest
/// retained size first. A thread count, not an object count (plus the objects frames hold).
#[derive(Debug, Default)]
pub(crate) struct Threads {
    pub rows: Vec<ThreadRow>,
}

impl Threads {
    /// Asks the engine for every thread, each with its frames (needs the full stage).
    pub(crate) fn build(heap: &Heap) -> Result<Self, String> {
        let names = heap.session.thread_names().map_err(|e| e.to_string())?;
        let r = heap.with(|q| -> Result<Self, String> {
            let h = q.heap().map_err(|e| e.to_string())?;
            let all = Options {
                thread_details: usize::MAX,
                ..Options::default()
            };
            let list = threads(h, Some(q.stacks), names, &all);
            let rows = list
                .iter()
                .map(|t| {
                    let held = |l: &verne_engine::Local<'_>| Held {
                        id: l.object.id,
                        root_kind: l.root_kind,
                        retained_by_thread: l.dominated_by_thread,
                    };
                    let mut frames: Vec<FrameRow> = t
                        .frames
                        .iter()
                        .map(|f| FrameRow {
                            label: f.frame.to_string().into(),
                            held: f.objects.iter().map(held).collect(),
                        })
                        .collect();
                    if !t.other_locals.is_empty() {
                        frames.push(FrameRow {
                            label: "(held outside the Java frames: JNI, native stack, monitors)"
                                .into(),
                            held: t.other_locals.iter().map(held).collect(),
                        });
                    }
                    ThreadRow {
                        id: t.object.id,
                        name: t.name.unwrap_or("(unnamed)").to_owned().into(),
                        class: t.object.class.to_owned().into(),
                        frames,
                    }
                })
                .collect();
            Ok(Self { rows })
        });
        r.map_err(|e| e.to_string())?
    }
}

/// A row of the threads tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ThreadNode {
    Root,
    Thread(u32),
    Frame(u32, u32),
    Held(u32, u32, u32),
}

pub(crate) struct ThreadTree {
    pub heap: Arc<Heap>,
    pub threads: Arc<Threads>,
    /// Why the threads cannot be read (then there are none).
    error: Option<String>,
    /// Seconds reading the threads took.
    seconds: f64,
    base: u64,
    /// The order of the threads and of the objects each frame holds: `(column, descending)`.
    /// Frames keep their stack order.
    sort: (usize, bool),
}

/// What the threads view reads of the built threads besides the rows.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ThreadsInfo {
    /// Why the threads cannot be read.
    pub error: Option<String>,
    pub count: u64,
    /// Seconds reading the threads took.
    pub seconds: f64,
}

/// Columns of the threads tree.
const TH_NAME: usize = 0;
const TH_CLASS: usize = 1;
const TH_SHALLOW: usize = 2;

impl ThreadTree {
    /// Reads every thread with its frames (needs the full stage).
    pub(crate) fn read(heap: Arc<Heap>) -> Self {
        let t = web_time::Instant::now();
        let (threads, error) = match Threads::build(&heap) {
            Ok(threads) => (threads, None),
            Err(e) => (Threads::default(), Some(e)),
        };
        let mut tree = Self::new(heap, Arc::new(threads));
        tree.error = error;
        tree.seconds = t.elapsed().as_secs_f64();
        tree
    }

    fn new(heap: Arc<Heap>, threads: Arc<Threads>) -> Self {
        let base = heap.reachable_bytes();
        Self {
            heap,
            threads,
            error: None,
            seconds: 0.,
            base,
            // The engine's order: largest retained first.
            sort: (3, true),
        }
    }

    /// Shallow (column 2) or retained (3, 4) bytes of `id`.
    fn size_of(v: &verne_index::HeapView<'_>, id: u32, col: usize) -> u64 {
        if col == TH_SHALLOW {
            v.shallow_of(id).unwrap_or(0)
        } else {
            v.full
                .as_ref()
                .and_then(|f| f.retained.get(id as usize).copied())
                .unwrap_or(0)
        }
    }

    /// Thread indices in the tree's order (ties by index).
    fn sorted_threads(&self) -> Vec<u32> {
        let rows = &self.threads.rows;
        let mut v: Vec<u32> = (0..count_u32(rows.len())).collect();
        let (col, desc) = self.sort;
        let row = |i: u32| rows.get(i as usize);
        let view = self.heap.session.index().ok();
        v.sort_by(|&a, &b| {
            let o = match (col, row(a), row(b)) {
                (TH_NAME, Some(x), Some(y)) => x.name.cmp(&y.name),
                (TH_CLASS, Some(x), Some(y)) => x.class.cmp(&y.class),
                (c, Some(x), Some(y)) => view.as_ref().map_or(std::cmp::Ordering::Equal, |v| {
                    Self::size_of(v, x.id, c).cmp(&Self::size_of(v, y.id, c))
                }),
                _ => std::cmp::Ordering::Equal,
            };
            (if desc { o.reverse() } else { o }).then(a.cmp(&b))
        });
        v
    }

    /// The objects frame `f` of thread `t` holds, in the tree's order (ties by index).
    #[allow(clippy::many_single_char_names)] // thread, frame, held, and the pairs compared
    fn sorted_held(&self, t: u32, f: u32) -> Vec<u32> {
        let held = self.frame(t, f).map_or(&[][..], |x| x.held.as_slice());
        let mut v: Vec<u32> = (0..count_u32(held.len())).collect();
        let Ok(view) = self.heap.session.index() else {
            return v;
        };
        let (col, desc) = self.sort;
        let ranks = self.heap.class_ranks();
        let h = |i: u32| held.get(i as usize);
        v.sort_by(|&a, &b| {
            let o = match (col, h(a), h(b)) {
                (TH_NAME, Some(x), Some(y)) => {
                    Heap::name_key(&view, ranks, x.id).cmp(&Heap::name_key(&view, ranks, y.id))
                }
                (TH_CLASS, Some(x), Some(y)) => {
                    (x.root_kind, x.retained_by_thread).cmp(&(y.root_kind, y.retained_by_thread))
                }
                (c, Some(x), Some(y)) => {
                    Self::size_of(&view, x.id, c).cmp(&Self::size_of(&view, y.id, c))
                }
                _ => std::cmp::Ordering::Equal,
            };
            (if desc { o.reverse() } else { o }).then(a.cmp(&b))
        });
        v
    }

    fn thread(&self, t: u32) -> Option<&ThreadRow> {
        self.threads.rows.get(t as usize)
    }

    fn frame(&self, t: u32, f: u32) -> Option<&FrameRow> {
        self.thread(t)?.frames.get(f as usize)
    }

    fn held(&self, t: u32, f: u32, k: u32) -> Option<Held> {
        self.frame(t, f)?.held.get(k as usize).copied()
    }

    fn row(&self, q: &Query<'_, '_>, node: ThreadNode) -> Row {
        let empty = SharedString::default;
        let kind = match node {
            ThreadNode::Root => None,
            ThreadNode::Thread(_) => Some(Kind::Thread),
            ThreadNode::Frame(..) => Some(Kind::Group),
            ThreadNode::Held(..) => Some(Kind::GcRoot),
        };
        let cells: [SharedString; 5] = match node {
            ThreadNode::Root => [empty(), empty(), empty(), empty(), empty()],
            ThreadNode::Thread(t) => {
                let Some(row) = self.thread(t) else {
                    return empty_row(5);
                };
                let [shallow, retained, share] = size_cells(q, row.id, self.base);
                [
                    row.name.clone(),
                    row.class.clone(),
                    shallow,
                    retained,
                    share,
                ]
            }
            ThreadNode::Frame(t, f) => {
                let Some(fr) = self.frame(t, f) else {
                    return empty_row(5);
                };
                let holds = match fr.held.len() {
                    0 => String::new(),
                    1 => "holds 1 object".to_owned(),
                    n => format!("holds {n} objects"),
                };
                [fr.label.clone(), holds.into(), empty(), empty(), empty()]
            }
            ThreadNode::Held(t, f, k) => {
                let Some(held) = self.held(t, f, k) else {
                    return empty_row(5);
                };
                let [shallow, retained, share] = size_cells(q, held.id, self.base);
                let how = if held.retained_by_thread {
                    format!("{} (retained by the thread)", held.root_kind)
                } else {
                    held.root_kind.to_owned()
                };
                [
                    object_label(q, held.id, 0).into(),
                    how.into(),
                    shallow,
                    retained,
                    share,
                ]
            }
        };
        Row::from(cells).with_kind(kind)
    }
}

fn count_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl TreeSource for ThreadTree {
    type Node = ThreadNode;
    type Kids = Vec<ThreadNode>;

    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![
            ColumnSpec::name("Thread / frame / object held", 360.),
            ColumnSpec::text("Class / root", 260.),
            s,
            r,
            p,
        ]
    }

    fn root(&self) -> ThreadNode {
        ThreadNode::Root
    }

    fn expandable(&self, node: ThreadNode) -> bool {
        match node {
            ThreadNode::Root => true,
            ThreadNode::Thread(t) => self.thread(t).is_some_and(|x| !x.frames.is_empty()),
            ThreadNode::Frame(t, f) => self.frame(t, f).is_some_and(|x| !x.held.is_empty()),
            ThreadNode::Held(..) => false,
        }
    }

    fn cost(&self, _node: ThreadNode) -> u64 {
        1
    }

    fn children(&self, node: ThreadNode) -> Vec<ThreadNode> {
        match node {
            ThreadNode::Root => self
                .sorted_threads()
                .into_iter()
                .map(ThreadNode::Thread)
                .collect(),
            ThreadNode::Thread(t) => (0..count_u32(self.thread(t).map_or(0, |x| x.frames.len())))
                .map(|f| ThreadNode::Frame(t, f))
                .collect(),
            ThreadNode::Frame(t, f) => self
                .sorted_held(t, f)
                .into_iter()
                .map(|k| ThreadNode::Held(t, f, k))
                .collect(),
            ThreadNode::Held(..) => Vec::new(),
        }
    }

    fn cells(&self, node: ThreadNode, parent: ThreadNode) -> Row {
        self.cells_batch(&[(node, parent)])
            .pop()
            .unwrap_or_else(|| empty_row(5))
    }

    fn cells_batch(&self, rows: &[(ThreadNode, ThreadNode)]) -> Vec<Row> {
        self.heap
            .with(|q| rows.iter().map(|&(n, _)| self.row(q, n)).collect())
            .unwrap_or_default()
    }

    fn target(&self, node: ThreadNode) -> Option<Target> {
        let id = match node {
            ThreadNode::Thread(t) => self.thread(t)?.id,
            ThreadNode::Held(t, f, k) => self.held(t, f, k)?.id,
            ThreadNode::Root | ThreadNode::Frame(..) => return None,
        };
        self.heap.with(|q| target_in(q, id)).ok()
    }

    fn sortable(&self, col: usize) -> bool {
        col < 5
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        Some(self.sort)
    }

    /// Frames keep their stack order: they have no key.
    #[allow(clippy::many_single_char_names)] // thread, frame, held, column
    fn sort_key(&self, node: ThreadNode, col: usize) -> Option<SortKey> {
        match node {
            ThreadNode::Thread(t) => {
                let r = self.thread(t)?;
                match col {
                    TH_NAME => Some(SortKey::Text(r.name.to_string())),
                    TH_CLASS => Some(SortKey::Text(r.class.to_string())),
                    c => {
                        let v = self.heap.session.index().ok()?;
                        Some(SortKey::Num(i128::from(Self::size_of(&v, r.id, c))))
                    }
                }
            }
            ThreadNode::Held(t, f, k) => {
                let h = self.held(t, f, k)?;
                match col {
                    TH_CLASS => Some(SortKey::Text(format!(
                        "{}{}",
                        h.root_kind,
                        u8::from(h.retained_by_thread)
                    ))),
                    c => object_key(&self.heap, h.id, c.saturating_sub(1)),
                }
            }
            ThreadNode::Root | ThreadNode::Frame(..) => None,
        }
    }

    fn sorted_by(&self, col: usize, descending: bool) -> Option<Self> {
        Some(Self {
            heap: self.heap.clone(),
            threads: self.threads.clone(),
            error: self.error.clone(),
            seconds: self.seconds,
            base: self.base,
            sort: (col, descending),
        })
    }
}

impl crate::remote::FromTreeSpec for ThreadTree {
    const KIND: crate::remote::proto::TreeKind = crate::remote::proto::TreeKind::Threads;
    type Spec = ();
    type Info = ThreadsInfo;

    fn build(heap: &Arc<Heap>, (): &()) -> Self {
        Self::read(Arc::clone(heap))
    }

    fn info(&self) -> ThreadsInfo {
        ThreadsInfo {
            error: self.error.clone(),
            count: self.threads.rows.len() as u64,
            seconds: self.seconds,
        }
    }
}

// ---- report lines ----

/// The leak report's lines: one string per line (the text is a few thousand lines; the table
/// lays out only those on screen).
pub(crate) struct Lines {
    pub lines: Vec<SharedString>,
}

impl TableModel for Lines {
    fn columns(&self) -> Vec<ColumnSpec> {
        vec![ColumnSpec::mono("Leak report", 600.).flexible()]
    }

    fn row_count(&self) -> u64 {
        self.lines.len() as u64
    }

    fn cells(&self, row: u64) -> Option<&[SharedString]> {
        let i = usize::try_from(row).ok()?;
        self.lines.get(i).map(std::slice::from_ref)
    }

    fn rows_needed(&mut self, _rows: Range<u64>, _cx: &mut gpui_kit::Context<VTable<Self>>) {}
}

/// One object of the leak report, as the view shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LeakObject {
    pub id: u32,
    pub label: SharedString,
    pub kind: Option<Kind>,
    pub retained: u64,
}

/// What a suspect's accumulation point holds, by class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HeldClass {
    pub class: u32,
    pub name: SharedString,
    pub objects: u64,
    pub shallow: u64,
    pub percent: f64,
}

/// One leak suspect, as the view shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LeakSuspect {
    pub title: SharedString,
    pub retained: u64,
    pub percent: f64,
    /// The GC root's kinds, then the path from it (the root first, the suspect last).
    pub root_kinds: SharedString,
    pub path: Vec<LeakObject>,
    /// Whether the path was found (it can stop at the search limit).
    pub path_note: Option<SharedString>,
    /// From the suspect down to the accumulation point.
    pub chain: Vec<LeakObject>,
    pub linked_run: Option<SharedString>,
    pub holds: Vec<HeldClass>,
    /// What `holds` leaves out: classes, objects, bytes.
    pub rest: (u64, u64, u64),
}

/// The leak report: its verdict, its suspects, and its text (the "copy as text" and the text
/// view). Bounded by the report: a few suspects, each with a path, a chain and the classes its
/// accumulation point holds as the engine lists them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LeakModel {
    pub verdict: SharedString,
    pub suspects: Vec<LeakSuspect>,
    /// The report as text (what "copy" copies), and its lines (the text view's rows).
    pub text: SharedString,
    pub lines: Vec<SharedString>,
}

/// Builds the leak report (seconds of work on a large dump: run it in the background).
/// Paths to GC roots leave out what MAT's leak report leaves out, as `verne report` does
/// ([`Excludes::leak_suspects`]).
pub(crate) fn leak_report(heap: &Heap) -> Result<LeakModel, String> {
    let names = heap.session.thread_names().map_err(|e| e.to_string())?;
    let r = heap.with(|q| -> Result<LeakModel, String> {
        let h = q.heap().map_err(|e| e.to_string())?;
        let filter = Excludes::leak_suspects(q.objects);
        let report =
            verne_engine::analyze_with(h, Some(q.stacks), names, &filter, &Options::default());
        if let Some(e) = filter.take_error() {
            return Err(e.to_string());
        }
        let text = verne_engine::TextReport::new(&report).to_string();
        let obj = |o: &verne_engine::ObjectRef<'_>| {
            let (label, kind) = labelled(q, o.id, 60);
            LeakObject {
                id: o.id,
                label: label.into(),
                kind,
                retained: o.retained_bytes,
            }
        };
        let suspects = report
            .suspects
            .iter()
            .map(|s| {
                let title = match (s.kind, &s.object, &s.group) {
                    (verne_engine::SuspectKind::ClassGroup, _, Some(g)) => {
                        format!("{} instances of {}", group_digits(g.instances), g.class)
                    }
                    (verne_engine::SuspectKind::Thread, Some(o), _) => format!(
                        "Thread {} ({})",
                        s.thread_name.unwrap_or("without a name"),
                        obj(o).label
                    ),
                    (_, Some(o), _) => obj(o).label.to_string(),
                    _ => "A suspect".to_owned(),
                };
                let k = &s.kept_alive_by;
                let path_note = match k.status {
                    verne_engine::PathStatus::Found => None,
                    verne_engine::PathStatus::SearchLimit => {
                        Some("The search for a path stopped at its limit.".into())
                    }
                    verne_engine::PathStatus::NotFound => {
                        Some("No path from a GC root was found.".into())
                    }
                };
                let a = &s.accumulation;
                LeakSuspect {
                    title: title.into(),
                    retained: s.retained_bytes,
                    percent: s.retained_percent,
                    root_kinds: k.root_kinds.join(", ").into(),
                    path: k.path.iter().map(obj).collect(),
                    path_note,
                    chain: a.chain.iter().map(|c| obj(&c.object)).collect(),
                    linked_run: a.linked_run.as_ref().map(|l| {
                        format!(
                            "A linked list of {} {} objects",
                            group_digits(l.objects),
                            l.class
                        )
                        .into()
                    }),
                    holds: a
                        .holds
                        .iter()
                        .map(|c| HeldClass {
                            class: c.class_id,
                            name: c.class.to_owned().into(),
                            objects: c.objects,
                            shallow: c.shallow_bytes,
                            percent: c.percent,
                        })
                        .collect(),
                    rest: (
                        a.holds_rest.classes,
                        a.holds_rest.objects,
                        a.holds_rest.shallow_bytes,
                    ),
                }
            })
            .collect();
        Ok(LeakModel {
            verdict: verne_engine::Verdict(&report).to_string().into(),
            suspects,
            lines: text
                .lines()
                .map(|l| SharedString::from(l.to_owned()))
                .collect(),
            text: text.into(),
        })
    });
    r.map_err(|e| e.to_string())?
}

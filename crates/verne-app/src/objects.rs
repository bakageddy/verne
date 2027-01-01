//! Data sources for the views of single objects: the reference trees, the path to GC roots,
//! the instances of a class, the threads, and the leak report's lines. Each reads the index
//! through [`verne_engine::HeapView`] (via [`Heap::heap_view`]) and formats only the rows asked
//! for; what each one holds is said on its type.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::SharedString;
use verne_engine::{
    InstanceOrder, KeptAlive, Options, PathStatus, Report, ThreadNames, dominator_chain,
    instances_of, kept_alive_by, root_kinds, sort_instances,
};
use verne_index::verne_graph::NONE;

use crate::adapter::Heap;
use crate::format::{group_digits, percent};
use crate::ui::paged::RowSource;
use crate::ui::tree_table::TreeSource;
use crate::ui::vtable::{ColumnSpec, Row, TableModel, Target, VTable};

/// `class <name> @ 0x...` or `<class> @ 0x...`: how every view names an object.
pub(crate) fn object_name(heap: &Heap, id: u32) -> String {
    let (prefix, class) = heap.object_label(id);
    format!("{prefix}{class} @ {:#x}", heap.address(id))
}

/// The object `id` as a row target.
pub(crate) fn target_of(heap: &Heap, id: u32) -> Target {
    Target {
        object: id,
        class: heap.heap_view().and_then(|v| v.class_of(id)),
    }
}

/// The size columns every object list shares.
fn size_columns() -> [ColumnSpec; 3] {
    [
        ColumnSpec::number("Shallow bytes", 130.),
        ColumnSpec::number("Retained bytes", 150.),
        ColumnSpec::number("% of reachable", 120.),
    ]
}

fn size_cells(heap: &Heap, id: u32) -> [SharedString; 3] {
    let retained = heap.retained(id);
    [
        group_digits(heap.shallow(id)).into(),
        group_digits(retained).into(),
        percent(retained, heap.reachable_bytes()).into(),
    ]
}

// ---- references ----

/// Which references a tree follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Dir {
    /// The objects an object refers to (its first reference is its class).
    Outgoing,
    /// The objects that refer to it (reachable referrers only).
    Incoming,
}

/// A row of a reference tree: object `id`, reached as reference number `slot` of `from`
/// (`from` is [`NONE`] for the tree's root).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RefNode {
    pub id: u32,
    pub from: u32,
    pub slot: u32,
}

/// The references of one object, read in place from the index by position: nothing is copied,
/// so an array with millions of elements costs what the rows on screen cost.
pub(crate) struct RefList {
    heap: Arc<Heap>,
    of: u32,
    dir: Dir,
    len: u32,
}

fn refs_of(heap: &Heap, id: u32, dir: Dir) -> &[u32] {
    let Some(v) = heap.heap_view() else {
        return &[];
    };
    let csr = match dir {
        Dir::Outgoing => v.outbound,
        Dir::Incoming => v.inbound,
    };
    if id as usize >= csr.num_nodes() {
        return &[];
    }
    csr.targets_of(id)
}

impl crate::lazy_tree::ChildList<RefNode> for RefList {
    fn count(&self) -> u64 {
        u64::from(self.len)
    }

    fn at(&self, i: u32) -> Option<RefNode> {
        let id = *refs_of(&self.heap, self.of, self.dir).get(i as usize)?;
        Some(RefNode {
            id,
            from: self.of,
            slot: i,
        })
    }

    fn stored(&self) -> u64 {
        0
    }
}

/// The outgoing or incoming references of `subject`, as a tree: expanding a row follows that
/// object's own references in the same direction.
pub(crate) struct RefTree {
    pub heap: Arc<Heap>,
    pub subject: u32,
    pub dir: Dir,
}

impl RefTree {
    fn degree(&self, id: u32) -> u32 {
        u32::try_from(refs_of(&self.heap, id, self.dir).len()).unwrap_or(u32::MAX)
    }
}

impl TreeSource for RefTree {
    type Node = RefNode;
    type Kids = RefList;

    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        let first = match self.dir {
            Dir::Outgoing => "Refers to",
            Dir::Incoming => "Referred to by",
        };
        vec![
            ColumnSpec::text(first, 520.),
            ColumnSpec::mono("Reference", 110.),
            s,
            r,
            p,
        ]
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

    fn cost(&self, _node: RefNode) -> u64 {
        1
    }

    fn children(&self, node: RefNode) -> RefList {
        RefList {
            heap: self.heap.clone(),
            of: node.id,
            dir: self.dir,
            len: self.degree(node.id),
        }
    }

    fn cells(&self, node: RefNode, _parent: RefNode) -> Row {
        let h = &self.heap;
        let edge = match (self.dir, node.slot) {
            (Dir::Outgoing, 0) => "class".to_owned(),
            (Dir::Outgoing, s) => format!("ref {s}"),
            (Dir::Incoming, s) => format!("referrer {}", s + 1),
        };
        let [a, b, c] = size_cells(h, node.id);
        let cells: [SharedString; 5] = [object_name(h, node.id).into(), edge.into(), a, b, c];
        Row::from(cells)
    }

    fn target(&self, node: RefNode) -> Option<Target> {
        Some(target_of(&self.heap, node.id))
    }
}

// ---- path to GC roots ----

/// What the path search asks for. Room for what the engine will add: several merged paths,
/// and leaving out weak and soft references.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathQuery {
    pub object: u32,
    /// Objects the search may visit.
    pub limit: usize,
}

impl PathQuery {
    pub(crate) fn new(object: u32) -> Self {
        Self {
            object,
            limit: Options::default().path_search_limit,
        }
    }
}

/// A shortest path from a GC root to an object: the ids (root first), the root's kinds and,
/// when a thread holds the path, the frame. Holds one id per object on the path.
pub(crate) struct GcPath {
    heap: Arc<Heap>,
    pub query: PathQuery,
    pub status: PathStatus,
    pub ids: Vec<u32>,
    /// The GC root kinds of the first object.
    pub root_kinds: String,
    /// How the thread at the start holds the second object (`thread "name", frame ...`).
    pub held: Option<String>,
}

impl GcPath {
    /// Runs the search (on the background executor: it may visit `query.limit` objects).
    pub(crate) fn find(heap: Arc<Heap>, names: &ThreadNames, query: PathQuery) -> Self {
        let (status, ids, root_kinds, held) = match heap.heap_view() {
            Some(v) => {
                let opts = Options {
                    path_search_limit: query.limit,
                    ..Options::default()
                };
                let k: KeptAlive<'_> =
                    kept_alive_by(&v, Some(heap.stacks()), names, query.object, &opts);
                let ids: Vec<u32> = k.path.iter().map(|o| o.id).collect();
                let held = k.thread.map(|t| {
                    let name = t.name.map_or_else(String::new, |n| format!(" \"{n}\""));
                    let frame = t
                        .frame
                        .map_or_else(String::new, |f| format!(", frame {}", f.frame_display()));
                    let kind = t.root_kind.map_or_else(String::new, |k| format!(" ({k})"));
                    format!("held by thread{name}{frame}{kind}")
                });
                (k.status, ids, k.root_kinds.join(", "), held)
            }
            None => (PathStatus::NotFound, Vec::new(), String::new(), None),
        };
        Self {
            heap,
            query,
            status,
            ids,
            root_kinds,
            held,
        }
    }

    pub(crate) fn status_text(&self) -> String {
        match self.status {
            PathStatus::Found => format!(
                "Shortest path from a GC root: {} objects, root first",
                self.ids.len()
            ),
            PathStatus::SearchLimit => format!(
                "No path found within {} objects visited",
                group_digits(self.query.limit as u64)
            ),
            PathStatus::NotFound => "No path from a GC root (unreachable object)".into(),
        }
    }
}

/// [`verne_engine::Frame`] as the text report writes it.
trait FrameDisplay {
    fn frame_display(&self) -> String;
}

impl FrameDisplay for verne_engine::Frame<'_> {
    fn frame_display(&self) -> String {
        self.to_string()
    }
}

impl RowSource for GcPath {
    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![
            ColumnSpec::text("Object", 520.),
            ColumnSpec::text("GC root", 300.),
            s,
            r,
            p,
        ]
    }

    fn row_count(&self) -> u64 {
        self.ids.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        rows.filter_map(|r| {
            let i = usize::try_from(r).ok()?;
            let id = *self.ids.get(i)?;
            let how: SharedString = match i {
                0 => self.root_kinds.clone().into(),
                1 => self.held.clone().unwrap_or_default().into(),
                _ => SharedString::default(),
            };
            let name = format!("{}{}", "  ".repeat(i.min(40)), object_name(&self.heap, id));
            let [a, b, c] = size_cells(&self.heap, id);
            let cells: [SharedString; 5] = [name.into(), how, a, b, c];
            Some(Row::from(cells))
        })
        .collect()
    }

    fn row_key(&self, row: u64) -> Option<u32> {
        u32::try_from(row).ok()
    }

    fn row_of_key(&self, key: u32) -> Option<u64> {
        (u64::from(key) < self.row_count()).then_some(u64::from(key))
    }

    fn target(&self, row: u64) -> Option<Target> {
        let id = *self.ids.get(usize::try_from(row).ok()?)?;
        Some(target_of(&self.heap, id))
    }
}

/// The GC root kinds of `id`, joined (empty when it is not a root).
pub(crate) fn root_kinds_of(heap: &Heap, id: u32) -> String {
    heap.heap_view()
        .map_or_else(String::new, |v| root_kinds(v.roots, id).join(", "))
}

/// The dominators from the top of the tree down to `id` (see [`dominator_chain`]).
pub(crate) fn dominators_of(heap: &Heap, id: u32) -> Option<Vec<u32>> {
    dominator_chain(&heap.heap_view()?, id)
}

// ---- instances ----

/// Instance list columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstCol {
    Object,
    Shallow,
    Retained,
}

impl InstCol {
    pub(crate) fn from_index(col: usize) -> Self {
        match col {
            0 => Self::Object,
            1 => Self::Shallow,
            _ => Self::Retained,
        }
    }
}

/// The objects of one class in display order: one `u32` per instance, the one allocation the
/// view needs (its sort order). Built on the background executor.
pub(crate) struct Instances {
    heap: Arc<Heap>,
    pub class: u32,
    pub ids: Vec<u32>,
    pub sort: (InstCol, bool),
    /// Seconds the scan and the sort took.
    pub seconds: f64,
}

impl Instances {
    /// Scans the heap for `class`'s objects, largest retained size first.
    pub(crate) fn build(heap: Arc<Heap>, class: u32) -> Self {
        let t = std::time::Instant::now();
        let ids = match heap.index_view() {
            Some(v) => {
                let mut ids = instances_of(&v, class, false);
                sort_instances(&v, &mut ids, InstanceOrder::Retained, true);
                ids
            }
            None => Vec::new(),
        };
        Self {
            heap,
            class,
            ids,
            sort: (InstCol::Retained, true),
            seconds: t.elapsed().as_secs_f64(),
        }
    }

    /// The same instances in another order: a copy of the ids, sorted (the current list stays
    /// on screen, and its pages in flight, until the new one replaces it). No rescan.
    pub(crate) fn sorted(&self, col: InstCol, descending: bool) -> Self {
        let h = &self.heap;
        let t = std::time::Instant::now();
        let mut ids = self.ids.clone();
        match col {
            // Ids are in file order.
            InstCol::Object => ids.sort_unstable(),
            InstCol::Shallow => ids.sort_by_key(|&id| (h.shallow(id), id)),
            InstCol::Retained => ids.sort_by_key(|&id| (h.retained(id), id)),
        }
        if descending {
            ids.reverse();
        }
        Self {
            heap: self.heap.clone(),
            class: self.class,
            ids,
            sort: (col, descending),
            seconds: t.elapsed().as_secs_f64(),
        }
    }

    pub(crate) fn class_name(&self) -> &str {
        self.heap.class_name(self.class)
    }
}

impl RowSource for Instances {
    fn columns(&self) -> Vec<ColumnSpec> {
        let [s, r, p] = size_columns();
        vec![ColumnSpec::text("Object", 560.), s, r, p]
    }

    fn row_count(&self) -> u64 {
        self.ids.len() as u64
    }

    fn fetch(&self, rows: Range<u64>) -> Vec<Row> {
        rows.filter_map(|r| self.ids.get(usize::try_from(r).ok()?).copied())
            .map(|id| {
                let [a, b, c] = size_cells(&self.heap, id);
                let cells: [SharedString; 4] = [object_name(&self.heap, id).into(), a, b, c];
                Row::from(cells)
            })
            .collect()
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
    pub frames: Vec<FrameRow>,
}

/// The report's `threads` section, taken out of the report (which borrows the index): ids,
/// and one string per thread name and per frame. Largest retained size first.
#[derive(Debug, Default)]
pub(crate) struct Threads {
    pub rows: Vec<ThreadRow>,
}

impl Threads {
    /// Takes the threads out of `report` (built with every thread detailed).
    pub(crate) fn from_report(report: &Report<'_>) -> Self {
        let rows = report
            .threads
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
                        label: "(held outside the Java frames: JNI, native stack, monitors)".into(),
                        held: t.other_locals.iter().map(held).collect(),
                    });
                }
                ThreadRow {
                    id: t.object.id,
                    name: t.name.unwrap_or("(unnamed)").to_owned().into(),
                    frames,
                }
            })
            .collect();
        Self { rows }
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
}

impl ThreadTree {
    fn thread(&self, t: u32) -> Option<&ThreadRow> {
        self.threads.rows.get(t as usize)
    }

    fn frame(&self, t: u32, f: u32) -> Option<&FrameRow> {
        self.thread(t)?.frames.get(f as usize)
    }

    fn held(&self, t: u32, f: u32, k: u32) -> Option<Held> {
        self.frame(t, f)?.held.get(k as usize).copied()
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
            ColumnSpec::text("Thread / frame / object held", 560.),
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
            ThreadNode::Root => (0..count_u32(self.threads.rows.len()))
                .map(ThreadNode::Thread)
                .collect(),
            ThreadNode::Thread(t) => (0..count_u32(self.thread(t).map_or(0, |x| x.frames.len())))
                .map(|f| ThreadNode::Frame(t, f))
                .collect(),
            ThreadNode::Frame(t, f) => (0..count_u32(self.frame(t, f).map_or(0, |x| x.held.len())))
                .map(|k| ThreadNode::Held(t, f, k))
                .collect(),
            ThreadNode::Held(..) => Vec::new(),
        }
    }

    fn cells(&self, node: ThreadNode, _parent: ThreadNode) -> Row {
        let heap = &self.heap;
        let empty = SharedString::default;
        let cells: [SharedString; 5] = match node {
            ThreadNode::Root => [empty(), empty(), empty(), empty(), empty()],
            ThreadNode::Thread(t) => {
                let Some(row) = self.thread(t) else {
                    return Row::from([empty(), empty(), empty(), empty(), empty()]);
                };
                let [shallow, retained, share] = size_cells(heap, row.id);
                let class = heap.object_label(row.id).1.to_owned();
                [row.name.clone(), class.into(), shallow, retained, share]
            }
            ThreadNode::Frame(t, f) => {
                let Some(fr) = self.frame(t, f) else {
                    return Row::from([empty(), empty(), empty(), empty(), empty()]);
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
                    return Row::from([empty(), empty(), empty(), empty(), empty()]);
                };
                let [shallow, retained, share] = size_cells(heap, held.id);
                let how = if held.retained_by_thread {
                    format!("{} (retained by the thread)", held.root_kind)
                } else {
                    held.root_kind.to_owned()
                };
                [
                    object_name(heap, held.id).into(),
                    how.into(),
                    shallow,
                    retained,
                    share,
                ]
            }
        };
        Row::from(cells)
    }

    fn target(&self, node: ThreadNode) -> Option<Target> {
        let id = match node {
            ThreadNode::Thread(t) => self.thread(t)?.id,
            ThreadNode::Held(t, f, k) => self.held(t, f, k)?.id,
            ThreadNode::Root | ThreadNode::Frame(..) => return None,
        };
        Some(target_of(&self.heap, id))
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
        vec![ColumnSpec::mono("Leak report", 1600.)]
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

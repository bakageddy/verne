//! The one module that reads [`verne_index::HeapIndex`]. Views see [`Heap`], whose methods are
//! the questions the app asks (names, sizes, a node's children), so the index can change shape
//! without touching the views.
//!
//! Everything is read in place through `&self`: nothing here copies an index array. The
//! dominator tree is read through [`verne_engine::HeapView`], the borrowed view the on-disk
//! index will also hand out; the per-class pass is a free function on slices, tested on a small
//! tree.

use std::path::PathBuf;

use rayon::prelude::*;
use verne_engine::{
    DumpReader, HeapView, MatExcludes, Objects, Options, Report, Stacks, TextReport, ThreadNames,
    analyze, analyze_with, thread_objects,
};
use verne_index::verne_graph::VIRTUAL_ROOT;
use verne_index::{FrontOptions, HeapIndex, IndexOptions, Scan, build_index, scan};
use verne_store::DumpSource;

/// A node of the dominator tree: an object id, or [`DOM_ROOT`].
pub(crate) type DomNode = u32;
/// The virtual root (never shown): its children are the objects dominated only by it.
pub(crate) const DOM_ROOT: DomNode = VIRTUAL_ROOT;

/// Facts about the indexing run, for the overview.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunInfo {
    pub path: PathBuf,
    pub file_bytes: u64,
    pub scan_seconds: f64,
    pub peak_rss: Option<u64>,
    pub rss_before: Option<u64>,
}

/// An indexed dump. The source and the scan stay open for what reads the dump again (thread
/// names for the leak report).
pub(crate) struct Heap {
    index: HeapIndex,
    scan: Scan,
    src: Box<dyn DumpSource>,
    pub run: RunInfo,
}

impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heap")
            .field("objects", &self.index.objects)
            .finish_non_exhaustive()
    }
}

/// Stage names as they start, from the indexing thread.
pub(crate) type Observer<'a> = dyn FnMut(&'static str) + Send + 'a;

/// Scans and indexes `src`. `observe` gets `"scan"` and then every stage of
/// [`verne_index::build_index`] as it starts, and `"done"`.
pub(crate) fn index_dump(
    src: Box<dyn DumpSource>,
    mut run: RunInfo,
    observe: &mut Observer<'_>,
) -> anyhow::Result<Heap> {
    run.rss_before = crate::metrics::rss_bytes();
    run.file_bytes = src.len();
    observe("scan");
    let t = std::time::Instant::now();
    let s = scan(&*src)?;
    run.scan_seconds = t.elapsed().as_secs_f64();
    let opts = IndexOptions {
        front: FrontOptions::default(),
        ..IndexOptions::default()
    };
    let index = build_index(&*src, &s, &opts, observe)?;
    run.peak_rss = crate::metrics::peak_rss_bytes();
    // Fails only when the index's arrays disagree in length; better now than in a view.
    HeapView::from_index(&index)?;
    Ok(Heap {
        index,
        scan: s,
        src,
        run,
    })
}

/// Counts for the overview.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub objects: u64,
    pub classes: u64,
    pub outbound_edges: u64,
    pub inbound_edges: u64,
    pub gc_roots: u64,
    pub reachable_objects: u64,
    pub reachable_bytes: u64,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    pub threads: u64,
}

impl Heap {
    pub(crate) fn counts(&self) -> Counts {
        let i = &self.index;
        Counts {
            objects: u64::from(i.objects),
            classes: i.classes.len() as u64,
            outbound_edges: i.outbound.edge_count(),
            inbound_edges: i.inbound.edge_count(),
            gc_roots: i.roots.entries.len() as u64,
            reachable_objects: u64::from(i.reachable),
            reachable_bytes: i.reachable_bytes,
            unreachable_objects: i.unreachable_objects,
            unreachable_bytes: i.unreachable_bytes,
            threads: i.threads as u64,
        }
    }

    /// `(stage, seconds)` in pipeline order, the scan first.
    pub(crate) fn stage_times(&self) -> impl Iterator<Item = (&'static str, f64)> + '_ {
        std::iter::once(("scan", self.run.scan_seconds))
            .chain(self.index.times.iter().map(|t| (t.stage, t.seconds)))
    }

    /// Bytes of the index's large arrays (an estimate from their lengths).
    pub(crate) fn index_bytes_estimate(&self) -> u64 {
        let n = u64::from(self.index.objects);
        let r = u64::from(self.index.reachable);
        let edges = self.index.outbound.edge_count() + self.index.inbound.edge_count();
        // shallow, idom, subtree, dom_pos (4 B), retained (8 B), two offset arrays (~4 B each),
        // dom_order (4 B per reachable object), targets (4 B per edge).
        n * (4 * 4 + 8 + 8) + r * 4 + edges * 4
    }

    pub(crate) fn reachable_bytes(&self) -> u64 {
        self.index.reachable_bytes
    }

    /// All bytes of all objects, unreachable ones included.
    pub(crate) fn total_bytes(&self) -> u64 {
        self.index.reachable_bytes + self.index.unreachable_bytes
    }

    /// The engine's view of the index (checked when the heap was built).
    fn view(&self) -> Option<HeapView<'_>> {
        HeapView::from_index(&self.index).ok()
    }

    /// The leak report as text (seconds of work on a large dump: run it in the background).
    // Superseded by `with_report`; kept while the staged-index branch reshapes this file, so
    // this branch's edits here stay additive. Remove after both are merged.
    #[allow(dead_code)]
    pub(crate) fn leak_report(&self) -> anyhow::Result<String> {
        let view = HeapView::from_index(&self.index)?;
        let threads = thread_objects(&view);
        let mut buf = Vec::new();
        let names = ThreadNames::resolve(&threads, |id| match self.index.address_of(id) {
            Some(a) => self.index.thread_name(&*self.src, &self.scan, a, &mut buf),
            None => Ok(None),
        })?;
        let report = analyze(
            &view,
            Some(Stacks::from_scan(&self.scan)),
            &names,
            &Options::default(),
        );
        Ok(TextReport::new(&report).to_string())
    }

    /// The engine's borrowed view of the index, for the views that read references, the
    /// dominator tree and sizes directly.
    pub(crate) fn heap_view(&self) -> Option<HeapView<'_>> {
        self.view()
    }

    /// The index's own borrowed view.
    pub(crate) fn index_view(&self) -> Option<verne_index::HeapView<'_>> {
        self.index.view(&self.scan.strings).ok()
    }

    /// The dump's stack metadata (frames, traces), borrowed.
    pub(crate) fn stacks(&self) -> Stacks<'_> {
        Stacks::from_scan(&self.scan)
    }

    /// Builds the leak report with `opts` (paths to GC roots as `verne report` finds them) and
    /// hands it to `f` with the view and the thread
    /// names it used (seconds of work on a large dump: run it in the background). The report
    /// borrows the index, so `f` takes out what outlives it.
    pub(crate) fn with_report<R>(
        &self,
        opts: &Options,
        f: impl FnOnce(&mut Report<'_>, &HeapView<'_>, &ThreadNames) -> R,
    ) -> anyhow::Result<R> {
        let view = HeapView::from_index(&self.index)?;
        let threads = thread_objects(&view);
        let mut buf = Vec::new();
        let names = ThreadNames::resolve(&threads, |id| match self.index.address_of(id) {
            Some(a) => self.index.thread_name(&*self.src, &self.scan, a, &mut buf),
            None => Ok(None),
        })?;
        // Paths to GC roots leave out weak, soft and phantom referents as Eclipse MAT does
        // (and `verne report`), which needs the objects' fields from the dump.
        let index_view = self.index.view(&self.scan.strings)?;
        let reader = DumpReader::new(&index_view, &*self.src);
        let filter = MatExcludes::new(Objects::new(&index_view, &reader));
        let stacks = Some(Stacks::from_scan(&self.scan));
        let mut report = analyze_with(&view, stacks, &names, &filter, opts);
        if let Some(e) = filter.take_error() {
            return Err(e.into());
        }
        Ok(f(&mut report, &view, &names))
    }

    // ---- classes ----

    pub(crate) fn class_count(&self) -> u32 {
        u32::try_from(self.index.classes.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn class_name(&self, class: u32) -> &str {
        self.index
            .classes
            .get(class)
            .map_or("?", |c| c.name.as_str())
    }

    /// Objects of `class`, unreachable ones included.
    pub(crate) fn instances(&self, class: u32) -> u64 {
        self.index.histogram.instances(class)
    }

    pub(crate) fn shallow_bytes(&self, class: u32) -> u64 {
        self.index.histogram.shallow_bytes(class)
    }

    // ---- objects ----

    /// `(prefix, class name)`: a class object is shown as `class <name>`.
    pub(crate) fn object_label(&self, id: u32) -> (&'static str, &str) {
        if id < self.index.address_index.class_count() {
            ("class ", self.class_name(id))
        } else {
            (
                "",
                self.index.class_of(id).map_or("?", |c| self.class_name(c)),
            )
        }
    }

    pub(crate) fn address(&self, id: u32) -> u64 {
        self.index.address_of(id).unwrap_or(0)
    }

    pub(crate) fn shallow(&self, id: u32) -> u64 {
        self.index.shallow_of(id).unwrap_or(0)
    }

    /// Retained bytes; the virtual root retains everything reachable.
    pub(crate) fn retained(&self, node: DomNode) -> u64 {
        if node == DOM_ROOT {
            return self.index.reachable_bytes;
        }
        self.index.retained.get(node as usize).copied().unwrap_or(0)
    }

    /// Objects retained, the node included.
    fn subtree(&self, node: DomNode) -> u64 {
        if node == DOM_ROOT {
            return u64::from(self.index.reachable);
        }
        self.index
            .subtree
            .get(node as usize)
            .map_or(0, |&s| u64::from(s))
    }

    pub(crate) fn dom_expandable(&self, node: DomNode) -> bool {
        self.subtree(node) > 1
    }

    /// Upper bound of the steps of [`Heap::dom_children`].
    pub(crate) fn dom_children_cost(&self, node: DomNode) -> u64 {
        self.subtree(node).saturating_sub(1)
    }

    /// The objects `node` immediately dominates, largest retained size first (the dominator
    /// order already sorts siblings that way). One step per child.
    pub(crate) fn dom_children(&self, node: DomNode) -> Vec<u32> {
        match self.view() {
            Some(v) if node == DOM_ROOT => v.top_level().collect(),
            Some(v) => v.children(node).collect(),
            None => Vec::new(),
        }
    }

    /// Per class, the retained bytes of its objects that no other object of the same class
    /// dominates: a lower bound of the class's retained size, MAT's "minimum retained size
    /// (quick approximation)". One parallel pass over the dominator order.
    pub(crate) fn min_retained_by_class(&self) -> Vec<u64> {
        let Some(v) = self.view() else {
            return Vec::new();
        };
        let top: Vec<u32> = v.top_level().collect();
        min_retained_by_class(
            &top,
            v.dom_pos,
            v.dom_order,
            v.subtree,
            v.retained,
            |id| v.class_of(id),
            self.index.classes.len(),
        )
    }
}

/// See [`Heap::min_retained_by_class`]. `top` are the roots of the dominator forest; their
/// subtrees are walked in parallel, each with a stack of the classes on the path from its root.
pub(crate) fn min_retained_by_class(
    top: &[u32],
    dom_pos: &[u32],
    order: &[u32],
    subtree: &[u32],
    retained: &[u64],
    class_of: impl Fn(u32) -> Option<u32> + Sync,
    classes: usize,
) -> Vec<u64> {
    let chunk = (top.len() / (rayon::current_num_threads() * 8)).max(64);
    top.par_chunks(chunk)
        .map(|roots| {
            let mut sums = vec![0u64; classes];
            let mut open = vec![0u32; classes]; // objects of the class on the current path
            let mut stack: Vec<(usize, usize)> = Vec::new(); // (end position, class)
            for &root in roots {
                let Some(&start) = dom_pos.get(root as usize) else {
                    continue;
                };
                let start = start as usize;
                let end = start + subtree.get(root as usize).copied().unwrap_or(1) as usize;
                let span = order.get(start..end).unwrap_or_default();
                for (p, &id) in (start..).zip(span) {
                    while let Some(&(e, c)) = stack.last() {
                        if e > p {
                            break;
                        }
                        open[c] -= 1;
                        stack.pop();
                    }
                    let Some(c) = class_of(id).map(|c| c as usize).filter(|&c| c < classes) else {
                        continue;
                    };
                    if open[c] == 0 {
                        sums[c] += retained.get(id as usize).copied().unwrap_or(0);
                    }
                    let s = subtree.get(id as usize).copied().unwrap_or(1) as usize;
                    if s > 1 {
                        open[c] += 1;
                        stack.push((p + s, c));
                    }
                }
                for (_, c) in stack.drain(..) {
                    open[c] -= 1;
                }
            }
            sums
        })
        .reduce(
            || vec![0u64; classes],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b) {
                    *x += y;
                }
                a
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Dominator forest (ids), children by retained size:
    //   0 (class A, retained 100) -> 1 (class B, 60) -> 2 (class A, 20)
    //                             -> 3 (class B, 10)
    //   4 (class A, 5)
    // Preorder: 0 1 2 3 4.
    const ORDER: [u32; 5] = [0, 1, 2, 3, 4];
    const SUBTREE: [u32; 5] = [4, 2, 1, 1, 1];
    const POS: [u32; 5] = [0, 1, 2, 3, 4];
    const RETAINED: [u64; 5] = [100, 60, 20, 10, 5];
    const CLASS: [u32; 5] = [0, 1, 0, 1, 0];

    #[test]
    fn min_retained_counts_only_outermost_objects_of_a_class() {
        let sums = min_retained_by_class(
            &[0, 4],
            &POS,
            &ORDER,
            &SUBTREE,
            &RETAINED,
            |id| CLASS.get(id as usize).copied(),
            2,
        );
        // A: 0 (100) and 4 (5); 2 is inside 0. B: 1 (60) and 3 (10), siblings.
        assert_eq!(sums, vec![105, 70]);
    }
}

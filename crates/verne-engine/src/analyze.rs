//! The leak report: suspects, their accumulation points and paths to GC roots, threads, and the
//! top consumers.
//!
//! Cost: one sequential pass over the dominator-tree order (the class totals and the breakdowns
//! of the single-object suspects' accumulation points), one pass over each group suspect's
//! retained set, and work proportional to the number of top-level objects, threads, tree depth
//! along the accumulation chains, and the objects a path search visits. Extra memory: a few
//! arrays per class and a stack as deep as the dominator tree; nothing per object.

use verne_graph::NONE;
use verne_hprof::GcRootKind;

use crate::paths::{AllReferences, PathFilter, RootSet, shortest};
use crate::report::{
    Accumulation, ChainLink, ClassRetained, ClassShare, Frame, FrameLocals, Group, JvmName,
    KeptAlive, LinkedRun, Local, ObjectKind, ObjectRef, Options, PathStatus, Report, Rest,
    RootCount, Summary, Suspect, SuspectKind, Text, Thread, ThreadHold, ThreadNames,
};
use crate::totals::{breakdowns, class_totals, group_totals};
use crate::view::{HeapView, Stacks};

/// Classes considered for group suspects (the largest by their outside totals).
const MAX_GROUP_CANDIDATES: usize = 64;
/// Most rounds of accepting group candidates.
const GROUP_ROUNDS: usize = 4;

/// Thread objects (distinct `ROOT_THREAD_OBJECT` roots), ascending ids.
pub fn thread_objects(view: &HeapView<'_>) -> Vec<u32> {
    let mut t: Vec<u32> = view
        .roots
        .iter()
        .filter(|r| r.kind == GcRootKind::ThreadObject)
        .map(|r| r.object)
        .collect();
    t.sort_unstable();
    t.dedup();
    t
}

/// `ceil(bytes * percent / 100)`, the smallest retained size that is a suspect.
pub fn threshold_bytes(reachable_bytes: u64, percent: f64) -> u64 {
    let p = percent.clamp(0.0, 100.0);
    // Exact for heaps below 2^53 bytes; `as` saturates.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let t = (reachable_bytes as f64 * p / 100.0).ceil() as u64;
    t.min(reachable_bytes)
}

#[allow(clippy::cast_precision_loss)]
pub(crate) fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * part as f64 / whole as f64
    }
}

#[allow(clippy::cast_precision_loss)]
fn at_least(part: u64, ratio: f64, whole: u64) -> bool {
    part as f64 >= ratio * whole as f64
}

/// Shared lookups for one analysis.
pub(crate) struct Ctx<'v, 'a> {
    pub(crate) view: &'v HeapView<'a>,
    /// Thread objects, ascending.
    pub(crate) threads: &'v [u32],
    /// GC root objects.
    roots: RootSet,
    stacks: Option<StackIndex<'a>>,
    names: Option<&'a ThreadNames>,
    /// Which references a path to a GC root may use.
    filter: &'v dyn PathFilter,
}

impl<'v, 'a> Ctx<'v, 'a> {
    pub(crate) fn new(
        view: &'v HeapView<'a>,
        threads: &'v [u32],
        stacks: Option<Stacks<'a>>,
        names: Option<&'a ThreadNames>,
        filter: &'v dyn PathFilter,
    ) -> Self {
        Self {
            view,
            threads,
            roots: RootSet::new(view.roots),
            stacks: stacks.map(StackIndex::new),
            names,
            filter,
        }
    }

    fn class_name(&self, class: u32) -> &'a str {
        let classes = self.view.classes;
        classes.name(class).unwrap_or("?")
    }

    fn is_thread(&self, id: u32) -> bool {
        self.threads.binary_search(&id).is_ok()
    }

    fn is_class_loader(&self, class: u32) -> bool {
        let classes = self.view.classes;
        let Some(loader) = classes.class_loader_class() else {
            return false;
        };
        let mut c = Some(class);
        for _ in 0..=classes.count() {
            match c {
                Some(x) if x == loader => return true,
                Some(x) => c = classes.superclass(x),
                None => return false,
            }
        }
        false
    }

    pub(crate) fn object(&self, id: u32) -> ObjectRef<'a> {
        let v = self.view;
        let class = v.class_of(id).unwrap_or(NONE);
        let (kind, describes) = if v.is_class(id) {
            (ObjectKind::Class, Some(self.class_name(id)))
        } else if self.is_thread(id) {
            (ObjectKind::Thread, None)
        } else if self.is_class_loader(class) {
            (ObjectKind::ClassLoader, None)
        } else if self.class_name(class).ends_with("[]") {
            (ObjectKind::Array, None)
        } else {
            (ObjectKind::Instance, None)
        };
        let retained = v.retained_of(id);
        ObjectRef {
            id,
            class: self.class_name(class),
            kind,
            describes,
            shallow_bytes: v.shallow_of(id),
            retained_bytes: retained,
            retained_objects: u64::from(v.subtree_of(id)),
            retained_percent: percent(retained, v.reachable_bytes),
        }
    }

    fn thread_name(&self, thread: u32) -> Option<&'a str> {
        let names: &'a ThreadNames = self.names?;
        names.get(thread)
    }

    /// The thread's trace (frame ids, innermost first), found by the thread's serial.
    fn trace_of(&self, thread: u32) -> Option<&'a [u64]> {
        let serial = self
            .view
            .roots
            .iter()
            .find(|r| r.kind == GcRootKind::ThreadObject && r.object == thread)?
            .thread_serial?;
        self.stacks.as_ref()?.trace(serial)
    }

    fn frame(&self, trace: &[u64], depth: u32) -> Option<Frame<'a>> {
        let id = *trace.get(depth as usize)?;
        self.stacks.as_ref()?.frame(id, depth)
    }
}

/// The frames of threads by their serial and the frame's depth, over the stack metadata alone
/// (no dominators needed).
pub(crate) struct SerialFrames<'a>(StackIndex<'a>);

impl<'a> SerialFrames<'a> {
    pub(crate) fn new(stacks: Stacks<'a>) -> Self {
        Self(StackIndex::new(stacks))
    }

    /// Frame `depth` (0 = innermost) of the trace of the thread with serial `thread_serial`.
    pub(crate) fn frame(&self, thread_serial: u32, depth: u32) -> Option<Frame<'a>> {
        let id = *self.0.trace(thread_serial)?.get(depth as usize)?;
        self.0.frame(id, depth)
    }
}

/// Stack metadata with lookups by id.
struct StackIndex<'a> {
    stacks: Stacks<'a>,
    /// Positions of `frames` in frame-id order, when the dump does not list them so.
    frame_order: Option<Vec<u32>>,
    /// Positions of `load_classes` in serial order, when the dump does not list them so.
    class_order: Option<Vec<u32>>,
}

impl<'a> StackIndex<'a> {
    fn new(stacks: Stacks<'a>) -> Self {
        // Copy (only for dumps whose records are out of order): a permutation of positions,
        // one u32 per frame or class record.
        let order = |len: usize, key: &dyn Fn(usize) -> u64| -> Option<Vec<u32>> {
            let sorted = (1..len).all(|i| key(i - 1) < key(i));
            if sorted {
                return None;
            }
            let mut p: Vec<u32> = (0..u32::try_from(len).unwrap_or(u32::MAX)).collect();
            p.sort_by_key(|&i| key(i as usize));
            Some(p)
        };
        let frames = stacks.frames;
        let classes = stacks.load_classes;
        Self {
            frame_order: order(frames.len(), &|i| frames.get(i).map_or(0, |f| f.frame_id)),
            class_order: order(classes.len(), &|i| {
                classes.get(i).map_or(0, |c| u64::from(c.class_serial))
            }),
            stacks,
        }
    }

    fn trace(&self, thread_serial: u32) -> Option<&'a [u64]> {
        let traces = self.stacks.traces;
        traces
            .iter()
            .find(|t| t.thread_serial == thread_serial)
            .map(|t| t.frame_ids)
    }

    fn frame(&self, frame_id: u64, depth: u32) -> Option<Frame<'a>> {
        let frames = self.stacks.frames;
        let f = match &self.frame_order {
            None => frames
                .binary_search_by_key(&frame_id, |f| f.frame_id)
                .ok()
                .and_then(|i| frames.get(i)),
            Some(order) => order
                .binary_search_by_key(&frame_id, |&i| {
                    frames.get(i as usize).map_or(0, |f| f.frame_id)
                })
                .ok()
                .and_then(|i| order.get(i))
                .and_then(|&i| frames.get(i as usize)),
        }?;
        let strings = self.stacks.strings;
        let classes = self.stacks.load_classes;
        let serial = f.class_serial;
        let class = match &self.class_order {
            None => classes
                .binary_search_by_key(&serial, |c| c.class_serial)
                .ok()
                .and_then(|i| classes.get(i)),
            Some(order) => order
                .binary_search_by_key(&serial, |&i| {
                    classes.get(i as usize).map_or(0, |c| c.class_serial)
                })
                .ok()
                .and_then(|i| order.get(i))
                .and_then(|&i| classes.get(i as usize)),
        };
        let class = class.and_then(|c| strings.get(c.name_id)).unwrap_or(b"?");
        Some(Frame {
            depth,
            class: JvmName(class),
            method: Text(strings.get(f.method_name_id).unwrap_or(b"?")),
            source: strings.get(f.source_file_id).map(Text),
            line: f.line,
        })
    }
}

fn holds<'a>(
    ctx: &Ctx<'_, 'a>,
    breakdown: &[(u64, u64)],
    total: u64,
    rows: usize,
) -> (Vec<ClassShare<'a>>, Rest) {
    let mut all: Vec<(u64, u64, u32)> = (0u32..)
        .zip(breakdown)
        .filter(|(_, e)| e.0 > 0)
        .map(|(c, &(n, b))| (b, n, c))
        .collect();
    all.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    let mut rest = Rest::default();
    let mut out = Vec::with_capacity(rows.min(all.len()));
    for (i, &(bytes, objects, class)) in all.iter().enumerate() {
        if i < rows {
            out.push(ClassShare {
                class: ctx.class_name(class),
                class_id: class,
                objects,
                shallow_bytes: bytes,
                percent: percent(bytes, total),
            });
        } else {
            rest.classes += 1;
            rest.objects += objects;
            rest.shallow_bytes += bytes;
        }
    }
    (out, rest)
}

/// Where the memory retained by `from` accumulates, without the class breakdown.
struct Descent {
    point: u32,
    depth: u64,
    run: Option<(u32, u64)>,
}

fn descend(view: &HeapView<'_>, from: u32, opts: &Options) -> Descent {
    let ratio = opts.accumulation_ratio;
    let mut cur = from;
    let mut depth = 0u64;
    // The current run of same-class hops: its head, the head's depth, its class, its hops.
    let mut run = (from, 0u64, view.class_of(from), 0u64);
    // A run that drains: the memory is spread along it, so its head is the point.
    let drains = |run: (u32, u64, Option<u32>, u64), end: u32| {
        run.3 >= opts.min_run && !at_least(view.retained_of(end), ratio, view.retained_of(run.0))
    };
    while let Some(child) = view.children(cur).next() {
        if !at_least(view.retained_of(child), ratio, view.retained_of(cur)) {
            break;
        }
        let class = view.class_of(child);
        if class == run.2 {
            run.3 += 1;
        } else {
            if drains(run, cur) {
                return Descent {
                    point: run.0,
                    depth: run.1,
                    run: Some((run.0, run_length(view, run.0))),
                };
            }
            run = (child, depth + 1, class, 0);
        }
        cur = child;
        depth += 1;
    }
    if drains(run, cur) {
        return Descent {
            point: run.0,
            depth: run.1,
            run: Some((run.0, run_length(view, run.0))),
        };
    }
    Descent {
        point: cur,
        depth,
        run: None,
    }
}

/// Objects of `head`'s class from `head` down through each one's largest child: the length of
/// the linked list it heads (the descent itself stops a few nodes before the tail, where each
/// node holds less than the ratio of its parent).
fn run_length(view: &HeapView<'_>, head: u32) -> u64 {
    let class = view.class_of(head);
    let mut n = 1u64;
    let mut cur = head;
    while let Some(child) = view.children(cur).next() {
        if view.class_of(child) != class {
            break;
        }
        n += 1;
        cur = child;
    }
    n
}

/// The collapsed chain from `from` down `depth` hops: both ends and the largest objects by
/// shallow size in between.
fn chain<'a>(ctx: &Ctx<'_, 'a>, from: u32, depth: u64, rows: usize) -> Vec<ChainLink<'a>> {
    let view = ctx.view;
    let middle = rows.saturating_sub(2);
    // (shallow, depth, id) of the largest inner objects, at most `middle`.
    let mut big: Vec<(u64, u64, u32)> = Vec::with_capacity(middle + 1);
    let mut cur = from;
    let mut end = from;
    for d in 1..=depth {
        let Some(child) = view.children(cur).next() else {
            break;
        };
        cur = child;
        if d == depth {
            end = child;
            break;
        }
        if middle > 0 {
            let s = view.shallow_of(child);
            if big.len() < middle || big.last().is_some_and(|l| s > l.0) {
                let at = big.partition_point(|e| e.0 >= s);
                big.insert(at, (s, d, child));
                big.truncate(middle);
            }
        }
    }
    big.sort_unstable_by_key(|e| e.1);
    let mut out = Vec::with_capacity(big.len() + 2);
    out.push(ChainLink {
        depth: 0,
        object: ctx.object(from),
    });
    out.extend(big.iter().map(|&(_, d, id)| ChainLink {
        depth: d,
        object: ctx.object(id),
    }));
    if depth > 0 {
        out.push(ChainLink {
            depth,
            object: ctx.object(end),
        });
    }
    out
}

fn accumulation_from<'a>(
    ctx: &Ctx<'_, 'a>,
    from: u32,
    d: &Descent,
    breakdown: &[(u64, u64)],
    opts: &Options,
) -> Accumulation<'a> {
    let view = ctx.view;
    let (holds, holds_rest) = holds(ctx, breakdown, view.retained_of(d.point), opts.holds_rows);
    Accumulation {
        point: ctx.object(d.point),
        depth: d.depth,
        chain: chain(ctx, from, d.depth, opts.chain_rows.max(2)),
        linked_run: d.run.map(|(head, objects)| LinkedRun {
            class: ctx.class_name(view.class_of(head).unwrap_or(NONE)),
            objects,
        }),
        holds,
        holds_rest,
    }
}

/// The accumulation point of the memory `from` retains: descend the dominator tree through the
/// child that retains most while it keeps [`Options::accumulation_ratio`] of its parent; the
/// point is where the memory fans out (or the head of a draining [`LinkedRun`]).
pub fn accumulation<'a>(view: &HeapView<'a>, from: u32, opts: &Options) -> Accumulation<'a> {
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, None, None, &AllReferences);
    let d = descend(view, from, opts);
    let b = breakdowns(view, &[d.point]);
    accumulation_from(&ctx, from, &d, b.first().map_or(&[][..], |b| &b[..]), opts)
}

/// A shortest path from a GC root to `target` through inbound references, root first (every
/// reference counts; [`crate::path_to_root`] leaves out weak references as MAT does).
pub fn path_to_gc_root(view: &HeapView<'_>, target: u32, limit: usize) -> (PathStatus, Vec<u32>) {
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, None, None, &AllReferences);
    shortest_path(&ctx, target, limit)
}

fn shortest_path(ctx: &Ctx<'_, '_>, target: u32, limit: usize) -> (PathStatus, Vec<u32>) {
    shortest(ctx.view.inbound, &ctx.roots, ctx.filter, target, limit)
}

fn kept_alive<'a>(ctx: &Ctx<'_, 'a>, target: u32, opts: &Options) -> KeptAlive<'a> {
    let view = ctx.view;
    let (status, path) = shortest_path(ctx, target, opts.path_search_limit);
    let root_kinds = path.first().map_or_else(Vec::new, |&first| {
        crate::inspect::root_kinds(view.roots, first)
    });
    let thread = match path.as_slice() {
        [t, held, ..] if ctx.is_thread(*t) => Some(thread_hold(ctx, *t, *held)),
        _ => None,
    };
    let class_loader = if view.is_class(target) {
        view.loader_of(target).map(|l| ctx.object(l))
    } else {
        None
    };
    KeptAlive {
        status,
        root_kinds,
        path: path.iter().map(|&id| ctx.object(id)).collect(),
        thread,
        class_loader,
    }
}

/// What keeps `target` alive: a shortest path from a GC root, how a thread at its start holds
/// the next object (with the frame, given `stacks`), and for a class object its loader.
pub fn kept_alive_by<'a>(
    view: &HeapView<'a>,
    stacks: Option<Stacks<'a>>,
    names: &'a ThreadNames,
    target: u32,
    opts: &Options,
) -> KeptAlive<'a> {
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, stacks, Some(names), &AllReferences);
    kept_alive(&ctx, target, opts)
}

/// Frame `depth` of thread object `thread`'s stack trace, from the dump's stack metadata.
pub fn thread_frame<'a>(
    view: &HeapView<'a>,
    stacks: Stacks<'a>,
    thread: u32,
    depth: u32,
) -> Option<Frame<'a>> {
    let threads = [thread];
    let ctx = Ctx::new(view, &threads, Some(stacks), None, &AllReferences);
    let trace = ctx.trace_of(thread)?;
    ctx.frame(trace, depth)
}

/// Every thread object, largest retained size first, as in the report: the first
/// [`Options::thread_details`] and every thread suspect with their frames and the objects each
/// frame holds.
pub fn threads<'a>(
    view: &HeapView<'a>,
    stacks: Option<Stacks<'a>>,
    names: &'a ThreadNames,
    opts: &Options,
) -> Vec<Thread<'a>> {
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, stacks, Some(names), &AllReferences);
    thread_rows(&ctx, opts)
}

/// One thread object in detail (frames and the objects each holds).
pub fn thread<'a>(
    view: &HeapView<'a>,
    stacks: Option<Stacks<'a>>,
    names: &'a ThreadNames,
    thread: u32,
    opts: &Options,
) -> Option<Thread<'a>> {
    let threads = thread_objects(view);
    if threads.binary_search(&thread).is_err() {
        return None;
    }
    let ctx = Ctx::new(view, &threads, stacks, Some(names), &AllReferences);
    let threshold = threshold_bytes(view.reachable_bytes, opts.threshold_percent);
    let r = view.retained_of(thread);
    let (frames, other_locals) = thread_details(&ctx, thread);
    Some(Thread {
        object: ctx.object(thread),
        name: ctx.thread_name(thread),
        is_suspect: r >= threshold && r > 0,
        detailed: true,
        frames,
        other_locals,
    })
}

fn thread_rows<'a>(ctx: &Ctx<'_, 'a>, opts: &Options) -> Vec<Thread<'a>> {
    let view = ctx.view;
    let threshold = threshold_bytes(view.reachable_bytes, opts.threshold_percent);
    let big = |r: u64| r >= threshold && r > 0;
    let mut by_size = ctx.threads.to_vec();
    by_size.sort_unstable_by_key(|&t| (std::cmp::Reverse(view.retained_of(t)), t));
    by_size
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let is_suspect = big(view.retained_of(t));
            let detailed = i < opts.thread_details || is_suspect;
            let (frames, other_locals) = if detailed {
                thread_details(ctx, t)
            } else {
                (Vec::new(), Vec::new())
            };
            Thread {
                object: ctx.object(t),
                name: ctx.thread_name(t),
                is_suspect,
                detailed,
                frames,
                other_locals,
            }
        })
        .collect()
}

/// How thread `thread` holds `held`: the root record (and its frame) that makes the edge.
fn thread_hold<'a>(ctx: &Ctx<'_, 'a>, thread: u32, held: u32) -> ThreadHold<'a> {
    let records = ctx
        .view
        .thread_locals
        .iter()
        .filter(|l| l.thread == thread && l.object == held);
    // A Java frame with a frame number says most; then any record.
    let best = records
        .clone()
        .find(|l| l.frame.is_some())
        .or_else(|| records.clone().next());
    let trace = ctx.trace_of(thread);
    ThreadHold {
        thread,
        name: ctx.thread_name(thread),
        frame: best
            .and_then(|l| l.frame)
            .and_then(|f| trace.and_then(|t| ctx.frame(t, f))),
        root_kind: best.map(|l| l.kind.name()),
    }
}

fn thread_details<'a>(ctx: &Ctx<'_, 'a>, thread: u32) -> (Vec<FrameLocals<'a>>, Vec<Local<'a>>) {
    let view = ctx.view;
    let trace = ctx.trace_of(thread).unwrap_or_default();
    let mut frames: Vec<FrameLocals<'a>> = (0u32..)
        .zip(trace)
        .filter_map(|(d, _)| ctx.frame(trace, d))
        .map(|frame| FrameLocals {
            frame,
            objects: Vec::new(),
        })
        .collect();
    let mut other: Vec<Local<'a>> = Vec::new();
    // The thread object itself (`this` of `Thread.run`, a lock) says nothing: left out.
    for l in view
        .thread_locals
        .iter()
        .filter(|l| l.thread == thread && l.object != thread)
    {
        let local = Local {
            object: ctx.object(l.object),
            root_kind: l.kind.name(),
            dominated_by_thread: view.idom_of(l.object) == thread,
        };
        let slot = l
            .frame
            .and_then(|f| frames.iter_mut().find(|fr| fr.frame.depth == f));
        let list = match slot {
            Some(fr) => &mut fr.objects,
            None => &mut other,
        };
        if !list.iter().any(|x| x.object.id == l.object) {
            list.push(local);
        }
    }
    let order = |a: &Local<'_>, b: &Local<'_>| {
        b.object
            .retained_bytes
            .cmp(&a.object.retained_bytes)
            .then(a.object.id.cmp(&b.object.id))
    };
    for f in &mut frames {
        f.objects.sort_by(order);
    }
    other.sort_by(order);
    (frames, other)
}

fn summary(view: &HeapView<'_>, top_level: u64, threads: u64) -> Summary {
    let mut roots = [0u64; GcRootKind::ALL.len()];
    let mut locals = [0u64; GcRootKind::ALL.len()];
    for r in view.roots {
        if let Some(x) = roots.get_mut(r.kind.index()) {
            *x += 1;
        }
    }
    for l in view.thread_locals {
        if let Some(x) = locals.get_mut(l.kind.index()) {
            *x += 1;
        }
    }
    Summary {
        objects: u64::from(view.objects()),
        reachable_objects: u64::from(view.reachable()),
        reachable_bytes: view.reachable_bytes,
        unreachable_objects: view.unreachable_objects,
        unreachable_bytes: view.unreachable_bytes,
        classes: u64::from(view.classes.count()),
        top_level_objects: top_level,
        threads,
        gc_roots: GcRootKind::ALL
            .iter()
            .zip(roots.iter().zip(&locals))
            .filter(|(_, (r, l))| **r + **l > 0)
            .map(|(k, (&r, &l))| RootCount {
                kind: k.name(),
                roots: r,
                thread_local: l,
            })
            .collect(),
    }
}

/// Keeps the `n` largest `(retained, id)` (ties: lower id), largest first.
fn push_top(top: &mut Vec<(u64, u32)>, n: usize, r: u64, id: u32) {
    let key = |e: &(u64, u32)| (std::cmp::Reverse(e.0), e.1);
    if top.len() == n && top.last().is_none_or(|l| key(&(r, id)) >= key(l)) {
        return;
    }
    let at = top.partition_point(|e| key(e) < key(&(r, id)));
    top.insert(at, (r, id));
    top.truncate(n);
}

/// Builds the leak report. `stacks` resolves threads' frames (without it, frames are empty);
/// `names` holds the thread names read from the dump. Paths to GC roots use every reference;
/// [`analyze_with`] with [`crate::MatExcludes`] leaves out weak references as MAT does.
pub fn analyze<'a>(
    view: &HeapView<'a>,
    stacks: Option<Stacks<'a>>,
    names: &'a ThreadNames,
    opts: &Options,
) -> Report<'a> {
    analyze_with(view, stacks, names, &AllReferences, opts)
}

/// [`analyze`], with paths to GC roots restricted to the references `filter` allows.
#[allow(clippy::too_many_lines)] // the report's sections in order
pub fn analyze_with<'a>(
    view: &HeapView<'a>,
    stacks: Option<Stacks<'a>>,
    names: &'a ThreadNames,
    filter: &dyn PathFilter,
    opts: &Options,
) -> Report<'a> {
    let threads = thread_objects(view);
    let ctx = Ctx::new(view, &threads, stacks, Some(names), filter);
    let threshold = threshold_bytes(view.reachable_bytes, opts.threshold_percent);
    let big = |r: u64| r >= threshold && r > 0;

    // Top-level objects: the single suspects and the largest ones.
    let mut top_level = 0u64;
    let mut singles: Vec<(u64, u32)> = Vec::new();
    let mut top: Vec<(u64, u32)> = Vec::with_capacity(opts.top + 1);
    for v in view.top_level() {
        top_level += 1;
        let r = view.retained_of(v);
        if big(r) {
            singles.push((r, v));
        }
        push_top(&mut top, opts.top, r, v);
    }
    singles.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    singles.truncate(opts.max_suspects);
    let descents: Vec<Descent> = singles
        .iter()
        .map(|&(_, v)| descend(view, v, opts))
        .collect();

    // One pass: class totals, and the breakdowns of the single suspects' points.
    let mut excluded: Vec<u32> = singles.iter().map(|e| e.1).collect();
    excluded.sort_unstable();
    let points: Vec<u32> = descents.iter().map(|d| d.point).collect();
    let (pass, single_breakdowns) = class_totals(view, &excluded, &points);

    let mut suspects: Vec<Suspect<'a>> = Vec::new();
    for ((&(r, v), d), b) in singles.iter().zip(&descents).zip(&single_breakdowns) {
        let is_thread = ctx.is_thread(v);
        suspects.push(Suspect {
            kind: if is_thread {
                SuspectKind::Thread
            } else {
                SuspectKind::Object
            },
            retained_bytes: r,
            retained_percent: percent(r, view.reachable_bytes),
            object: Some(ctx.object(v)),
            thread_name: if is_thread { ctx.thread_name(v) } else { None },
            group: None,
            accumulation: accumulation_from(&ctx, v, d, b, opts),
            kept_alive_by: kept_alive(&ctx, v, opts),
        });
    }

    // Groups: classes whose instances outside the single suspects reach the threshold. A
    // candidate's instances inside an instance of a larger accepted candidate do not count,
    // so groups are disjoint; accepting is repeated until the set is stable.
    let mut candidates: Vec<(u64, u32)> = (0u32..)
        .zip(&pass.outside_retained)
        .filter(|&(_, &r)| big(r))
        .map(|(c, &r)| (r, c))
        .collect();
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    candidates.truncate(MAX_GROUP_CANDIDATES);
    let ranked: Vec<u32> = candidates.iter().map(|e| e.1).collect();
    let mut accepted = vec![true; ranked.len()];
    let mut groups: Vec<(u64, u32, u32, u64)> = Vec::new();
    if !ranked.is_empty() {
        for _ in 0..GROUP_ROUNDS {
            let g = group_totals(view, &excluded, &ranked, &accepted);
            let next: Vec<bool> = g.retained.iter().map(|&r| big(r)).collect();
            groups = (0..ranked.len())
                .filter(|&k| next[k])
                .map(|k| (g.retained[k], ranked[k], g.largest[k].1, g.instances[k]))
                .collect();
            if next == accepted {
                break;
            }
            accepted = next;
        }
    }
    groups.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    groups.truncate(opts.max_suspects.saturating_sub(suspects.len()));
    let groups: Vec<(u64, u32, u32, u64)> = groups.into_iter().filter(|g| g.2 != NONE).collect();
    let group_descents: Vec<Descent> = groups
        .iter()
        .map(|&(_, _, largest, _)| descend(view, largest, opts))
        .collect();
    let group_points: Vec<u32> = group_descents.iter().map(|d| d.point).collect();
    let group_breakdowns = breakdowns(view, &group_points);
    for ((&(r, c, largest, instances), d), b) in
        groups.iter().zip(&group_descents).zip(&group_breakdowns)
    {
        suspects.push(Suspect {
            kind: SuspectKind::ClassGroup,
            retained_bytes: r,
            retained_percent: percent(r, view.reachable_bytes),
            object: None,
            thread_name: None,
            group: Some(Group {
                class: ctx.class_name(c),
                class_id: c,
                instances,
                largest: ctx.object(largest),
            }),
            accumulation: accumulation_from(&ctx, largest, d, b, opts),
            kept_alive_by: kept_alive(&ctx, largest, opts),
        });
    }
    suspects.sort_by_key(|s| std::cmp::Reverse(s.retained_bytes));

    // Threads, largest first; the first few and every suspect in detail.
    let thread_rows = thread_rows(&ctx, opts);

    let mut classes: Vec<(u64, u32)> = Vec::with_capacity(opts.top + 1);
    for (c, &r) in (0u32..).zip(&pass.retained) {
        if r > 0 {
            push_top(&mut classes, opts.top, r, c);
        }
    }
    let top_classes = classes
        .iter()
        .map(|&(r, c)| ClassRetained {
            class: ctx.class_name(c),
            class_id: c,
            instances: pass.instances.get(c as usize).copied().unwrap_or(0),
            retained_bytes: r,
            retained_percent: percent(r, view.reachable_bytes),
        })
        .collect();

    Report {
        options: *opts,
        threshold_bytes: threshold,
        summary: summary(view, top_level, threads.len() as u64),
        suspects,
        threads: thread_rows,
        top_classes,
        top_objects: top.iter().map(|&(_, v)| ctx.object(v)).collect(),
    }
}

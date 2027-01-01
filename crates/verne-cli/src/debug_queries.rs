//! `verne debug queries`: what each engine query costs on a dump's stored index, in process,
//! as one JSON object. Prints counts, object ids, digests and timings, never names or values.
//!
//! The index (full stage, built if missing) is opened once; each query then runs `--repeat`
//! times and reports every run in milliseconds with the minimum and median. Each result also
//! gets a digest (FNV-1a of its JSON form, or of the counts it is made of), so two builds can
//! be compared on a dump whose contents must not be printed.
//!
//! Paths to GC roots are timed over a sample of reachable objects spread over the id range
//! (`--paths`), one run each: median, 95th percentile and worst, and how many stopped at the
//! search limit.

use std::path::Path;
use std::time::Instant;

use anyhow::Context as _;
use serde::Serialize;
use serde_json::{Value as Json, json};
use verne_engine::{
    ComparisonOptions, DiffOptions, DiffSort, DomDiffOptions, DomOptions, DumpReader, Excludes,
    Grouping, HeapView, HistogramGrouping, HistogramOptions, HistogramScope, HistogramSort,
    InspectOptions, InstanceOptions, InstanceOrder, JDK_CLASSES, ObjectSet, Objects, Options,
    PathOptions, PathStatus, Pattern, Session, Stacks, ThreadNames, analyze_with, big_drops,
    class_loaders, compare_suspects, dominator_diff, dominators, duplicate_classes, gc_roots,
    histogram, histogram_diff, immediate_dominators, incoming, inspect, instances, instances_of,
    merged_paths, outgoing, path_search_visits, path_to_root, retained_set_of, sort_instances,
    thread_diff, thread_frame, thread_name, thread_objects, threads, top_consumers,
};
use verne_index::disk::{PlacementPolicy, StoredIndex};
use verne_store::index::Stage;

use crate::cmd::{Context, Dump};
use crate::{output, rss};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) baseline: Option<&'a Path>,
    pub(crate) repeat: usize,
    pub(crate) paths: u32,
    pub(crate) only: Option<&'a str>,
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// FNV-1a over bytes.
fn fnv(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The digest of a result's JSON form.
fn digest<T: Serialize + ?Sized>(v: &T) -> String {
    format!("{:016x}", fnv(&serde_json::to_vec(v).unwrap_or_default()))
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(f64::total_cmp);
    v
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted.get(i).copied().unwrap_or(0.0)
}

/// Runs `f` `repeat` times; the last result's `(count, digest)` goes with the timings.
struct Table {
    repeat: usize,
    only: Option<String>,
    rows: serde_json::Map<String, Json>,
}

impl Table {
    fn wants(&self, name: &str) -> bool {
        self.only.as_deref().is_none_or(|o| name.contains(o))
    }

    fn time<F>(&mut self, name: &str, mut f: F) -> anyhow::Result<()>
    where
        F: FnMut() -> anyhow::Result<(u64, String)>,
    {
        if !self.wants(name) {
            return Ok(());
        }
        let mut runs = Vec::new();
        let mut last = (0, String::new());
        for _ in 0..self.repeat.max(1) {
            let t = Instant::now();
            last = f().with_context(|| name.to_owned())?;
            runs.push(ms(t));
        }
        let s = sorted(runs.clone());
        self.rows.insert(
            name.to_owned(),
            json!({
                "count": last.0,
                "digest": last.1,
                "min_ms": s.first().copied().unwrap_or(0.0),
                "median_ms": quantile(&s, 0.5),
                "runs_ms": runs,
            }),
        );
        Ok(())
    }
}

/// `n` reachable objects spread over the id range (a fixed pseudo-random sequence; an
/// unreachable pick moves to the next reachable id).
fn sample(view: &verne_index::HeapView<'_>, n: u32) -> Vec<u32> {
    let Some(f) = view.full.as_ref() else {
        return Vec::new();
    };
    let objects = u64::from(view.objects).max(1);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut out = Vec::new();
    for _ in 0..n {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let mut id = u32::try_from((x >> 33) % objects).unwrap_or(0);
        while id < view.objects && !f.is_reachable(id) {
            id += 1;
        }
        if id < view.objects {
            out.push(id);
        }
    }
    out
}

/// Opens the full stage of `path`'s index (building what is missing).
fn open_full(ctx: &Context, path: &Path) -> anyhow::Result<(Dump, StoredIndex)> {
    let dump = Dump::open(ctx, path, ctx.no_mmap)?;
    let report = dump.ensure(Stage::Full, false, ctx.threads(None), PlacementPolicy::Auto)?;
    let index = StoredIndex::open(&report.dir)?;
    Ok((dump, index))
}

#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let load_before = rss::load_average();
    let (dump, index) = open_full(ctx, a.dump)?;
    let base = a.baseline.map(|b| open_full(ctx, b)).transpose()?;
    let dir = index.dir().to_path_buf();

    // Opening: a fresh open of the same folder, then its tables and views.
    let mut open = serde_json::Map::new();
    let mut opens = Vec::new();
    let mut decodes = Vec::new();
    let mut views = Vec::new();
    for _ in 0..a.repeat.max(1) {
        let t = Instant::now();
        let fresh = StoredIndex::open(&dir)?;
        opens.push(ms(t));
        let t = Instant::now();
        fresh.tables()?;
        decodes.push(ms(t));
        let t = Instant::now();
        let v = fresh.view()?;
        HeapView::from_view(&v)?;
        views.push(ms(t));
    }
    open.insert("index_open_ms".into(), json!(opens));
    open.insert("tables_decode_ms".into(), json!(decodes));
    open.insert("first_view_ms".into(), json!(views));

    let view = index.view()?;
    let heap = HeapView::from_view(&view)?;
    let reader = DumpReader::new(&view, &dump.src);
    let objects = Objects::new(&view, &reader);
    let stacks = Stacks::from_tables(&view.strings, index.tables()?);
    let f = view.full.as_ref().context("no full stage")?;

    // Per call: the view of an opened index, and a session's views.
    let calls = 20_000u32;
    let t = Instant::now();
    for _ in 0..calls {
        std::hint::black_box(index.view()?);
    }
    open.insert(
        "stored_view_us".into(),
        json!(t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)),
    );
    let session = Session::stored(
        StoredIndex::open(&dir)?,
        std::sync::Arc::new(verne_store::FileSource::open_with(
            a.dump,
            ctx.read_mode(ctx.no_mmap),
        )?),
    )?;
    session.with(|_| ())?;
    let t = Instant::now();
    for _ in 0..calls {
        std::hint::black_box(session.index()?);
    }
    open.insert(
        "session_index_us".into(),
        json!(t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)),
    );
    let t = Instant::now();
    for _ in 0..calls {
        session.with(|q| std::hint::black_box(q.index.objects))?;
    }
    open.insert(
        "session_with_us".into(),
        json!(t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)),
    );
    let t = Instant::now();
    for _ in 0..calls * 10 {
        std::hint::black_box(index.files().array::<u32>("dom.order")?);
    }
    open.insert(
        "array_lookup_ns".into(),
        json!(t.elapsed().as_secs_f64() * 1e9 / f64::from(calls * 10)),
    );

    let t = Instant::now();
    for _ in 0..calls {
        std::hint::black_box(view.classes.by_name("java.lang.String").next());
    }
    open.insert(
        "class_by_name_us".into(),
        json!(t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)),
    );
    let t = Instant::now();
    for _ in 0..calls {
        std::hint::black_box(Objects::new(&view, &reader));
    }
    open.insert(
        "objects_new_us".into(),
        json!(t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)),
    );

    let mut tb = Table {
        repeat: a.repeat,
        only: a.only.map(str::to_owned),
        rows: serde_json::Map::new(),
    };

    // The largest class by reachable instances, the biggest object, a class loader.
    let largest = (0..u32::try_from(view.classes.len()).unwrap_or(0))
        .max_by_key(|&c| {
            (
                f.reachable_histogram.get(c as usize).map_or(0, |h| h[0]),
                std::cmp::Reverse(c),
            )
        })
        .unwrap_or(0);
    let largest_name = view.classes.get(largest).map_or("", |c| c.name.as_str());
    let biggest = heap.top_level().next().unwrap_or(0);
    let loader = {
        let rows = class_loaders(&objects)?;
        rows.iter()
            .find(|r| r.loader.id >= view.address_index.class_count())
            .map_or(0, |r| r.loader.id)
    };

    // Histograms.
    for (label, grouping) in [
        ("class", HistogramGrouping::Class),
        ("superclass", HistogramGrouping::Superclass),
        ("loader", HistogramGrouping::ClassLoader),
        ("package", HistogramGrouping::Package),
    ] {
        let opts = HistogramOptions {
            grouping,
            sort: HistogramSort::Shallow,
            retained: true,
            ..HistogramOptions::default()
        };
        tb.time(&format!("histogram_heap_{label}"), || {
            let h = histogram(&view, HistogramScope::Heap, &opts)?;
            Ok((h.rows.len() as u64, digest(&h)))
        })?;
    }
    let class_set = ObjectSet::instances_of(&view, &[largest], true);
    let class_retained = retained_set_of(&view, &class_set)?;
    for (label, grouping) in [
        ("class", HistogramGrouping::Class),
        ("loader", HistogramGrouping::ClassLoader),
        ("package", HistogramGrouping::Package),
    ] {
        let opts = HistogramOptions {
            grouping,
            retained: true,
            ..HistogramOptions::default()
        };
        tb.time(
            &format!("histogram_retained_of_largest_class_{label}"),
            || {
                let h = histogram(&view, HistogramScope::Set(&class_retained.objects), &opts)?;
                Ok((h.rows.len() as u64, digest(&h)))
            },
        )?;
    }

    // Dominators.
    tb.time("dominators_top", || {
        let t = dominators(&heap, None, &DomOptions::default())?;
        Ok((0, digest(&t)))
    })?;
    tb.time("dominators_children_of_biggest", || {
        let t = dominators(&heap, Some(biggest), &DomOptions::default())?;
        Ok((0, digest(&t)))
    })?;
    tb.time("dominators_top_by_class", || {
        let t = dominators(
            &heap,
            None,
            &DomOptions {
                grouping: Grouping::Class,
                ..DomOptions::default()
            },
        )?;
        Ok((0, digest(&t)))
    })?;

    // Instances of the largest class.
    tb.time("instances_of_largest_class", || {
        let ids = instances_of(&view, largest, true);
        Ok((ids.len() as u64, format!("{:016x}", fnv_ids(&ids))))
    })?;
    // Each run sorts the instances in id order, as instances_of gives them (the copy into a
    // buffer allocated once is timed too: a few milliseconds).
    let by_id = instances_of(&view, largest, true);
    let mut ids = by_id.clone();
    tb.time("sort_instances_by_retained", || {
        ids.copy_from_slice(&by_id);
        sort_instances(&view, &mut ids, InstanceOrder::Retained, true);
        Ok((ids.len() as u64, format!("{:016x}", fnv_ids(&ids))))
    })?;
    tb.time("sort_instances_by_shallow", || {
        ids.copy_from_slice(&by_id);
        sort_instances(&view, &mut ids, InstanceOrder::Shallow, true);
        Ok((ids.len() as u64, format!("{:016x}", fnv_ids(&ids))))
    })?;
    tb.time("instances_page_largest_class", || {
        let p = instances(&objects, largest_name, &InstanceOptions::default())?;
        Ok((p.total, digest(&p)))
    })?;
    tb.time("object_set_instances_of_largest_class", || {
        let s = ObjectSet::instances_of(&view, &[largest], true);
        Ok((
            s.len(),
            format!("{:016x}", fnv_ids(&s.iter().collect::<Vec<_>>())),
        ))
    })?;

    // One object.
    tb.time("inspect_biggest", || {
        let i = inspect(&objects, biggest, &InspectOptions::default())?;
        Ok((0, digest(&i)))
    })?;
    tb.time("outgoing_biggest", || {
        let p = outgoing(&objects, biggest, 0, 25, 80)?;
        Ok((0, digest(&p)))
    })?;
    tb.time("incoming_biggest", || {
        let p = incoming(&objects, biggest, 0, 25, 80)?;
        Ok((0, digest(&p)))
    })?;

    // Retained sets.
    tb.time("retained_set_biggest", || {
        let s = ObjectSet::dominated_by(&view, biggest)?;
        let r = retained_set_of(&view, &s)?;
        Ok((
            r.objects.len(),
            format!("{}/{}", r.bytes, r.lower_bound_bytes),
        ))
    })?;
    tb.time("retained_set_biggest_with_histogram", || {
        let s = ObjectSet::from_ids(view.objects, [biggest])?;
        let r = retained_set_of(&view, &s)?;
        let h = histogram(
            &view,
            HistogramScope::Set(&r.objects),
            &HistogramOptions {
                retained: true,
                ..HistogramOptions::default()
            },
        )?;
        Ok((r.objects.len(), digest(&h)))
    })?;
    tb.time("retained_set_largest_class", || {
        let s = ObjectSet::instances_of(&view, &[largest], true);
        let r = retained_set_of(&view, &s)?;
        Ok((
            r.objects.len(),
            format!("{}/{}", r.bytes, r.lower_bound_bytes),
        ))
    })?;
    tb.time("retained_set_loader", || {
        let s = ObjectSet::loader_instances(&view, loader, true);
        let r = retained_set_of(&view, &s)?;
        Ok((
            r.objects.len(),
            format!("{}/{}", r.bytes, r.lower_bound_bytes),
        ))
    })?;

    // The rest.
    let jdk = Pattern::whole(JDK_CLASSES)?;
    tb.time("immediate_dominators_largest_class", || {
        let d = immediate_dominators(&view, &class_set, Some(&jdk))?;
        Ok((d.rows.len() as u64, digest(&d)))
    })?;
    tb.time("gc_roots", || {
        let r = gc_roots(&view);
        Ok((0, digest(&r)))
    })?;
    tb.time("class_loaders", || {
        let r = class_loaders(&objects)?;
        Ok((r.len() as u64, digest(&r)))
    })?;
    tb.time("duplicate_classes", || {
        let r = duplicate_classes(&view);
        Ok((r.len() as u64, digest(&r)))
    })?;
    tb.time("big_drops", || {
        let r = big_drops(&view, 1, Some(&jdk))?;
        Ok((r.drops.len() as u64, digest(&r.drops)))
    })?;
    tb.time("top_consumers", || {
        let r = top_consumers(&view, None, 1)?;
        Ok((r.objects, digest(&r)))
    })?;
    let thread_ids = thread_objects(&heap);
    let names = ThreadNames::resolve(&thread_ids, |t| thread_name(&objects, t))?;
    tb.time("thread_names", || {
        let n = ThreadNames::resolve(&thread_ids, |t| thread_name(&objects, t))?;
        Ok((thread_ids.len() as u64, digest(&format!("{n:?}"))))
    })?;
    tb.time("threads", || {
        let t = threads(
            &heap,
            Some(stacks),
            &names,
            &Options {
                thread_details: 0,
                ..Options::default()
            },
        );
        Ok((t.len() as u64, digest(&t)))
    })?;
    tb.time("report", || {
        let filter = Excludes::leak_suspects(objects);
        let r = analyze_with(&heap, Some(stacks), &names, &filter, &Options::default());
        Ok((r.suspects.len() as u64, digest(&r)))
    })?;

    // Paths over a sample.
    let mut paths = serde_json::Map::new();
    if tb.wants("paths") {
        let targets = sample(&view, a.paths);
        let frames = |t: u32, d: u32| thread_frame(&heap, stacks, t, d);
        let excludes = Excludes::new(objects);
        let opts = PathOptions::default();
        for merged in [false, true] {
            let mut times = Vec::new();
            let (mut found, mut limit, mut none) = (0u64, 0u64, 0u64);
            let mut all = Vec::new();
            for &id in &targets {
                let t = Instant::now();
                let status = if merged {
                    let m = merged_paths(&objects, &excludes, true, &frames, id, &opts)?;
                    all.push(digest(&m));
                    m.status
                } else {
                    let p = path_to_root(&objects, &excludes, true, &frames, id, &opts)?;
                    all.push(digest(&p));
                    p.status
                };
                times.push(ms(t));
                match status {
                    PathStatus::Found => found += 1,
                    PathStatus::SearchLimit => limit += 1,
                    PathStatus::NotFound => none += 1,
                }
            }
            let worst = times
                .iter()
                .enumerate()
                .max_by(|x, y| x.1.total_cmp(y.1))
                .and_then(|(i, _)| targets.get(i).copied());
            let s = sorted(times.clone());
            paths.insert(
                if merged { "merged" } else { "shortest" }.to_owned(),
                json!({
                    "objects": targets.len(),
                    "found": found,
                    "search_limit": limit,
                    "not_found": none,
                    "median_ms": quantile(&s, 0.5),
                    "p95_ms": quantile(&s, 0.95),
                    "max_ms": s.last().copied().unwrap_or(0.0),
                    "total_ms": s.iter().sum::<f64>(),
                    "worst_object": worst,
                    "digest": digest(&all),
                    "per_object_ms": times,
                }),
            );
        }
        // The unbounded search: how far each goes (what the limit would cut).
        let mut visits = Vec::new();
        let mut lengths = Vec::new();
        let mut unbounded_ms = Vec::new();
        for &id in &targets {
            let t = Instant::now();
            let (_, len, visited) = path_search_visits(&objects, &excludes, id, usize::MAX)?;
            unbounded_ms.push(ms(t));
            visits.push(visited);
            lengths.push(len);
        }
        let mut v = visits.clone();
        v.sort_unstable();
        let at = |q: f64| {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let i = ((v.len().saturating_sub(1)) as f64 * q).round() as usize;
            v.get(i).copied().unwrap_or(0)
        };
        let over = |k: usize| v.iter().filter(|&&x| x >= k).count();
        let s = sorted(unbounded_ms.clone());
        paths.insert(
            "unbounded".into(),
            json!({
                "visited_median": at(0.5),
                "visited_p95": at(0.95),
                "visited_p99": at(0.99),
                "visited_max": v.last().copied().unwrap_or(0),
                "at_least_2_18": over(1 << 18),
                "at_least_2_20": over(1 << 20),
                "at_least_2_22": over(1 << 22),
                "longest_path": lengths.iter().max(),
                "median_ms": quantile(&s, 0.5),
                "p95_ms": quantile(&s, 0.95),
                "max_ms": s.last().copied().unwrap_or(0.0),
                "visited": visits,
                "per_object_ms": unbounded_ms,
            }),
        );
        paths.insert("sample".into(), json!(targets));
    }

    // Two dumps.
    let mut compare = serde_json::Map::new();
    if let Some((bdump, bindex)) = &base {
        let bv = bindex.view()?;
        let bheap = HeapView::from_view(&bv)?;
        let breader = DumpReader::new(&bv, &bdump.src);
        let bobjects = Objects::new(&bv, &breader);
        let bnames = ThreadNames::resolve(&thread_objects(&bheap), |t| thread_name(&bobjects, t))?;
        for (label, grouping) in [
            ("class", HistogramGrouping::Class),
            ("superclass", HistogramGrouping::Superclass),
            ("loader", HistogramGrouping::ClassLoader),
            ("package", HistogramGrouping::Package),
        ] {
            tb.time(&format!("diff_{label}"), || {
                let d = histogram_diff(
                    &bv,
                    &view,
                    &DiffOptions {
                        grouping,
                        sort: DiffSort::Shallow,
                        filter: None,
                        min_objects: None,
                        min_shallow: None,
                        min_retained: None,
                        retained: grouping != HistogramGrouping::Superclass,
                        changed_only: true,
                    },
                )?;
                Ok((d.rows.len() as u64, digest(&d)))
            })?;
        }
        tb.time("diff_dominators", || {
            let d = dominator_diff(&bheap, &heap, &DomDiffOptions::default());
            Ok((d.nodes.len() as u64, digest(&d)))
        })?;
        tb.time("diff_threads", || {
            let d = thread_diff(&bheap, &bnames, &heap, &names);
            Ok((d.rows.len() as u64, digest(&d)))
        })?;
        tb.time("compare_suspects", || {
            let c = compare_suspects(&bv, &view, &bheap, &heap, &ComparisonOptions::default())?;
            Ok((0, digest(&c)))
        })?;
        compare.insert("baseline_objects".into(), json!(bv.objects));
    }

    output::serialize(&json!({
        "load_average_before": load_before,
        "load_average_after": rss::load_average(),
        "threads": rayon_threads(),
        "objects": view.objects,
        "reachable": f.reachable,
        "classes": view.classes.len(),
        "largest_class": largest,
        "largest_class_instances": class_set.len(),
        "largest_class_referrers": f.inbound_of(largest).len(),
        "biggest_object": biggest,
        "biggest_retains": heap.subtree_of(biggest),
        "loader": loader,
        "open": open,
        "queries": tb.rows,
        "paths": paths,
        "compare": compare,
    }))
    .with_context(|| "printing the result")
}

fn fnv_ids(ids: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for id in ids {
        for b in id.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn rayon_threads() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

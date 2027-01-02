//! Benchmark of the graph kernels.
//!
//! ```text
//! cargo run --release -p verne-graph --example bench -- (--synthetic N | --graph-dir DIR)
//!     [--threads N] [--seed S] [--no-huge] [--no-prefetch] [--no-check]
//! ```
//!
//! `--graph-dir` reads little-endian `degree.u32`, `targets.u32`, `shallow.u32`, `roots.u32`.
//! Prints one JSON object: per-stage wall time and peak RSS, counts, load average, and the
//! result of cheap invariant checks (outside the timed region).
//!
//! ```text
//! cargo run --release -p verne-graph --example bench -- --synthetic N --dominance
//!     [--dir DIR] [--scratch memory|file] [--threads N] [--seed S] [--no-huge]
//!     [--no-prefetch] [--no-check]
//! ```
//!
//! `--dominance` runs the index build's kernels ([`verne_graph::dominance::dominance`], node
//! ids kept) instead of the renumbering pipeline. Without `--dir` every array is in RAM. With
//! `--dir` an index folder is created in DIR (which must not exist or be empty), every output
//! array is mapped from a file there, and `--scratch file` puts the scratch arrays in scratch
//! files of the same folder (`memory`, the default, keeps them in RAM). The folder is deleted
//! when the run ends, so nothing is left on disk. The JSON has per-stage wall time and the
//! anonymous and file-backed RSS at the end of each stage, one checksum per output array
//! (equal across modes for the same graph, which is how the modes are compared), and cheap
//! invariant checks. `generate_s` covers generating the graph and building its offsets.

// A measuring tool: short names and lossy float conversions of byte counts are fine here.
#![allow(clippy::many_single_char_names, clippy::cast_precision_loss)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};
use verne_graph::dominance::{Dominance, DominanceStage, OutputNames, dominance};
use verne_graph::pipeline::{self, Input, Output, Stage};
use verne_graph::{Csr, NONE, Tuning, VIRTUAL_ROOT, synth};
use verne_store::index::{DumpInfo, IndexWriter, WriterOptions};
use verne_store::{Backing, Fingerprint, HugePageArray, MemorySource, Outputs, Placement};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// GC roots from `roots.u32`: either plain ids or, in format `verne-raw-graph/1`, records of
/// four `u32` whose first is the object id.
fn read_roots(dir: &Path, meta: &str) -> Res<Vec<u32>> {
    let raw = read_u32s(&dir.join("roots.u32"), Backing::Heap)?;
    let meta: Value = serde_json::from_str(meta).unwrap_or(Value::Null);
    let stride = if meta["format"] == "verne-raw-graph/1" {
        4
    } else {
        1
    };
    Ok(raw.iter().step_by(stride).copied().collect())
}

struct Args {
    synthetic: Option<u32>,
    graph_dir: Option<PathBuf>,
    threads: Option<usize>,
    seed: u64,
    backing: Backing,
    prefetch: bool,
    check: bool,
    dfs_only: usize,
    write_graph: Option<PathBuf>,
    dominance: bool,
    dir: Option<PathBuf>,
    scratch: Placement,
}

fn parse_args() -> Res<Args> {
    let mut a = Args {
        synthetic: None,
        graph_dir: None,
        threads: None,
        seed: 42,
        backing: Backing::HugePages,
        prefetch: true,
        check: true,
        dfs_only: 0,
        write_graph: None,
        dominance: false,
        dir: None,
        scratch: Placement::Ram,
    };
    let mut scratch_given = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--synthetic" => a.synthetic = Some(value()?.replace('_', "").parse()?),
            "--graph-dir" => a.graph_dir = Some(PathBuf::from(value()?)),
            "--threads" => a.threads = Some(value()?.parse()?),
            "--seed" => a.seed = value()?.parse()?,
            "--no-huge" => a.backing = Backing::Heap,
            "--no-prefetch" => a.prefetch = false,
            "--no-check" => a.check = false,
            "--dfs-only" => a.dfs_only = value()?.parse()?,
            "--write-graph" => a.write_graph = Some(PathBuf::from(value()?)),
            "--dominance" => a.dominance = true,
            "--dir" => a.dir = Some(PathBuf::from(value()?)),
            "--scratch" => {
                a.scratch = match value()?.as_str() {
                    "memory" => Placement::Ram,
                    "file" => Placement::File,
                    other => {
                        return Err(format!("--scratch takes memory or file, not {other}").into());
                    }
                };
                scratch_given = true;
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if a.synthetic.is_none() == a.graph_dir.is_none() {
        return Err("give exactly one of --synthetic N or --graph-dir DIR".into());
    }
    if a.dominance {
        if a.synthetic.is_none() {
            return Err("--dominance needs --synthetic N".into());
        }
        if a.dfs_only > 0 || a.write_graph.is_some() {
            return Err("--dominance does not combine with --dfs-only or --write-graph".into());
        }
        // Without an index folder there is nowhere to put scratch files; silently keeping them
        // in RAM would measure something other than what was asked for.
        if a.scratch == Placement::File && a.dir.is_none() {
            return Err("--scratch file needs --dir DIR".into());
        }
    } else if a.dir.is_some() || scratch_given {
        return Err("--dir and --scratch need --dominance".into());
    }
    Ok(a)
}

fn proc_status(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

/// Peak RSS since the last reset, in MiB.
fn peak_mib() -> f64 {
    proc_status("VmHWM:") as f64 / 1024.0
}

fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_u32s(path: &Path, backing: Backing) -> Res<HugePageArray<u32>> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata()?.len();
    if len % 4 != 0 {
        return Err(format!("{} length is not a multiple of 4", path.display()).into());
    }
    let mut out = HugePageArray::<u32>::with_backing(usize::try_from(len / 4)?, backing);
    let mut buf = vec![0u8; 1 << 22];
    let mut i = 0usize;
    loop {
        let got = f.read(&mut buf)?;
        if got == 0 {
            break;
        }
        // Reads of a regular file return multiples of 4 except possibly at the end.
        let whole = got - got % 4;
        for c in buf[..whole].as_chunks::<4>().0 {
            out[i] = u32::from_le_bytes(*c);
            i += 1;
        }
        if whole != got {
            let rest = got - whole;
            let mut tail = [0u8; 4];
            tail[..rest].copy_from_slice(&buf[whole..got]);
            f.read_exact(&mut tail[rest..])?;
            out[i] = u32::from_le_bytes(tail);
            i += 1;
        }
    }
    Ok(out)
}

/// Degree, targets and shallow again, for the checks after the timed run.
fn reload(a: &Args) -> Res<(Vec<u32>, Vec<u32>, Vec<u32>)> {
    if let Some(n) = a.synthetic {
        let g = synth::generate(n, a.seed, Backing::Heap);
        Ok((g.degree.to_vec(), g.targets.to_vec(), g.shallow.to_vec()))
    } else {
        let dir = a.graph_dir.as_ref().ok_or("no graph dir")?;
        Ok((
            read_u32s(&dir.join("degree.u32"), Backing::Heap)?.to_vec(),
            read_u32s(&dir.join("targets.u32"), Backing::Heap)?.to_vec(),
            read_u32s(&dir.join("shallow.u32"), Backing::Heap)?.to_vec(),
        ))
    }
}

fn load(a: &Args) -> Res<(Input, Value)> {
    let t = Instant::now();
    let (degree, targets, shallow, roots, source) = if let Some(n) = a.synthetic {
        let g = synth::generate(n, a.seed, a.backing);
        (
            g.degree,
            g.targets,
            g.shallow,
            g.roots,
            json!({"synthetic": n, "seed": a.seed}),
        )
    } else {
        let dir = a.graph_dir.as_ref().ok_or("no graph dir")?;
        let meta = std::fs::read_to_string(dir.join("meta.json")).unwrap_or_default();
        (
            read_u32s(&dir.join("degree.u32"), a.backing)?,
            read_u32s(&dir.join("targets.u32"), a.backing)?,
            read_u32s(&dir.join("shallow.u32"), a.backing)?,
            read_roots(dir, &meta)?,
            json!({"graph_dir": dir.display().to_string(), "meta": serde_json::from_str::<Value>(&meta).unwrap_or(Value::Null)}),
        )
    };
    let gen_ms = t.elapsed().as_secs_f64() * 1e3;
    let n = degree.len();
    let m = targets.len();
    let nroots = roots.len();
    let t = Instant::now();
    let input = Input::from_degrees(&degree, targets, shallow, roots, a.backing)?;
    let offsets_ms = t.elapsed().as_secs_f64() * 1e3;
    drop(degree);
    Csr::new(input.offsets.view(), &input.targets)?.validate()?;
    Ok((
        input,
        json!({
            "source": source,
            "nodes": n,
            "edges": m,
            "roots": nroots,
            "load_ms": round(gen_ms),
            "offsets_ms": round(offsets_ms),
        }),
    ))
}

fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Cheap invariants on the output (linear time).
fn check(out: &Output, degree: &[u32], targets: &[u32], shallow: &[u32]) -> Res<Value> {
    let r = out.final_to_node.len();
    let end = |f: usize| f + out.subtree[f] as usize;
    let key = |f: usize| (std::cmp::Reverse(out.retained[f]), out.final_to_node[f]);
    // Dominator precedes node, and mapping round-trips.
    for f in 0..r {
        let d = out.dominator[f];
        if !(d == NONE || (d as usize) < f) {
            return Err(format!("dominator of {f} does not precede it").into());
        }
        if out.node_to_final[out.final_to_node[f] as usize] as usize != f {
            return Err("node mapping does not round-trip".into());
        }
    }
    // Ranges nest and tile, siblings ordered: walk every sibling chain once.
    let mut stack: Vec<(usize, u32)> = vec![(r, NONE)];
    let mut f = 0usize;
    let mut prev: Vec<Option<usize>> = vec![None];
    while f < r || stack.len() > 1 {
        let (top_end, dom) = *stack.last().ok_or("stack")?;
        if f == top_end {
            stack.pop();
            prev.pop();
            continue;
        }
        if f > top_end || out.dominator[f] != dom || end(f) > top_end {
            return Err(format!("subtree ranges do not tile at {f}").into());
        }
        if let Some(Some(p)) = prev.last()
            && key(*p) >= key(f)
        {
            return Err(format!("siblings out of order at {f}").into());
        }
        if let Some(last) = prev.last_mut() {
            *last = Some(f);
        }
        #[allow(clippy::cast_possible_truncation)]
        stack.push((end(f), f as u32));
        prev.push(None);
        f += 1;
    }
    // Retained = sum of shallow over the range.
    let mut prefix = vec![0u64; r + 1];
    for f in 0..r {
        prefix[f + 1] = prefix[f] + u64::from(shallow[out.final_to_node[f] as usize]);
    }
    for f in 0..r {
        if out.retained[f] != prefix[end(f)] - prefix[f] {
            return Err(format!("retained size of {f} is not the sum over its range").into());
        }
    }
    drop(prefix);
    // Outbound lists equal the mapped input lists; inbound has the same multiset, sorted.
    let off = verne_graph::Offsets::from_degrees(degree)?;
    let orig = Csr::new(off.view(), targets)?;
    let outb = Csr::new(out.out_offsets.view(), &out.out_targets)?;
    let inb = Csr::new(out.in_offsets.view(), &out.in_sources)?;
    let mix = |f: u32, g: u32| {
        let x = (u64::from(f) << 32 | u64::from(g)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^ (x >> 29)
    };
    let mut fwd = 0u64;
    for f in 0..r {
        #[allow(clippy::cast_possible_truncation)]
        let f32 = f as u32;
        let list = outb.targets_of(f32);
        let src = orig.targets_of(out.final_to_node[f]);
        if list.len() != src.len()
            || list
                .iter()
                .zip(src)
                .any(|(&g, &w)| out.node_to_final[w as usize] != g)
        {
            return Err(format!("outbound list of {f} differs from the input").into());
        }
        for &g in list {
            fwd = fwd.wrapping_add(mix(f32, g));
        }
    }
    let mut back = 0u64;
    for g in 0..r {
        #[allow(clippy::cast_possible_truncation)]
        let g32 = g as u32;
        let list = inb.targets_of(g32);
        if list.windows(2).any(|w| w[0] > w[1]) {
            return Err(format!("inbound list of {g} not sorted").into());
        }
        for &f in list {
            back = back.wrapping_add(mix(f, g32));
        }
    }
    if fwd != back || outb.num_edges() != inb.num_edges() {
        return Err("outbound and inbound edge multisets differ".into());
    }
    Ok(json!("ok"))
}

/// Runs only the DFS, several times, alternating prefetch off and on.
fn dfs_only(a: &Args, input: &Input) -> Res<()> {
    let graph = Csr::new(input.offsets.view(), &input.targets)?;
    let n = graph.num_nodes();
    let mut pre = HugePageArray::<u32>::with_backing(n, a.backing);
    let mut order = HugePageArray::<u32>::with_backing(n + 1, a.backing);
    let mut parent = HugePageArray::<u32>::with_backing(n + 1, a.backing);
    let mut times: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for i in 0..2 * a.dfs_only {
        let prefetch = i % 2 == 1;
        let t = Instant::now();
        verne_graph::dfs(
            graph,
            &input.roots,
            &mut pre,
            &mut order,
            &mut parent,
            Tuning { prefetch },
        )?;
        times[usize::from(prefetch)].push(t.elapsed().as_secs_f64() * 1e3);
    }
    let mut stdout = std::io::stdout().lock();
    writeln!(
        stdout,
        "{}",
        json!({"loadavg": loadavg(), "dfs_ms_no_prefetch": times[0], "dfs_ms_prefetch": times[1]})
    )?;
    Ok(())
}

/// Order-dependent FNV-1a-style fold of `xs` into `h`, one step per value (not per byte, so a
/// pass over billions of elements stays cheap). Continue a fold by passing its result as `h`.
fn fold<T: Copy + Into<u64>>(mut h: u64, xs: &[T]) -> u64 {
    for &x in xs {
        h = (h ^ x.into()).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

const FOLD_START: u64 = 0xcbf2_9ce4_8422_2325;

/// `/proc/self/status` field `key` (in kB) as MiB.
fn status_mib(key: &str) -> f64 {
    proc_status(key) as f64 / 1024.0
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Creates the index folder for `--dir`, refusing a folder that holds anything: the run
/// deletes the folder when it ends.
fn create_writer(dir: &Path) -> Res<IndexWriter> {
    // Absolute, so that discarding (which renames the folder inside its parent) has a parent
    // even for a bare folder name.
    let dir = std::path::absolute(dir)?;
    if dir.exists() {
        if !dir.is_dir() {
            return Err(format!("{} is not a folder", dir.display()).into());
        }
        if std::fs::read_dir(&dir)?.next().is_some() {
            return Err(format!(
                "{} is not empty; give a new or empty folder (it is deleted at the end)",
                dir.display()
            )
            .into());
        }
    }
    // The dump information only labels the folder's metadata, which is never written.
    let fp = Fingerprint::compute(&MemorySource::new(Vec::new()), std::time::UNIX_EPOCH)?;
    let dump = DumpInfo::new(Path::new("synthetic"), &fp);
    Ok(IndexWriter::create(&dir, dump, WriterOptions::default())?)
}

/// One checksum per output array, in one sequential pass over each after the timed region.
fn checksums(d: &Dominance<'_>) -> Value {
    let (low, base) = (d.in_offsets.low(), d.in_offsets.base());
    json!({
        "idom": fold(FOLD_START, &d.idom),
        "retained": fold(FOLD_START, &d.retained),
        "subtree": fold(FOLD_START, &d.subtree),
        "dom_pos": fold(FOLD_START, &d.dom_pos),
        "dom_order": fold(FOLD_START, &d.dom_order),
        "in_sources": fold(FOLD_START, &d.in_sources),
        "in_offsets": fold(fold(FOLD_START, low), base),
    })
}

/// Cheap invariants of the result, each with the numbers it compared (sequential passes).
fn dominance_checks(d: &Dominance<'_>, shallow: &[u32]) -> Value {
    let reached = u64::from(d.dfs.reached);
    let with_subtree = d.subtree.iter().filter(|&&s| s > 0).count() as u64;
    // Reached nodes are those with an immediate dominator (NONE marks unreached); the top-level
    // ones, dominated by the virtual root, together retain every reached byte exactly once.
    let mut top_retained = 0u64;
    let mut reached_shallow = 0u64;
    for (v, &i) in d.idom.iter().enumerate() {
        if i != NONE {
            reached_shallow += u64::from(shallow[v]);
        }
        if i == VIRTUAL_ROOT {
            top_retained += d.retained[v];
        }
    }
    let order_len = d.dom_order.len() as u64;
    let mut first_mismatch: Option<usize> = None;
    for (p, &v) in d.dom_order.iter().enumerate() {
        if d.dom_pos[v as usize] as usize != p {
            first_mismatch = Some(p);
            break;
        }
    }
    let with_pos = d.dom_pos.iter().filter(|&&p| p != NONE).count() as u64;
    let in_edges = d.in_offsets.num_edges();
    let in_len = d.in_sources.len() as u64;
    let subtree_ok = with_subtree == reached;
    let retained_ok = top_retained == reached_shallow;
    let order_ok = order_len == reached && first_mismatch.is_none() && with_pos == reached;
    let inbound_ok = in_len == in_edges;
    json!({
        "all_ok": subtree_ok && retained_ok && order_ok && inbound_ok,
        "subtree_count": {"ok": subtree_ok, "with_subtree": with_subtree, "reached": reached},
        "top_retained": {"ok": retained_ok, "top_retained": top_retained, "reached_shallow": reached_shallow},
        "dom_order": {"ok": order_ok, "len": order_len, "reached": reached, "with_pos": with_pos, "first_mismatch": first_mismatch},
        "in_sources": {"ok": inbound_ok, "len": in_len, "offsets_edges": in_edges},
    })
}

/// The `--dominance` mode: generates the graph, runs [`dominance`] on it and prints the report.
fn run_dominance(a: &Args, load_before: &str) -> Res<()> {
    let n = a.synthetic.ok_or("--dominance needs --synthetic")?;
    let t = Instant::now();
    let synth::SynthGraph {
        degree,
        targets,
        shallow,
        roots,
    } = synth::generate(n, a.seed, a.backing);
    let offsets = verne_graph::Offsets::from_degrees(&degree)?;
    drop(degree);
    let graph = Csr::new(offsets.view(), &targets)?;
    graph.validate()?;
    let generate_s = t.elapsed().as_secs_f64();

    // The writer must outlive the result, whose file columns borrow it; it is discarded after
    // the report is built whether the run succeeded or not, so no folder is left behind.
    let writer = a.dir.as_deref().map(create_writer).transpose()?;
    let all_files = |_: &str| Placement::File;
    let report = (|| -> Res<Value> {
        let outputs = match &writer {
            Some(w) => Outputs::to_index(w, &all_files).with_scratch(a.scratch),
            None => Outputs::ram(),
        };
        let base_rss = status_mib("VmRSS:");
        reset_peak();
        // Per stage: its start, and the memory when the next one begins.
        let mut stages: Vec<(DominanceStage, Instant)> = Vec::new();
        let mut ends: Vec<(f64, f64, f64)> = Vec::new();
        let tuning = Tuning {
            prefetch: a.prefetch,
        };
        let t0 = Instant::now();
        let d = dominance(
            graph,
            &shallow,
            &roots,
            a.backing,
            tuning,
            &outputs,
            &OutputNames::default(),
            &mut |s| {
                if !stages.is_empty() {
                    ends.push((status_mib("RssAnon:"), status_mib("RssFile:"), peak_mib()));
                    reset_peak();
                }
                stages.push((s, Instant::now()));
            },
        )?;
        let total_s = t0.elapsed().as_secs_f64();
        let load_after = loadavg();
        let per_stage: Vec<Value> = stages
            .windows(2)
            .zip(&ends)
            .map(|(w, &(anon, file, peak))| {
                json!({
                    "name": w[0].0.name(),
                    "seconds": round3((w[1].1 - w[0].1).as_secs_f64()),
                    "rss_anon_mib": round(anon),
                    "rss_file_mib": round(file),
                    "peak_rss_mib": round(peak),
                })
            })
            .collect();
        let sums = checksums(&d);
        let checks = if a.check {
            dominance_checks(&d, &shallow)
        } else {
            json!("skipped")
        };
        Ok(json!({
            "mode": "dominance",
            "nodes": graph.num_nodes(),
            "edges": graph.num_edges(),
            "roots": roots.len(),
            "seed": a.seed,
            "reached": d.dfs.reached,
            "reached_edges": d.dfs.reached_edges,
            "threads": verne_graph::threads(),
            "huge_pages": a.backing == Backing::HugePages,
            "prefetch": a.prefetch,
            "scratch": if outputs.scratch().placement() == Placement::File { "file" } else { "memory" },
            "outputs": if outputs.has_index() { "file" } else { "ram" },
            "loadavg_before": load_before,
            "loadavg_after": load_after,
            "generate_s": round3(generate_s),
            "rss_before_kernels_mib": round(base_rss),
            "stages": per_stage,
            "total_s": round3(total_s),
            "peak_rss_mib": round(ends.iter().map(|e| e.2).fold(0.0, f64::max)),
            "checksums": sums,
            "checks": checks,
        }))
    })();
    if let Some(w) = writer {
        w.discard()?;
    }
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string_pretty(&report?)?)?;
    Ok(())
}

fn main() -> Res<()> {
    let a = parse_args()?;
    // Default: one thread per physical core, as the indexer uses.
    rayon::ThreadPoolBuilder::new()
        .num_threads(verne_graph::worker_threads(a.threads.unwrap_or(0)))
        .build_global()?;
    let load_before = loadavg();
    if a.dominance {
        return run_dominance(&a, &load_before);
    }
    if let Some(dir) = &a.write_graph {
        let n = a.synthetic.ok_or("--write-graph needs --synthetic")?;
        let g = synth::generate(n, a.seed, Backing::Heap);
        std::fs::create_dir_all(dir)?;
        for (name, data) in [
            ("degree.u32", &g.degree[..]),
            ("targets.u32", &g.targets[..]),
            ("shallow.u32", &g.shallow[..]),
            ("roots.u32", &g.roots[..]),
        ] {
            let bytes: Vec<u8> = data.iter().flat_map(|x| x.to_le_bytes()).collect();
            std::fs::write(dir.join(name), bytes)?;
        }
        std::fs::write(
            dir.join("meta.json"),
            json!({"synthetic": n, "seed": a.seed}).to_string(),
        )?;
        return Ok(());
    }
    let (input, info) = load(&a)?;
    if a.dfs_only > 0 {
        return dfs_only(&a, &input);
    }
    // Peak RSS from here on covers the input graph and the kernels.
    let base_rss = proc_status("VmRSS:") as f64 / 1024.0;
    reset_peak();

    let mut stages: Vec<(Stage, Instant)> = Vec::new();
    let mut peaks: Vec<f64> = Vec::new();
    let tuning = Tuning {
        prefetch: a.prefetch,
    };
    let t0 = Instant::now();
    let out = pipeline::run(input, a.backing, tuning, &mut |s| {
        if !stages.is_empty() {
            peaks.push(peak_mib());
            reset_peak();
        }
        stages.push((s, Instant::now()));
    })?;
    let total_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut per_stage = serde_json::Map::new();
    for (i, w) in stages.windows(2).enumerate() {
        per_stage.insert(
            w[0].0.name().to_string(),
            json!({
                "ms": round((w[1].1 - w[0].1).as_secs_f64() * 1e3),
                "peak_rss_mib": round(peaks[i]),
            }),
        );
    }
    let load_after = loadavg();
    let checks = if a.check {
        let (d, t, s) = reload(&a)?;
        match check(&out, &d, &t, &s) {
            Ok(v) => v,
            Err(e) => json!(format!("FAILED: {e}")),
        }
    } else {
        json!("skipped")
    };
    let top: Vec<Value> = (0..out.final_to_node.len())
        .filter(|&f| out.dominator[f] == NONE)
        .take(5)
        .map(|f| json!({"node": out.final_to_node[f], "retained": out.retained[f], "subtree": out.subtree[f]}))
        .collect();
    let report = json!({
        "input": info,
        "threads": verne_graph::threads(),
        "huge_pages": a.backing == Backing::HugePages,
        "prefetch": a.prefetch,
        "loadavg_before": load_before,
        "loadavg_after": load_after,
        "rss_before_kernels_mib": round(base_rss),
        "stages": per_stage,
        "total_ms": round(total_ms),
        "peak_rss_mib": round(peaks.iter().copied().fold(0.0, f64::max)),
        "reached": out.dfs.reached,
        "reached_edges": out.dfs.reached_edges,
        "unreached": out.unreached,
        "max_dfs_depth": out.dfs.max_depth,
        "top_level": out.dominator.iter().filter(|&&d| d == NONE).count(),
        "largest_top_level": top,
        "checks": checks,
    });
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

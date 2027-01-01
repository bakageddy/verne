//! Benchmarks for the DataFusion spike. All queries are awaited with `pollster`
//! on the main thread (not a tokio thread) through `SqlService`.
//!
//! ```text
//! bench <data-dir> list                  named queries
//! bench <data-dir> run <name|sql> [runs] EXPLAIN, 1 warm-up + `runs` timed runs (default 3)
//! bench <data-dir> oneshot <sql>         open, run, print, exit (for hyperfine)
//! bench <data-dir> cancel                drop a running query, check the work stops
//! bench <data-dir> spill [sql]           ORDER BY over all rows under a 256 MB pool
//! ```
//! Env: VERNE_THREADS, VERNE_PARTITIONS, VERNE_BATCH, VERNE_BUFFERS=zerocopy|slice|copy, VERNE_MEM (MB), VERNE_SPILL (dir).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use datafusion::arrow::array::{AsArray, RecordBatch};
use datafusion::arrow::datatypes::UInt64Type;
use datafusion::arrow::util::pretty::pretty_format_batches;
use df_spike::Heap;
use df_spike::scan::{BATCHES, BufferMode};
use df_spike::service::{Config, SqlService};
use futures::StreamExt;

fn status(field: &str) -> String {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find(|l| l.starts_with(field))
        .map(|l| l[field.len() + 1..].trim().to_string())
        .unwrap_or_default()
}

/// Peak anonymous RSS (heap, not file-backed mmap pages), sampled every 2 ms.
static PEAK_ANON_KB: AtomicU64 = AtomicU64::new(0);

fn start_anon_sampler() {
    std::thread::spawn(|| loop {
        let kb: u64 = status("RssAnon").trim_end_matches(" kB").trim().parse().unwrap_or(0);
        PEAK_ANON_KB.fetch_max(kb, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(2));
    });
}

fn mem_line() -> String {
    format!(
        "VmHWM={} peakRssAnon~{} kB (sampled) RssFile(now)={}",
        status("VmHWM"),
        PEAK_ANON_KB.load(Ordering::Relaxed),
        status("RssFile")
    )
}

fn env_usize(k: &str) -> Option<usize> {
    std::env::var(k).ok().and_then(|v| v.parse().ok())
}

fn config() -> Config {
    let mut c = Config::default();
    if let Some(t) = env_usize("VERNE_THREADS") {
        c.threads = t;
        c.partitions = t;
    }
    if let Some(p) = env_usize("VERNE_PARTITIONS") {
        c.partitions = p;
    }
    if let Some(b) = env_usize("VERNE_BATCH") {
        c.batch_size = b;
    }
    c.buffers = match std::env::var("VERNE_BUFFERS").as_deref() {
        Ok("copy") => BufferMode::Copy,
        Ok("slice") => BufferMode::Slice,
        _ => BufferMode::ZeroCopy,
    };
    c.memory_limit = env_usize("VERNE_MEM").map(|mb| mb << 20);
    c.spill_dir = std::env::var("VERNE_SPILL").ok().map(PathBuf::from);
    c.sort_spill_reservation = env_usize("VERNE_SORT_RESERVATION_KB").map(|kb| kb << 10);
    c
}

fn meta(dir: &Path) -> HashMap<String, String> {
    let text = std::fs::read_to_string(dir.join("meta.txt")).expect("meta.txt (run gen first)");
    let mut m = HashMap::new();
    for line in text.lines() {
        for kv in line.split_whitespace() {
            if let Some((k, v)) = kv.split_once('=') {
                m.insert(k.to_string(), v.to_string());
            }
        }
    }
    m
}

fn queries(m: &HashMap<String, String>) -> Vec<(&'static str, String)> {
    let g = |k: &str| m[k].clone();
    let a = 20_000_000;
    vec![
        ("histogram", "SELECT class_id, count(*), sum(shallow_size) FROM objects GROUP BY class_id ORDER BY 3 DESC LIMIT 20".into()),
        ("count_common", format!("SELECT count(*) FROM objects WHERE class_id = {}", g("common_class"))),
        ("count_rare", format!("SELECT count(*) FROM objects WHERE class_id = {}", g("rare_class"))),
        ("id_range", format!("SELECT * FROM objects WHERE id BETWEEN {a} AND {}", a + 1000)),
        ("top_retained", "SELECT * FROM objects ORDER BY retained_size DESC LIMIT 50".into()),
        ("dominated_mid", format!(
            "SELECT class_name(class_id), count(*) FROM dominated({}) GROUP BY 1 ORDER BY 2 DESC LIMIT 20", g("mid_subtree_id"))),
        ("dominated_big", format!(
            "SELECT class_name(class_id), count(*) FROM dominated({}) GROUP BY 1 ORDER BY 2 DESC LIMIT 20", g("big_subtree_id"))),
        ("refs_of", format!(
            "SELECT o.class_id, count(*) FROM refs r JOIN objects o ON o.id = r.dst_id WHERE r.src_id = {} GROUP BY 1", g("max_fanout_id"))),
        ("refs_typical", format!(
            "SELECT o.class_id, count(*) FROM refs r JOIN objects o ON o.id = r.dst_id WHERE r.src_id = {} GROUP BY 1", g("typical_id"))),
        ("self_join", format!(
            "SELECT count(*) FROM refs r JOIN objects o ON o.id = r.dst_id WHERE o.class_id = {}", g("common_class"))),
        ("trivial", "SELECT count(*) FROM objects WHERE id = 12345".into()),
    ]
}

fn rows(batches: &[RecordBatch]) -> usize {
    batches.iter().map(|b| b.num_rows()).sum()
}

fn main() -> datafusion::common::Result<()> {
    let start = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(&args[1]);
    let cmd = args.get(2).map(String::as_str).unwrap_or("list");
    let heap = Arc::new(Heap::open(&dir)?);
    let cfg = config();

    match cmd {
        "list" => {
            for (name, sql) in queries(&meta(&dir)) {
                println!("{name:14} {sql}");
            }
        }
        "oneshot" => {
            let svc = SqlService::new(heap, &cfg)?;
            let out = pollster::block_on(svc.query(args[3].clone()))?;
            println!("{}", pretty_format_batches(&out)?);
            eprintln!("start-to-result: {:?}", start.elapsed());
        }
        "run" => {
            start_anon_sampler();
            let arg = &args[3];
            let sql = queries(&meta(&dir)).into_iter().find(|(n, _)| n == arg).map_or(arg.clone(), |(_, s)| s);
            let runs = args.get(4).and_then(|r| r.parse().ok()).unwrap_or(3);
            let svc = SqlService::new(heap, &cfg)?;
            eprintln!("config: {cfg:?}\nsql: {sql}");
            let plan = pollster::block_on(svc.query(format!("EXPLAIN {sql}")))?;
            println!("{}", pretty_format_batches(&plan)?);
            let mut times = vec![];
            let mut out = vec![];
            for i in 0..=runs {
                let t = Instant::now();
                out = pollster::block_on(svc.query(sql.clone()))?;
                let el = t.elapsed();
                if i > 0 {
                    times.push(el);
                }
                eprintln!("run {i}{}: {el:.2?}, {} rows", if i == 0 { " (warm-up)" } else { "" }, rows(&out));
            }
            let shown: Vec<RecordBatch> = out.iter().map(|b| b.slice(0, b.num_rows().min(8))).take(1).collect();
            println!("{}", pretty_format_batches(&shown)?);
            times.sort();
            println!(
                "RESULT {arg}: median={:.2}ms min={:.2}ms max={:.2}ms rows={} {}",
                times[times.len() / 2].as_secs_f64() * 1e3,
                times[0].as_secs_f64() * 1e3,
                times[times.len() - 1].as_secs_f64() * 1e3,
                rows(&out),
                mem_line()
            );
        }
        "cancel" => cancel(heap, &cfg, &meta(&dir))?,
        "spill" => {
            start_anon_sampler();
            let mut cfg = cfg;
            cfg.memory_limit = Some(cfg.memory_limit.unwrap_or(256 << 20));
            cfg.spill_dir = Some(cfg.spill_dir.unwrap_or_else(|| dir.join("../spill")));
            let sql = args.get(3).cloned().unwrap_or("SELECT * FROM objects ORDER BY retained_size DESC".into());
            let svc = SqlService::new(heap, &cfg)?;
            eprintln!("config: {cfg:?}\nsql: {sql}");
            let t = Instant::now();
            let mut stream = svc.query_stream(sql);
            let (mut n, mut prev, mut sorted, mut first) = (0usize, u64::MAX, true, None);
            let mut peak_spill = 0u64;
            while let Some(b) = pollster::block_on(stream.next()) {
                let b = b?;
                if first.is_none() {
                    first = Some(t.elapsed());
                }
                n += b.num_rows();
                if let Some(col) = b.column_by_name("retained_size") {
                    let col = col.as_primitive::<UInt64Type>();
                    for i in 0..col.len() {
                        sorted &= col.value(i) <= prev;
                        prev = col.value(i);
                    }
                }
                peak_spill = peak_spill.max(svc.ctx().runtime_env().disk_manager.used_disk_space());
            }
            println!(
                "RESULT spill: total={:.1}s first_batch={:.1}s rows={n} sorted_desc={sorted} spill_in_use_peak_seen={}MB {}",
                t.elapsed().as_secs_f64(),
                first.unwrap_or_default().as_secs_f64(),
                peak_spill >> 20,
                mem_line()
            );
        }
        other => panic!("unknown command {other}"),
    }
    Ok(())
}

fn cpu_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s.rsplit_once(')').map(|(_, r)| r).unwrap_or("").split_whitespace().collect();
    f.get(11).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0)
}

/// Start a long two-hop join on `futures::executor`, drop it after 300 ms,
/// then check that scans stop producing batches and CPU use drops to ~0.
fn cancel(heap: Arc<Heap>, cfg: &Config, m: &HashMap<String, String>) -> datafusion::common::Result<()> {
    let svc = SqlService::new(heap, cfg)?;
    let _ = m;
    // two-hop join over all 145M edges: runs for many seconds if not cancelled
    let sql = "SELECT count(*) FROM refs a JOIN refs b ON a.dst_id = b.src_id".to_string();
    let (tx, rx) = futures::channel::oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let _ = tx.send(());
    });
    let t = Instant::now();
    let fut = svc.query(sql);
    match futures::executor::block_on(futures::future::select(fut, rx)) {
        futures::future::Either::Left((r, _)) => println!("query finished before cancel: {:?}", r.map(|b| rows(&b))),
        futures::future::Either::Right((_, fut)) => {
            let b0 = BATCHES.load(Ordering::Relaxed);
            drop(fut);
            let dropped_at = t.elapsed();
            std::thread::sleep(Duration::from_millis(50));
            let b1 = BATCHES.load(Ordering::Relaxed);
            // time until the process is quiet: a 100 ms window with <= 1 CPU tick
            let mut prev = cpu_ticks();
            let mut quiet = None;
            let mut spent = 0;
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(100));
                let now = cpu_ticks();
                if now - prev <= 1 {
                    quiet = Some(t.elapsed() - dropped_at);
                    break;
                }
                spent += now - prev;
                prev = now;
            }
            let b2 = BATCHES.load(Ordering::Relaxed);
            println!(
                "RESULT cancel: dropped at {dropped_at:.0?} after {b0} scan batches; +{} batches in the next 50 ms, \
                 +{} more until quiet; quiet {:.0?} after the drop; CPU spent after drop ~{} ms",
                b1 - b0,
                b2 - b1,
                quiet,
                spent * 10
            );
        }
    }
    // the service (and its runtime) still works afterwards
    let after = pollster::block_on(svc.query("SELECT count(*) FROM objects WHERE id < 10"))?;
    println!("after cancel, a new query returns {} row(s)", rows(&after));
    Ok(())
}

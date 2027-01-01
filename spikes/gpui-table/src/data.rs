//! Synthetic data: a class-name pool, a 46M-row histogram-like source, and the
//! async page cache that sits between a slow `RowSource` and the table widget.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::*;

use crate::vtable::{ColumnSpec, TableModel, VTable};

pub const TABLE_ROWS: u64 = 46_235_721;
pub const CLASS_POOL: usize = 27_000;
pub const PAGE: u64 = 64;
pub const FETCH_DELAY: Duration = Duration::from_millis(5);

/// splitmix64: deterministic "random" numbers from an index.
pub fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// ~27k synthetic class names. This is the only up-front allocation (it stands
/// in for the engine's class table); nothing is allocated per row.
pub struct ClassPool(Vec<SharedString>);

impl ClassPool {
    pub fn new() -> Self {
        const PKGS: [&str; 8] = ["com.acme.billing", "org.apache.catalina", "java.util", "io.netty.buffer",
            "com.fasterxml.jackson", "sun.nio.ch", "jdk.internal.loader", "com.example.desk.core"];
        const NOUNS: [&str; 12] = ["Session", "Request", "Buffer", "Entry", "Node", "Cache", "Handler",
            "Context", "Record", "Segment", "Ticket", "Listener"];
        let names = (0..CLASS_POOL)
            .map(|i| {
                let h = mix(i as u64);
                let pkg = PKGS[(h % 8) as usize];
                let noun = NOUNS[((h >> 8) % 12) as usize];
                let arr = if h >> 40 & 7 == 0 { "[]" } else { "" };
                format!("{pkg}.p{}.{noun}{i}{arr}", (h >> 16) % 97).into()
            })
            .collect();
        Self(names)
    }
    pub fn get(&self, key: u64) -> SharedString {
        self.0[(mix(key) % self.0.len() as u64) as usize].clone()
    }
}

pub const TOTAL_HEAP: f64 = 2_700_000_000.0;

pub fn table_columns() -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::new("Object id", 150., false),
        ColumnSpec::new("Class name", 420., false),
        ColumnSpec::new("Shallow", 110., true),
        ColumnSpec::new("Retained", 140., true),
        ColumnSpec::new("%", 80., true),
    ]
}

/// Cells of logical row `i` (after sorting), computed from the index alone.
pub fn table_row(classes: &ClassPool, i: u64) -> Vec<SharedString> {
    let h = mix(i);
    let shallow = 16 + (h % 64) * 8;
    let retained = (2_000_000_000 / (i + 1)).max(shallow);
    vec![
        format!("0x{:012x}", 0x7f00_0000_0000u64 + i * 24).into(),
        classes.get(i),
        group_digits(shallow).into(),
        group_digits(retained).into(),
        format!("{:.4}%", retained as f64 * 100.0 / TOTAL_HEAP).into(),
    ]
}

pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What the engine would expose to the UI for a flat, sortable result.
pub trait RowSource: Send + Sync + 'static {
    fn row_count(&self) -> u64;
    fn columns(&self) -> Vec<ColumnSpec>;
    /// Blocking fetch of rows `rows` in the given order. Called on GPUI's
    /// background executor, never on the UI thread.
    fn fetch(&self, rows: Range<u64>, sort: Option<(usize, bool)>) -> Vec<Vec<SharedString>>;
}

/// The synthetic 46M-row source with a simulated 5 ms engine delay.
pub struct SlowSource {
    pub classes: Arc<ClassPool>,
    pub delay: Duration,
}

impl RowSource for SlowSource {
    fn row_count(&self) -> u64 {
        TABLE_ROWS
    }
    fn columns(&self) -> Vec<ColumnSpec> {
        table_columns()
    }
    fn fetch(&self, rows: Range<u64>, sort: Option<(usize, bool)>) -> Vec<Vec<SharedString>> {
        std::thread::sleep(self.delay);
        // "Sorting" is the engine's job: here ascending order of any column is
        // just the reverse of the natural (retained-descending) order.
        let reversed = matches!(sort, Some((_, false)));
        rows.map(|r| table_row(&self.classes, if reversed { TABLE_ROWS - 1 - r } else { r }))
            .collect()
    }
}

#[derive(Default, Debug, Clone)]
pub struct FetchStats {
    pub requested: u64,
    pub cancelled_before_start: u64,
    pub stale_dropped: u64,
    pub applied: u64,
    pub latency_ms_sum: f64,
    pub latency_ms_max: f64,
}

/// Page cache: turns "rows X..Y are visible" into background page fetches and
/// answers `cell()` synchronously with `None` (placeholder) until a page lands.
pub struct PagedModel {
    src: Arc<dyn RowSource>,
    columns: Vec<ColumnSpec>,
    pages: HashMap<u64, Vec<Vec<SharedString>>>,
    inflight: HashMap<u64, Arc<AtomicBool>>, // page -> cancel flag
    wanted: Range<u64>,                        // pages currently wanted
    sort: Option<(usize, bool)>,
    generation: u64,
    pub stats: FetchStats,
}

impl PagedModel {
    pub fn new(src: Arc<dyn RowSource>) -> Self {
        Self {
            columns: src.columns(),
            src,
            pages: HashMap::new(),
            inflight: HashMap::new(),
            wanted: 0..0,
            sort: None,
            generation: 0,
            stats: FetchStats::default(),
        }
    }

    pub fn cached_pages(&self) -> usize {
        self.pages.len()
    }

    fn page_arrived(
        &mut self,
        page: u64,
        generation: u64,
        rows: Option<Vec<Vec<SharedString>>>,
        started: Instant,
        cx: &mut Context<VTable<Self>>,
    ) {
        let Some(rows) = rows else { return }; // cancelled before it ran
        self.inflight.remove(&page);
        if generation != self.generation || !self.wanted.contains(&page) {
            self.stats.stale_dropped += 1;
            return;
        }
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        self.stats.applied += 1;
        self.stats.latency_ms_sum += ms;
        self.stats.latency_ms_max = self.stats.latency_ms_max.max(ms);
        self.pages.insert(page, rows);
        cx.notify();
    }
}

impl TableModel for PagedModel {
    fn columns(&self) -> Vec<ColumnSpec> {
        self.columns.clone()
    }
    fn row_count(&self) -> u64 {
        self.src.row_count()
    }
    fn cell(&self, row: u64, col: usize) -> Option<SharedString> {
        let page = self.pages.get(&(row / PAGE))?;
        page.get((row % PAGE) as usize)?.get(col).cloned()
    }

    fn rows_needed(&mut self, rows: Range<u64>, cx: &mut Context<VTable<Self>>) {
        let count = self.src.row_count();
        let first = rows.start.saturating_sub(PAGE) / PAGE;
        let last = (rows.end + PAGE).min(count.max(1) - 1) / PAGE;
        let wanted = first..last + 1;
        if wanted == self.wanted {
            return;
        }
        self.wanted = wanted.clone();
        // Cancel fetches that have not started and are no longer wanted.
        self.inflight.retain(|page, cancel| {
            let keep = wanted.contains(page);
            if !keep {
                cancel.store(true, Ordering::Relaxed);
            }
            keep
        });
        // Keep a small ring of pages around the viewport (bounded memory).
        let keep = wanted.start.saturating_sub(16)..wanted.end + 16;
        self.pages.retain(|page, _| keep.contains(page));

        for page in wanted {
            if self.pages.contains_key(&page) || self.inflight.contains_key(&page) {
                continue;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            self.inflight.insert(page, cancel.clone());
            self.stats.requested += 1;
            let (src, sort, generation) = (self.src.clone(), self.sort, self.generation);
            let range = page * PAGE..((page + 1) * PAGE).min(count);
            let started = Instant::now();
            cx.spawn(async move |this, cx| {
                let rows = cx
                    .background_executor()
                    .spawn(async move {
                        (!cancel.load(Ordering::Relaxed)).then(|| src.fetch(range, sort))
                    })
                    .await;
                let _ = this.update(cx, |table, cx| {
                    if rows.is_none() {
                        table.model.stats.cancelled_before_start += 1;
                    }
                    table.model.page_arrived(page, generation, rows, started, cx)
                });
            })
            .detach();
        }
    }

    fn sort_requested(&mut self, col: usize, descending: bool) {
        // The table only reports the request; the "engine" re-sorts and we
        // refetch. Everything cached or in flight is now stale.
        self.sort = Some((col, descending));
        self.generation += 1;
        self.pages.clear();
        self.wanted = 0..0;
        for cancel in self.inflight.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.inflight.clear();
    }
}

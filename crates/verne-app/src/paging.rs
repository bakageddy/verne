//! Page bookkeeping for a table whose rows are fetched in the background: which pages to ask
//! for, which requests to cancel, and which arrivals are stale. No GPUI here; the widget glue in
//! the paged table model starts the fetches this module asks for.
//!
//! A page is `page_rows` consecutive rows. The cache keeps the pages around the viewport and
//! drops the rest, so its size is bounded by the viewport, not by the row count.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Pages kept on each side of the wanted range (for scrolling back without a refetch).
const KEEP_AROUND: u64 = 8;

/// A fetch to start: rows `rows` of page `page`, valid for `generation`.
#[derive(Debug)]
pub(crate) struct PageRequest {
    pub page: u64,
    pub rows: Range<u64>,
    pub generation: u64,
    /// Set when the page is no longer wanted; a fetch that has not started yet skips its work.
    pub cancel: Arc<AtomicBool>,
}

/// Counters for the self-check and the status line.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FetchStats {
    pub requested: u64,
    pub cancelled: u64,
    pub stale_dropped: u64,
    pub applied: u64,
}

#[derive(Debug)]
pub(crate) struct PageCache<R> {
    page_rows: u64,
    pages: HashMap<u64, Vec<R>>,
    inflight: HashMap<u64, Arc<AtomicBool>>,
    wanted: Range<u64>,
    generation: u64,
    pub stats: FetchStats,
}

impl<R> PageCache<R> {
    pub(crate) fn new(page_rows: u64) -> Self {
        Self {
            page_rows: page_rows.max(1),
            pages: HashMap::new(),
            inflight: HashMap::new(),
            wanted: 0..0,
            generation: 0,
            stats: FetchStats::default(),
        }
    }

    pub(crate) fn cached_pages(&self) -> usize {
        self.pages.len()
    }

    /// The row, if its page has arrived.
    pub(crate) fn get(&self, row: u64) -> Option<&R> {
        let page = self.pages.get(&(row / self.page_rows))?;
        page.get(usize::try_from(row % self.page_rows).ok()?)
    }

    /// Rows `rows` (of `count`) are about to be drawn: returns the fetches to start. The wanted
    /// range is the visible pages plus one page on each side.
    pub(crate) fn want(&mut self, rows: Range<u64>, count: u64) -> Vec<PageRequest> {
        if count == 0 {
            self.wanted = 0..0;
            return Vec::new();
        }
        let first = rows.start.saturating_sub(self.page_rows) / self.page_rows;
        let last = rows.end.saturating_add(self.page_rows).min(count - 1) / self.page_rows;
        let wanted = first..last + 1;
        if wanted == self.wanted {
            return Vec::new();
        }
        self.wanted = wanted.clone();
        let stats = &mut self.stats;
        self.inflight.retain(|page, cancel| {
            let keep = wanted.contains(page);
            if !keep {
                cancel.store(true, Ordering::Relaxed);
                stats.cancelled += 1;
            }
            keep
        });
        let keep = wanted.start.saturating_sub(KEEP_AROUND)..wanted.end + KEEP_AROUND;
        self.pages.retain(|page, _| keep.contains(page));
        let mut out = Vec::new();
        for page in wanted {
            if self.pages.contains_key(&page) || self.inflight.contains_key(&page) {
                continue;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            self.inflight.insert(page, cancel.clone());
            self.stats.requested += 1;
            let start = page * self.page_rows;
            out.push(PageRequest {
                page,
                rows: start..(start + self.page_rows).min(count),
                generation: self.generation,
                cancel,
            });
        }
        out
    }

    /// A fetch finished (`None`: it was cancelled before it ran). Returns whether the rows were
    /// kept; rows of an old generation or of a page scrolled away are dropped.
    pub(crate) fn arrived(&mut self, page: u64, generation: u64, rows: Option<Vec<R>>) -> bool {
        if generation != self.generation {
            self.stats.stale_dropped += 1;
            return false;
        }
        self.inflight.remove(&page);
        let Some(rows) = rows else { return false };
        if !self.wanted.contains(&page) {
            self.stats.stale_dropped += 1;
            return false;
        }
        self.stats.applied += 1;
        self.pages.insert(page, rows);
        true
    }

    /// The rows changed (new sort, filter or data): everything cached or in flight is stale.
    pub(crate) fn reset(&mut self) {
        self.generation += 1;
        self.pages.clear();
        self.wanted = 0..0;
        for cancel in self.inflight.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.inflight.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(c: &mut PageCache<u64>, reqs: Vec<PageRequest>) {
        for r in reqs {
            let rows = r.rows.clone().collect();
            assert!(c.arrived(r.page, r.generation, Some(rows)));
        }
    }

    #[test]
    fn asks_for_visible_pages_plus_one_each_side() {
        let mut c = PageCache::<u64>::new(64);
        let reqs = c.want(1000..1030, 1_000_000);
        let pages: Vec<u64> = reqs.iter().map(|r| r.page).collect();
        assert_eq!(pages, vec![14, 15, 16, 17]);
        assert!(c.get(1000).is_none(), "placeholder until the page lands");
        fill(&mut c, reqs);
        assert_eq!(c.get(1000), Some(&1000));
        assert!(c.want(1000..1030, 1_000_000).is_empty(), "nothing new");
    }

    #[test]
    fn last_page_is_short() {
        let mut c = PageCache::<u64>::new(64);
        let reqs = c.want(90..100, 100);
        assert_eq!(reqs.last().map(|r| r.rows.clone()), Some(64..100));
    }

    #[test]
    fn scrolled_away_pages_are_cancelled_and_dropped() {
        let mut c = PageCache::<u64>::new(64);
        let old = c.want(0..30, 1_000_000);
        let new = c.want(500_000..500_030, 1_000_000);
        assert!(old.iter().all(|r| r.cancel.load(Ordering::Relaxed)));
        assert!(new.iter().all(|r| !r.cancel.load(Ordering::Relaxed)));
        for r in old {
            assert!(!c.arrived(r.page, r.generation, Some(vec![0; 64])));
        }
        assert_eq!(c.stats.stale_dropped, 2);
        fill(&mut c, new);
        assert_eq!(c.get(500_001), Some(&500_001));
    }

    #[test]
    fn reset_drops_everything_of_the_old_generation() {
        let mut c = PageCache::<u64>::new(64);
        let reqs = c.want(0..30, 1000);
        c.reset();
        for r in reqs {
            assert!(!c.arrived(r.page, r.generation, Some(vec![0; 64])));
        }
        assert!(c.get(0).is_none());
        let again = c.want(0..30, 1000);
        assert_eq!(again.len(), 2);
        assert_eq!(again[0].generation, 1);
    }

    #[test]
    fn cache_size_is_bounded_by_the_viewport() {
        let mut c = PageCache::<u64>::new(64);
        for step in 0..1000u64 {
            let start = step * 6400;
            let reqs = c.want(start..start + 30, 46_000_000);
            fill(&mut c, reqs);
        }
        assert!(c.cached_pages() <= 4 + 2 * 8, "{}", c.cached_pages());
    }
}

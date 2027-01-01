//! A [`TableModel`] over a [`RowSource`] whose pages are fetched (and formatted) on the
//! background executor. Until a page arrives its rows draw as placeholders; pages scrolled away
//! are cancelled or dropped, and replacing the source (a new sort or filter) makes everything in
//! flight stale. The bookkeeping is [`PageCache`], tested without a window.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_kit::{Context, SharedString};

use crate::paging::{FetchStats, PageCache};
use crate::platform;
use crate::ui::vtable::{ColumnSpec, Row, RowKey, TableModel, Target, VTable};

/// Rows per page.
pub(crate) const PAGE_ROWS: u64 = 64;

/// A flat result the table pages through. Implementations borrow the index (behind an `Arc`)
/// and format only the rows asked for.
pub(crate) trait RowSource: Send + Sync + 'static {
    fn columns(&self) -> Vec<ColumnSpec>;
    fn row_count(&self) -> u64;
    /// Formats rows `rows`. Runs on the background executor, never on the UI thread.
    fn fetch(&self, rows: Range<u64>) -> Vec<Row>;
    /// A stable id of the row (kept across sorts and filters).
    fn row_key(&self, row: u64) -> Option<u32>;
    fn row_of_key(&self, key: u32) -> Option<u64>;
    /// The object row `row` stands for.
    fn target(&self, _row: u64) -> Option<Target> {
        None
    }
}

pub(crate) struct PagedModel<S: RowSource> {
    src: Arc<S>,
    cache: PageCache<Row>,
}

impl<S: RowSource> PagedModel<S> {
    pub(crate) fn new(src: Arc<S>) -> Self {
        Self {
            src,
            cache: PageCache::new(PAGE_ROWS),
        }
    }

    pub(crate) fn source(&self) -> &Arc<S> {
        &self.src
    }

    /// Replaces the rows (use inside [`VTable::mutate`]).
    pub(crate) fn set_source(&mut self, src: Arc<S>) {
        self.src = src;
        self.cache.reset();
    }

    pub(crate) fn stats(&self) -> FetchStats {
        self.cache.stats
    }

    pub(crate) fn cached_pages(&self) -> usize {
        self.cache.cached_pages()
    }
}

impl<S: RowSource> TableModel for PagedModel<S> {
    fn columns(&self) -> Vec<ColumnSpec> {
        self.src.columns()
    }

    fn row_count(&self) -> u64 {
        self.src.row_count()
    }

    fn cells(&self, row: u64) -> Option<&[SharedString]> {
        self.cache.get(row).map(|r| &r[..])
    }

    fn kind(&self, row: u64) -> Option<crate::ui::style::Kind> {
        self.cache.get(row)?.kind
    }

    fn rows_needed(&mut self, rows: Range<u64>, cx: &mut Context<VTable<Self>>) {
        let count = self.src.row_count();
        for req in self.cache.want(rows, count) {
            let src = self.src.clone();
            let work = platform::background(cx, move || {
                (!req.cancel.load(Ordering::Relaxed)).then(|| src.fetch(req.rows))
            });
            let (page, generation) = (req.page, req.generation);
            cx.spawn(async move |this, cx| {
                let rows = work.await;
                let _ = this.update(cx, |table, cx| {
                    if table.model.cache.arrived(page, generation, rows) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn row_key(&self, row: u64) -> Option<RowKey> {
        self.src.row_key(row).map(|k| vec![k])
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        match key {
            [k] => self.src.row_of_key(*k),
            _ => None,
        }
    }

    fn target(&self, row: u64) -> Option<Target> {
        self.src.target(row)
    }

    fn reformat(&mut self) {
        self.cache.reset();
    }
}

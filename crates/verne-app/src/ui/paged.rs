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
use crate::ui::vtable::{
    Anchor, ColumnSpec, Row, RowKey, SortKey, TableEvent, TableModel, Target, VTable,
};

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
    /// Whether column `col` sorts ([`TableModel::sortable`]).
    fn sortable(&self, _col: usize) -> bool {
        false
    }
    /// The order the rows are in ([`TableModel::sort_order`]).
    fn sort_order(&self) -> Option<(usize, bool)> {
        None
    }
    /// Row `row`'s key in column `col` ([`TableModel::sort_key`]).
    fn sort_key(&self, _row: u64, _col: usize) -> Option<SortKey> {
        None
    }
    /// Whether the table's owner sorts (it builds the rows again: [`TableEvent::Sort`]).
    fn owner_sorts(&self) -> bool {
        false
    }
    /// The same rows ordered by `col` (on the background executor). Called only for a
    /// column that sorts, when the owner does not sort.
    fn sorted_by(&self, _col: usize, _descending: bool) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
}

pub(crate) struct PagedModel<S: RowSource> {
    src: Arc<S>,
    cache: PageCache<Row>,
    /// Bumped by each sort asked for: only the last one's rows replace the source.
    sort_gen: u64,
    /// A sort running in the background.
    sorting: bool,
}

impl<S: RowSource> PagedModel<S> {
    pub(crate) fn new(src: Arc<S>) -> Self {
        Self {
            src,
            cache: PageCache::new(PAGE_ROWS),
            sort_gen: 0,
            sorting: false,
        }
    }

    pub(crate) fn source(&self) -> &Arc<S> {
        &self.src
    }

    /// Replaces the rows (use inside [`VTable::mutate`]); a sort in flight is dropped.
    pub(crate) fn set_source(&mut self, src: Arc<S>) {
        self.src = src;
        self.cache.reset();
        self.sort_gen += 1;
        self.sorting = false;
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

    fn sortable(&self, col: usize) -> bool {
        self.src.sortable(col)
    }

    fn sort_order(&self) -> Option<(usize, bool)> {
        self.src.sort_order()
    }

    fn sort_key(&self, row: u64, col: usize) -> Option<SortKey> {
        self.src.sort_key(row, col)
    }

    fn busy(&self) -> Option<SharedString> {
        self.sorting.then(|| "Sorting the rows".into())
    }

    /// Sorts in the background; the rows on screen stay until the sorted ones replace them.
    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        if self.src.owner_sorts() {
            return false;
        }
        self.sort_gen += 1;
        let generation = self.sort_gen;
        self.sorting = true;
        cx.emit(TableEvent::Busy);
        let src = self.src.clone();
        let work = platform::background(cx, move || src.sorted_by(col, descending));
        cx.spawn(async move |this, cx| {
            let sorted = work.await;
            let _ = this.update(cx, |table, cx| {
                if table.model.sort_gen != generation {
                    return;
                }
                table.model.sorting = false;
                if let Some(s) = sorted {
                    table.mutate(Anchor::Top, cx, |m, _| m.set_source(Arc::new(s)));
                }
                cx.emit(TableEvent::Busy);
                cx.notify();
            });
        })
        .detach();
        true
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

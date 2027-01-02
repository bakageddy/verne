//! A [`TableModel`] over a [`RowSource`] whose pages are fetched (and formatted) on the
//! background executor. Until a page arrives its rows draw as placeholders; pages scrolled away
//! are cancelled or dropped, and replacing the source (a new sort or filter) makes everything in
//! flight stale. The bookkeeping is [`PageCache`], tested without a window.
//!
//! The rows are a [`Src`]: a source in this process, whose pages are formatted on the
//! background executor, or rows open on a server, whose pages are fetched (two at a time) with
//! their keys and targets.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_kit::{Context, SharedString, Task};

use crate::data::Src;
use crate::paging::{FetchStats, PageCache, PageRequest};
use crate::platform;
use crate::remote::proto::PageRow;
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
    /// The columns of row `row` whose cells are drawn dimmed ([`TableModel::faint`]).
    fn faint(&self, _row: u64) -> Vec<u32> {
        Vec::new()
    }
    /// Whether the rows come in a defined order, so another run of the same source (a remote
    /// copy) has them row for row: only then are its pages compared with this one's.
    #[cfg(not(target_family = "wasm"))]
    fn ordered(&self) -> bool {
        true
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

/// Page requests of one remote model sent at once; the others wait in the model.
pub(crate) const REMOTE_IN_FLIGHT: usize = 2;

pub(crate) struct PagedModel<S: RowSource> {
    src: Src<S>,
    /// Pages with each row's key and target (read from the source for direct rows).
    cache: PageCache<PageRow>,
    /// Bumped by each sort asked for: only the last one's rows replace the source.
    sort_gen: u64,
    /// A sort running in the background.
    sorting: bool,
    /// Remote page requests waiting for one of the [`REMOTE_IN_FLIGHT`] slots.
    queued: VecDeque<PageRequest>,
    /// Remote page requests sent and not answered yet.
    in_flight: usize,
    /// Bumped by each [`VTable::replace`]: only the last one's rows replace the source.
    replace_gen: u64,
    /// The rows of the keys [`VTable::replace`] looked up in remote rows.
    found: Vec<(u32, Option<u64>)>,
    /// A [`VTable::replace`] looking up keys before it swaps the rows in.
    replacing: bool,
}

impl<S: RowSource> PagedModel<S> {
    pub(crate) fn over(src: Src<S>) -> Self {
        Self {
            src,
            cache: PageCache::new(PAGE_ROWS),
            sort_gen: 0,
            sorting: false,
            queued: VecDeque::new(),
            in_flight: 0,
            replace_gen: 0,
            found: Vec::new(),
            replacing: false,
        }
    }

    /// The rows in this process: the direct source, or the remote rows' twin (natively).
    ///
    /// # Panics
    ///
    /// With [`Src::Pending`] rows, or remote rows on wasm (no twin there): for the self-check
    /// and the views that do not read through [`crate::data::Data`] yet, which have direct
    /// rows.
    pub(crate) fn source(&self) -> &Arc<S> {
        match &self.src {
            Src::Direct(s) => s,
            #[cfg(not(target_family = "wasm"))]
            Src::Remote { twin, .. } => twin,
            #[cfg(target_family = "wasm")]
            Src::Remote { .. } => panic!("PagedModel::source: remote rows have no direct twin"),
            Src::Pending(_) => panic!("PagedModel::source: the rows have not arrived yet"),
        }
    }

    pub(crate) fn src(&self) -> &Src<S> {
        &self.src
    }

    /// Replaces the rows (use inside [`VTable::mutate`]); a sort in flight and pages waiting
    /// are dropped.
    pub(crate) fn set_src(&mut self, src: Src<S>) {
        self.src = src;
        self.cache.reset();
        self.sort_gen += 1;
        self.sorting = false;
        self.queued.clear();
        self.found.clear();
    }

    /// Sends waiting remote page requests while a slot is free, skipping those cancelled.
    fn send_queued(&mut self, cx: &mut Context<VTable<Self>>) {
        let Src::Remote {
            rows,
            #[cfg(not(target_family = "wasm"))]
            twin,
        } = &self.src
        else {
            return;
        };
        while self.in_flight < REMOTE_IN_FLIGHT {
            let Some(req) = self.queued.pop_front() else {
                return;
            };
            if req.cancel.load(Ordering::Relaxed) {
                continue;
            }
            let fetch = rows.fetch(req.rows.clone());
            #[cfg(not(target_family = "wasm"))]
            let (twin, range) = (Arc::clone(twin), req.rows);
            let work = cx.background_executor().spawn(async move {
                let page = fetch.await.ok();
                #[cfg(not(target_family = "wasm"))]
                if let Some(page) = &page
                    && twin.ordered()
                {
                    crate::data::count_page(same_page(&*twin, range, page));
                }
                page
            });
            self.in_flight += 1;
            let (page, generation) = (req.page, req.generation);
            cx.spawn(async move |this, cx| {
                let rows = work.await;
                let _ = this.update(cx, |table, cx| {
                    let m = &mut table.model;
                    m.in_flight -= 1;
                    // A failed fetch leaves the rows as placeholders.
                    let arrived = m.cache.arrived(page, generation, rows);
                    m.send_queued(cx);
                    if arrived {
                        table.report_selected(cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(crate) fn stats(&self) -> FetchStats {
        self.cache.stats
    }

    pub(crate) fn cached_pages(&self) -> usize {
        self.cache.cached_pages()
    }
}

/// Whether a remote page matches the same rows of its direct twin.
#[cfg(not(target_family = "wasm"))]
fn same_page<S: RowSource>(twin: &S, rows: Range<u64>, page: &[PageRow]) -> bool {
    let direct = twin.fetch(rows.clone());
    direct.len() == page.len()
        && direct.iter().zip(page).zip(rows).all(|((d, p), i)| {
            d.cells == p.row.cells
                && d.kind == p.row.kind
                && twin.row_key(i) == p.key
                && twin.target(i) == p.target
                && twin.faint(i) == p.faint
        })
}

impl<S: RowSource> VTable<PagedModel<S>> {
    /// Replaces the rows keeping the selection and the view on the same rows (by key). Remote
    /// rows are asked for the rows of the top and the selected row's keys first; a newer
    /// call supersedes one still asking.
    pub(crate) fn replace(&mut self, anchor: Anchor, src: Src<S>, cx: &mut Context<Self>) {
        self.model.replace_gen += 1;
        let Src::Remote { rows, .. } = &src else {
            self.mutate(anchor, cx, |m, _| m.set_src(src));
            self.set_replacing(false, cx);
            return;
        };
        let generation = self.model.replace_gen;
        let keys: Vec<u32> = [Some(self.scroll.first), self.selected]
            .into_iter()
            .flatten()
            .filter_map(|r| self.model.row_key(r))
            .flatten()
            .collect();
        let lookups: Vec<_> = keys.iter().map(|&k| rows.row_of_key(k)).collect();
        self.set_replacing(true, cx);
        cx.spawn(async move |this, cx| {
            let mut found = Vec::with_capacity(keys.len());
            for (key, lookup) in keys.into_iter().zip(lookups) {
                found.push((key, lookup.await.ok().flatten()));
            }
            let _ = this.update(cx, |table, cx| {
                if table.model.replace_gen == generation {
                    table.mutate(anchor, cx, |m, _| {
                        m.set_src(src);
                        m.found = found;
                    });
                    table.set_replacing(false, cx);
                }
            });
        })
        .detach();
    }

    /// Marks a [`Self::replace`] looking up keys, or done ([`TableEvent::Busy`] on a change).
    fn set_replacing(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.model.replacing != on {
            self.model.replacing = on;
            cx.emit(TableEvent::Busy);
            cx.notify();
        }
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
        self.cache.get(row).map(|r| &r.row[..])
    }

    fn kind(&self, row: u64) -> Option<crate::ui::style::Kind> {
        self.cache.get(row)?.row.kind
    }

    fn faint(&self, row: u64, col: usize) -> bool {
        let Ok(col) = u32::try_from(col) else {
            return false;
        };
        self.cache.get(row).is_some_and(|r| r.faint.contains(&col))
    }

    fn rows_needed(&mut self, rows: Range<u64>, cx: &mut Context<VTable<Self>>) {
        let count = self.src.row_count();
        let reqs = self.cache.want(rows, count);
        let Src::Direct(src) = &self.src else {
            self.queued.extend(reqs);
            self.send_queued(cx);
            return;
        };
        for req in reqs {
            let src = src.clone();
            let work = platform::background(cx, move || {
                (!req.cancel.load(Ordering::Relaxed)).then(|| {
                    src.fetch(req.rows.clone())
                        .into_iter()
                        .zip(req.rows)
                        .map(|(row, i)| PageRow {
                            row,
                            key: None,
                            target: None,
                            faint: src.faint(i),
                        })
                        .collect()
                })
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
        match &self.src {
            Src::Direct(s) => s.sort_key(row, col),
            #[cfg(not(target_family = "wasm"))]
            Src::Remote { twin, .. } => twin.sort_key(row, col),
            #[cfg(target_family = "wasm")]
            Src::Remote { .. } => None,
            Src::Pending(_) => None,
        }
    }

    fn busy(&self) -> Option<SharedString> {
        if self.sorting {
            Some("Sorting the rows".into())
        } else {
            self.replacing.then(|| "Reading the rows".into())
        }
    }

    /// Sorts in the background; the rows on screen stay until the sorted ones replace them.
    fn sort_by(&mut self, col: usize, descending: bool, cx: &mut Context<VTable<Self>>) -> bool {
        if self.src.owner_sorts() {
            return false;
        }
        let work: Task<Option<Src<S>>> = match &self.src {
            Src::Direct(src) => {
                let src = src.clone();
                platform::background(cx, move || {
                    src.sorted_by(col, descending)
                        .map(|s| Src::Direct(Arc::new(s)))
                })
            }
            Src::Remote {
                rows,
                #[cfg(not(target_family = "wasm"))]
                twin,
            } => {
                let sorted = rows.sorted(col, descending);
                #[cfg(not(target_family = "wasm"))]
                let twin = twin.clone();
                cx.background_executor().spawn(async move {
                    let rows = Arc::new(sorted.await.ok()?);
                    Some(Src::Remote {
                        rows,
                        #[cfg(not(target_family = "wasm"))]
                        twin: Arc::new(twin.sorted_by(col, descending)?),
                    })
                })
            }
            Src::Pending(_) => return false,
        };
        self.sort_gen += 1;
        let generation = self.sort_gen;
        self.sorting = true;
        cx.emit(TableEvent::Busy);
        cx.spawn(async move |this, cx| {
            let sorted = work.await;
            let _ = this.update(cx, |table, cx| {
                if table.model.sort_gen != generation {
                    return;
                }
                table.model.sorting = false;
                if let Some(s) = sorted {
                    table.replace(Anchor::Top, s, cx);
                }
                cx.emit(TableEvent::Busy);
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn row_key(&self, row: u64) -> Option<RowKey> {
        match &self.src {
            Src::Direct(s) => s.row_key(row),
            Src::Remote { .. } => self.cache.get(row)?.key,
            Src::Pending(_) => None,
        }
        .map(|k| vec![k])
    }

    fn row_of_key(&self, key: &[u32]) -> Option<u64> {
        let [k] = key else { return None };
        match &self.src {
            Src::Direct(s) => s.row_of_key(*k),
            Src::Remote { .. } => self.found.iter().find(|f| f.0 == *k)?.1,
            Src::Pending(_) => None,
        }
    }

    fn target(&self, row: u64) -> Option<Target> {
        match &self.src {
            Src::Direct(s) => s.target(row),
            Src::Remote { .. } => self.cache.get(row)?.target,
            Src::Pending(_) => None,
        }
    }

    fn reformat(&mut self) {
        self.cache.reset();
    }
}

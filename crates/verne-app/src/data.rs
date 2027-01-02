//! Where a view gets the open dump's data: built in this process, or asked of a server
//! through the [protocol](crate::remote).

#![cfg_attr(
    target_family = "wasm",
    allow(dead_code, reason = "the browser's transport lands in a later change")
)]

use std::sync::atomic::AtomicBool;
#[cfg(not(target_family = "wasm"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gpui_kit::{App, Context, Task, Window};

use crate::adapter::Heap;
use crate::platform;
use crate::records::Records;
use crate::remote::client::{Client, RemoteRows, RemoteTree};
#[cfg(not(target_family = "wasm"))]
use crate::remote::loopback;
use crate::remote::{Ask, FromSpec, FromTreeSpec};
use crate::ui::paged::RowSource;
use crate::ui::tree_table::TreeSource;
use crate::ui::views::summary::{DiffAsk, DiffKind, DiffSpec, NO_BASELINE};
use crate::ui::vtable::ColumnSpec;

/// Set by the hidden `--remote` flag: views that read through [`Data`] go through an
/// in-process server ([`loopback`]), as they would in the browser.
pub(crate) static REMOTE: AtomicBool = AtomicBool::new(false);

/// Remote pages compared with their direct twin's (the self-check's figure).
#[cfg(not(target_family = "wasm"))]
static PAGES_COMPARED: AtomicU64 = AtomicU64::new(0);
/// Remote pages that differed from their direct twin's.
#[cfg(not(target_family = "wasm"))]
static PAGES_DIFFERED: AtomicU64 = AtomicU64::new(0);

/// Remote answers compared with the direct answer to the same question.
#[cfg(not(target_family = "wasm"))]
static ANSWERS_COMPARED: AtomicU64 = AtomicU64::new(0);
/// Remote answers that differed from the direct answer (or failed).
#[cfg(not(target_family = "wasm"))]
static ANSWERS_DIFFERED: AtomicU64 = AtomicU64::new(0);

/// Counts a remote page compared with its direct twin's.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn count_page(same: bool) {
    PAGES_COMPARED.fetch_add(1, Ordering::Relaxed);
    if !same {
        PAGES_DIFFERED.fetch_add(1, Ordering::Relaxed);
    }
}

/// `(compared, differed)`: remote pages compared with their direct twin's so far.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn pages_compared() -> (u64, u64) {
    (
        PAGES_COMPARED.load(Ordering::Relaxed),
        PAGES_DIFFERED.load(Ordering::Relaxed),
    )
}

/// Compares a remote answer to `q` with its direct answer over `heap` and counts it.
#[cfg(not(target_family = "wasm"))]
fn compare_answer<Q: Ask>(q: &Q, heap: &Arc<Heap>, answer: &Result<Q::Answer, String>) {
    ANSWERS_COMPARED.fetch_add(1, Ordering::Relaxed);
    if answer.as_ref().ok() != Some(&q.answer(heap)) {
        ANSWERS_DIFFERED.fetch_add(1, Ordering::Relaxed);
    }
}

/// `(compared, differed)`: remote answers compared with the direct answers so far.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn answers_compared() -> (u64, u64) {
    (
        ANSWERS_COMPARED.load(Ordering::Relaxed),
        ANSWERS_DIFFERED.load(Ordering::Relaxed),
    )
}

/// Rows a table pages through: built here, or open on a server.
pub(crate) enum Src<S> {
    Direct(Arc<S>),
    Remote {
        rows: Arc<RemoteRows>,
        /// The same rows built here, which the self-check reads and compares pages with;
        /// never what the table shows.
        #[cfg(not(target_family = "wasm"))]
        twin: Arc<S>,
    },
    /// No rows yet (a remote view before its first rows arrive): only the columns.
    Pending(Vec<ColumnSpec>),
}

impl<S> Clone for Src<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Direct(s) => Self::Direct(Arc::clone(s)),
            Self::Remote {
                rows,
                #[cfg(not(target_family = "wasm"))]
                twin,
            } => Self::Remote {
                rows: Arc::clone(rows),
                #[cfg(not(target_family = "wasm"))]
                twin: Arc::clone(twin),
            },
            Self::Pending(c) => Self::Pending(c.clone()),
        }
    }
}

impl<S: RowSource> Src<S> {
    pub(crate) fn columns(&self) -> Vec<ColumnSpec> {
        match self {
            Self::Direct(s) => s.columns(),
            Self::Remote { rows, .. } => rows.head().columns.clone(),
            Self::Pending(c) => c.clone(),
        }
    }

    pub(crate) fn row_count(&self) -> u64 {
        match self {
            Self::Direct(s) => s.row_count(),
            Self::Remote { rows, .. } => rows.head().row_count,
            Self::Pending(_) => 0,
        }
    }

    pub(crate) fn sortable(&self, col: usize) -> bool {
        match self {
            Self::Direct(s) => s.sortable(col),
            Self::Remote { rows, .. } => rows.head().sortable.get(col).copied().unwrap_or(false),
            Self::Pending(_) => false,
        }
    }

    pub(crate) fn sort_order(&self) -> Option<(usize, bool)> {
        match self {
            Self::Direct(s) => s.sort_order(),
            Self::Remote { rows, .. } => rows
                .head()
                .sort_order
                .and_then(|(c, d)| Some((usize::try_from(c).ok()?, d))),
            Self::Pending(_) => None,
        }
    }

    pub(crate) fn owner_sorts(&self) -> bool {
        match self {
            Self::Direct(s) => s.owner_sorts(),
            Self::Remote { rows, .. } => rows.head().owner_sorts,
            Self::Pending(_) => false,
        }
    }
}

impl<S: FromSpec> Src<S> {
    pub(crate) fn info(&self) -> Result<S::Info, String> {
        match self {
            Self::Direct(s) => Ok(s.info()),
            Self::Remote { rows, .. } => rows.info::<S>(),
            Self::Pending(_) => Err("no rows yet".into()),
        }
    }
}

/// A tree a table shows: built here, or open on a server.
pub(crate) enum TreeSrc<S> {
    Direct(Arc<S>),
    Remote {
        tree: Arc<RemoteTree>,
        /// The same tree built here, which the self-check reads and compares pages with;
        /// never what the table shows.
        #[cfg(not(target_family = "wasm"))]
        twin: Arc<S>,
    },
    /// No tree yet (a remote view before it opens): only the columns.
    Pending(Vec<ColumnSpec>),
}

impl<S> Clone for TreeSrc<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Direct(s) => Self::Direct(Arc::clone(s)),
            Self::Remote {
                tree,
                #[cfg(not(target_family = "wasm"))]
                twin,
            } => Self::Remote {
                tree: Arc::clone(tree),
                #[cfg(not(target_family = "wasm"))]
                twin: Arc::clone(twin),
            },
            Self::Pending(c) => Self::Pending(c.clone()),
        }
    }
}

impl<S: TreeSource> TreeSrc<S> {
    pub(crate) fn columns(&self) -> Vec<ColumnSpec> {
        match self {
            Self::Direct(s) => s.columns(),
            Self::Remote { tree, .. } => tree.head().columns.clone(),
            Self::Pending(c) => c.clone(),
        }
    }

    #[cfg_attr(
        not(target_family = "wasm"),
        expect(dead_code, reason = "the tree table reads these from the open tree")
    )]
    pub(crate) fn sortable(&self, col: usize) -> bool {
        match self {
            Self::Direct(s) => s.sortable(col),
            Self::Remote { tree, .. } => tree.head().sortable.get(col).copied().unwrap_or(false),
            Self::Pending(_) => false,
        }
    }

    /// The order of each level's children; for a remote tree, as opened.
    #[cfg_attr(
        not(target_family = "wasm"),
        expect(dead_code, reason = "the tree table reads these from the open tree")
    )]
    pub(crate) fn sort_order(&self) -> Option<(usize, bool)> {
        match self {
            Self::Direct(s) => s.sort_order(),
            Self::Remote { tree, .. } => tree
                .head()
                .sort_order
                .and_then(|(c, d)| Some((usize::try_from(c).ok()?, d))),
            Self::Pending(_) => None,
        }
    }
}

impl<S: FromTreeSpec> TreeSrc<S> {
    pub(crate) fn info(&self) -> Result<S::Info, String> {
        match self {
            Self::Direct(s) => Ok(s.info()),
            Self::Remote { tree, .. } => tree.info::<S>(),
            Self::Pending(_) => Err("no tree yet".into()),
        }
    }
}

/// The dump the comparisons compare with, as the clones of one [`Data`] share it.
#[derive(Clone, Default)]
pub(crate) struct Baseline(Arc<Mutex<Option<Arc<Heap>>>>);

impl Baseline {
    fn get(&self) -> Option<Arc<Heap>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, heap: Option<Arc<Heap>>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = heap;
    }
}

/// Where the open dump's data comes from.
#[derive(Clone)]
pub(crate) enum Data {
    /// The index is in this process: sources are built and questions answered here.
    Direct(Arc<Heap>, Baseline),
    /// The index is behind a server.
    Remote {
        client: Arc<Client>,
        /// The index the server reads (natively the server runs in this process), for the
        /// direct twins the self-check compares with.
        #[cfg(not(target_family = "wasm"))]
        heap: Arc<Heap>,
        /// The baseline the server has, for the direct twins.
        #[cfg(not(target_family = "wasm"))]
        baseline: Baseline,
        /// Hands the in-process server its baseline.
        #[cfg(not(target_family = "wasm"))]
        control: loopback::Control,
    },
}

impl Data {
    /// The open dump's data: `heap` read here, or through an in-process server with the
    /// `--remote` flag.
    pub(crate) fn of(heap: Arc<Heap>) -> Self {
        Self::sharing(heap, Baseline::default())
    }

    /// The data of `heap` (the same dump, another stage), comparing with this data's baseline
    /// (shared with its clones).
    pub(crate) fn of_stage(&self, heap: Arc<Heap>) -> Self {
        let baseline = match self {
            Self::Direct(_, b) => b.clone(),
            #[cfg(not(target_family = "wasm"))]
            Self::Remote { baseline, .. } => baseline.clone(),
            #[cfg(target_family = "wasm")]
            Self::Remote { .. } => Baseline::default(),
        };
        let data = Self::sharing(heap, baseline);
        #[cfg(not(target_family = "wasm"))]
        if let Self::Remote {
            baseline, control, ..
        } = &data
        {
            control.set_baseline(baseline.get());
        }
        data
    }

    fn sharing(heap: Arc<Heap>, baseline: Baseline) -> Self {
        #[cfg(not(target_family = "wasm"))]
        if REMOTE.load(Ordering::Relaxed) {
            let (client, control) = loopback::connect_controlled(Arc::clone(&heap));
            return Self::Remote {
                client,
                heap,
                baseline,
                control,
            };
        }
        Self::Direct(heap, baseline)
    }

    /// The baseline compared with, where this process holds it (for the self-check's own
    /// figures).
    pub(crate) fn baseline(&self) -> Option<Arc<Heap>> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::Direct(_, b) | Self::Remote { baseline: b, .. } => b.get(),
            #[cfg(target_family = "wasm")]
            Self::Direct(_, b) => b.get(),
            #[cfg(target_family = "wasm")]
            Self::Remote { .. } => None,
        }
    }

    /// Compares with `heap` from now on (`None`: with none), in every clone of this data.
    pub(crate) fn set_baseline(&self, heap: Option<Arc<Heap>>) {
        match self {
            Self::Direct(_, b) => b.set(heap),
            #[cfg(not(target_family = "wasm"))]
            Self::Remote {
                baseline, control, ..
            } => {
                baseline.set(heap.clone());
                control.set_baseline(heap);
            }
            // The browser opens no baseline yet.
            #[cfg(target_family = "wasm")]
            Self::Remote { .. } => drop(heap),
        }
    }

    /// Builds the comparison `kind` of the baseline with the dump, off the UI thread.
    pub(crate) fn diff(
        &self,
        kind: DiffKind,
        ask: DiffAsk,
        cx: &App,
    ) -> Task<Result<TreeSrc<Records>, String>> {
        let spec = DiffSpec { kind, ask };
        match self {
            Self::Direct(heap, baseline) => {
                let (heap, baseline) = (Arc::clone(heap), baseline.get());
                platform::background(cx, move || {
                    let base = baseline.ok_or(NO_BASELINE)?;
                    Ok(TreeSrc::Direct(Arc::new(spec.build(&base, &heap))))
                })
            }
            Self::Remote {
                client,
                #[cfg(not(target_family = "wasm"))]
                heap,
                #[cfg(not(target_family = "wasm"))]
                baseline,
                ..
            } => {
                let open = RemoteTree::open_diff(client, &spec);
                #[cfg(not(target_family = "wasm"))]
                let (heap, baseline) = (Arc::clone(heap), baseline.get());
                cx.background_executor().spawn(async move {
                    let tree = Arc::new(open.await?);
                    #[cfg(not(target_family = "wasm"))]
                    let twin = Arc::new(spec.build(&baseline.ok_or(NO_BASELINE)?, &heap));
                    Ok(TreeSrc::Remote {
                        tree,
                        #[cfg(not(target_family = "wasm"))]
                        twin,
                    })
                })
            }
        }
    }

    /// Builds the rows `spec` describes, off the UI thread.
    pub(crate) fn rows<S: FromSpec>(
        &self,
        spec: S::Spec,
        cx: &App,
    ) -> Task<Result<Src<S>, String>> {
        match self {
            Self::Direct(heap, _) => {
                let heap = Arc::clone(heap);
                platform::background(cx, move || {
                    Ok(Src::Direct(Arc::new(S::build(&heap, &spec))))
                })
            }
            Self::Remote {
                client,
                #[cfg(not(target_family = "wasm"))]
                heap,
                ..
            } => {
                let open = RemoteRows::open::<S>(client, &spec);
                #[cfg(not(target_family = "wasm"))]
                let heap = Arc::clone(heap);
                cx.background_executor().spawn(async move {
                    let rows = Arc::new(open.await?);
                    Ok(Src::Remote {
                        rows,
                        #[cfg(not(target_family = "wasm"))]
                        twin: Arc::new(S::build(&heap, &spec)),
                    })
                })
            }
        }
    }

    /// Builds the tree `spec` describes, off the UI thread.
    pub(crate) fn tree<S: FromTreeSpec>(
        &self,
        spec: S::Spec,
        cx: &App,
    ) -> Task<Result<TreeSrc<S>, String>> {
        match self {
            Self::Direct(heap, _) => {
                let heap = Arc::clone(heap);
                platform::background(cx, move || {
                    Ok(TreeSrc::Direct(Arc::new(S::build(&heap, &spec))))
                })
            }
            Self::Remote {
                client,
                #[cfg(not(target_family = "wasm"))]
                heap,
                ..
            } => {
                let open = RemoteTree::open::<S>(client, &spec);
                #[cfg(not(target_family = "wasm"))]
                let heap = Arc::clone(heap);
                cx.background_executor().spawn(async move {
                    let tree = Arc::new(open.await?);
                    Ok(TreeSrc::Remote {
                        tree,
                        #[cfg(not(target_family = "wasm"))]
                        twin: Arc::new(S::build(&heap, &spec)),
                    })
                })
            }
        }
    }

    /// Asks `q` off the UI thread.
    pub(crate) fn ask<Q: Ask>(&self, q: Q, cx: &App) -> Task<Result<Q::Answer, String>> {
        match self {
            Self::Direct(heap, _) => {
                let heap = Arc::clone(heap);
                platform::background(cx, move || Ok(q.answer(&heap)))
            }
            Self::Remote {
                client,
                #[cfg(not(target_family = "wasm"))]
                heap,
                ..
            } => {
                let answer = client.ask(&q);
                #[cfg(not(target_family = "wasm"))]
                let heap = Arc::clone(heap);
                cx.background_executor().spawn(async move {
                    let answer = answer.await;
                    #[cfg(not(target_family = "wasm"))]
                    compare_answer(&q, &heap, &answer);
                    answer
                })
            }
        }
    }

    /// For a question that is quick to answer: `then` runs at once, on this call, when the
    /// index is in this process, and when the answer arrives otherwise.
    pub(crate) fn ask_then<Q: Ask, V: 'static>(
        &self,
        q: Q,
        view: &mut V,
        cx: &mut Context<V>,
        then: impl FnOnce(&mut V, Result<Q::Answer, String>, &mut Context<V>) + 'static,
    ) {
        match self {
            Self::Direct(heap, _) => then(view, Ok(q.answer(heap)), cx),
            Self::Remote { .. } => {
                let answer = self.ask(q, cx);
                cx.spawn(async move |this, cx| {
                    let answer = answer.await;
                    // The view may be gone by now.
                    this.update(cx, |view, cx| then(view, answer, cx)).ok();
                })
                .detach();
            }
        }
    }

    /// [`Data::ask_then`] for a `then` that needs the window.
    pub(crate) fn ask_then_in<Q: Ask, V: 'static>(
        &self,
        q: Q,
        view: &mut V,
        window: &mut Window,
        cx: &mut Context<V>,
        then: impl FnOnce(&mut V, Result<Q::Answer, String>, &mut Window, &mut Context<V>) + 'static,
    ) {
        match self {
            Self::Direct(heap, _) => then(view, Ok(q.answer(heap)), window, cx),
            Self::Remote { .. } => {
                let answer = self.ask(q, cx);
                cx.spawn_in(window, async move |this, cx| {
                    let answer = answer.await;
                    // The view or its window may be gone by now.
                    this.update_in(cx, |view, window, cx| then(view, answer, window, cx))
                        .ok();
                })
                .detach();
            }
        }
    }
}

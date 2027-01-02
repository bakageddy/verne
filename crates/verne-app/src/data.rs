//! Where a view gets the open dump's data: built in this process, or asked of a server
//! through the [protocol](crate::remote).

#![expect(
    dead_code,
    reason = "the views that read through this land in the next change"
)]

use std::sync::Arc;

use gpui_kit::{App, Context, Task};

use crate::adapter::Heap;
use crate::platform;
use crate::remote::client::{Client, RemoteRows};
use crate::remote::{Ask, FromSpec};
use crate::ui::paged::RowSource;
use crate::ui::vtable::ColumnSpec;

/// Rows a table pages through: built here, or open on a server.
pub(crate) enum Src<S> {
    Direct(Arc<S>),
    Remote(Arc<RemoteRows>),
}

impl<S> Clone for Src<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Direct(s) => Self::Direct(Arc::clone(s)),
            Self::Remote(r) => Self::Remote(Arc::clone(r)),
        }
    }
}

impl<S: RowSource> Src<S> {
    pub(crate) fn columns(&self) -> Vec<ColumnSpec> {
        match self {
            Self::Direct(s) => s.columns(),
            Self::Remote(r) => r.head().columns.clone(),
        }
    }

    pub(crate) fn row_count(&self) -> u64 {
        match self {
            Self::Direct(s) => s.row_count(),
            Self::Remote(r) => r.head().row_count,
        }
    }

    pub(crate) fn sortable(&self, col: usize) -> bool {
        match self {
            Self::Direct(s) => s.sortable(col),
            Self::Remote(r) => r.head().sortable.get(col).copied().unwrap_or(false),
        }
    }

    pub(crate) fn sort_order(&self) -> Option<(usize, bool)> {
        match self {
            Self::Direct(s) => s.sort_order(),
            Self::Remote(r) => r
                .head()
                .sort_order
                .and_then(|(c, d)| Some((usize::try_from(c).ok()?, d))),
        }
    }

    pub(crate) fn owner_sorts(&self) -> bool {
        match self {
            Self::Direct(s) => s.owner_sorts(),
            Self::Remote(r) => r.head().owner_sorts,
        }
    }
}

impl<S: FromSpec> Src<S> {
    pub(crate) fn info(&self) -> Result<S::Info, String> {
        match self {
            Self::Direct(s) => Ok(s.info()),
            Self::Remote(r) => r.info::<S>(),
        }
    }
}

/// Where the open dump's data comes from.
#[derive(Clone)]
pub(crate) enum Data {
    /// The index is in this process: sources are built and questions answered here.
    Direct(Arc<Heap>),
    /// The index is behind a server.
    Remote(Arc<Client>),
}

impl Data {
    /// Builds the rows `spec` describes, off the UI thread.
    pub(crate) fn rows<S: FromSpec>(
        &self,
        spec: S::Spec,
        cx: &App,
    ) -> Task<Result<Src<S>, String>> {
        match self {
            Self::Direct(heap) => {
                let heap = Arc::clone(heap);
                platform::background(cx, move || {
                    Ok(Src::Direct(Arc::new(S::build(&heap, &spec))))
                })
            }
            Self::Remote(client) => {
                let open = RemoteRows::open::<S>(client, &spec);
                cx.background_executor()
                    .spawn(async move { Ok(Src::Remote(Arc::new(open.await?))) })
            }
        }
    }

    /// Asks `q` off the UI thread.
    pub(crate) fn ask<Q: Ask>(&self, q: Q, cx: &App) -> Task<Result<Q::Answer, String>> {
        match self {
            Self::Direct(heap) => {
                let heap = Arc::clone(heap);
                platform::background(cx, move || Ok(q.answer(&heap)))
            }
            Self::Remote(client) => cx.background_executor().spawn(client.ask(&q)),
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
            Self::Direct(heap) => then(view, Ok(q.answer(heap)), cx),
            Self::Remote(client) => {
                let answer = client.ask(&q);
                cx.spawn(async move |this, cx| {
                    let answer = answer.await;
                    // The view may be gone by now.
                    this.update(cx, |view, cx| then(view, answer, cx)).ok();
                })
                .detach();
            }
        }
    }
}

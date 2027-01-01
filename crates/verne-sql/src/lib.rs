//! SQL over a verne index, on Apache `DataFusion`: what `verne sql` and `verne schema` run.
//!
//! Rules for this crate:
//! - No `unsafe`. Arrow buffers point into the index's mappings through
//!   [`verne_store::index::SharedArray`] and `bytes::Bytes::from_owner`; nothing large is
//!   copied. Every copy that remains is listed where it is made.
//! - Tokio lives here and nowhere else: the blocking API ([`Sql::run`]) and the stream
//!   ([`Sql::stream`]) can be used from any thread or executor.
//! - The schema is data ([`schema`]): the tables build their Arrow schemas from it and
//!   `verne schema` prints it, so the documentation is the implementation's.
//! - Native only: not part of the wasm32 build.
//!
//! Tables: `objects` and `all_objects` (scans over the object arrays), `refs` and `all_refs`
//! (over the outbound and inbound graphs), and small tables built once from the decoded
//! tables (`classes`, `gc_roots`, `threads`, `stack_frames`, `frame_locals`,
//! `unreachable_classes`, `static_fields`, `instance_fields`, `summary`). A `fields` table and
//! a `field(id, name)` function, which decode object fields from the dump, are meant to join
//! them as another scan over objects (the object ids, classes and `instance_fields` are what
//! they need) and a scalar function registered next to the others.

// Offsets, positions and counts of id ranges are short-lived locals.
#![allow(clippy::many_single_char_names)]

mod error;
pub mod format;
mod functions;
mod heap;
mod hints;
mod pushdown;
mod scan;
pub mod schema;
mod session;
mod small;
mod tables;

use std::sync::Arc;

use datafusion::prelude::SessionContext;

/// Arrow, as `DataFusion` pins it (the batches [`Sql`] produces are of this version).
pub use datafusion::arrow;
pub use error::Error;
pub use session::{Options, Outcome, Query, QueryStream, Sink, Sql};

use crate::heap::Heap;
use crate::tables::{ObjectsTable, RefsTable, SmallTable};

/// Registers every table and function of the schema on `ctx`.
fn register(ctx: &SessionContext, heap: &Arc<Heap>) {
    let h = || Arc::clone(heap);
    let add = |name: &str, t: Arc<dyn datafusion::catalog::TableProvider>| {
        // Only fails on a name registered twice, which the fixed list below rules out.
        let _ = ctx.register_table(name, t);
    };
    add("objects", Arc::new(ObjectsTable::table(h(), false)));
    add("all_objects", Arc::new(ObjectsTable::table(h(), true)));
    add("refs", Arc::new(RefsTable::new(h(), false)));
    add("all_refs", Arc::new(RefsTable::new(h(), true)));
    let small: [(&'static str, tables::Builder); 9] = [
        ("classes", small::classes),
        ("gc_roots", small::gc_roots),
        ("threads", small::threads),
        ("stack_frames", small::stack_frames),
        ("frame_locals", small::frame_locals),
        ("unreachable_classes", small::unreachable_classes),
        ("static_fields", small::static_fields),
        ("instance_fields", small::instance_fields),
        ("summary", small::summary),
    ];
    for (name, build) in small {
        add(name, Arc::new(SmallTable::new(h(), name, build)));
    }
    functions::register(ctx, heap);
}

//! SQL over a verne index, on Apache `DataFusion`: what `verne sql` and `verne schema` run.
//!
//! Rules for this crate:
//! - No `unsafe`. Arrow buffers point into the index through `bytes::Bytes::from_owner` (of
//!   a [`verne_store::index::SharedArray`] of a stored index's mapping, or of the owner of an
//!   in-memory index, [`SessionOwner`]); nothing large is copied. Every copy that remains is listed where it is made.
//! - Tokio lives here and nowhere else: the blocking API ([`Sql::run`]), the stream
//!   ([`Sql::stream`]) and a started query's parts ([`Sql::start`]) can be used from any thread
//!   or executor.
//! - The schema is data ([`schema`]): the tables build their Arrow schemas from it and
//!   `verne schema` prints it, so the documentation is the implementation's.
//! - On wasm32 (the browser's worker) there are no threads and no files: a session runs on a
//!   current-thread runtime that [`Sql::step`] drives, the passes over the dump run inside the
//!   query's stream, nothing spills, and only [`Sql::open_memory`] exists.
//!
//! A session opens over a stored index (`Sql::open`, native only) or over the in-memory index
//! of a [`verne_engine::Session`] ([`Sql::open_memory`]), with the same tables and functions.
//! Another (stored) dump can be attached to a session (`Sql::attach`, native only): its tables
//! under a schema of their own, its functions prefixed with that name.
//!
//! Tables: `objects` and `all_objects` (scans over the object arrays), `refs` and `all_refs`
//! (over the outbound and inbound graphs), and small tables built once from the decoded
//! tables (`classes`, `gc_roots`, `threads`, `stack_frames`, `frame_locals`,
//! `unreachable_classes`, `static_fields`, `instance_fields`, `system_properties`, `summary`).
//! What objects hold is read from the dump: `strings` and `collections` stream the rows of the
//! engine's passes over the dump's records (`passes`, through a bounded channel: `stream`),
//! and functions read one object at a time (`inside`: `string_value`, `label`, `field_*`;
//! `members`: `fields`, `array_elements`, `collection_entries`, `duplicate_strings`).

// Offsets, positions and counts of id ranges are short-lived locals.
#![allow(clippy::many_single_char_names)]

mod error;
pub mod format;
mod functions;
mod heap;
mod hints;
mod inside;
mod members;
mod memory;
mod passes;
mod pushdown;
mod scan;
pub mod schema;
mod session;
mod small;
#[cfg(not(target_family = "wasm"))]
mod stored;
mod stream;
mod tables;

use std::sync::Arc;

#[cfg(not(target_family = "wasm"))]
use datafusion::arrow::datatypes::DataType;
use datafusion::catalog::TableProvider;
#[cfg(not(target_family = "wasm"))]
use datafusion::catalog::{MemorySchemaProvider, SchemaProvider as _};
#[cfg(not(target_family = "wasm"))]
use datafusion::execution::FunctionRegistry as _;
#[cfg(not(target_family = "wasm"))]
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
};
use datafusion::prelude::SessionContext;

/// Arrow, as `DataFusion` pins it (the batches [`Sql`] produces are of this version).
pub use datafusion::arrow;
pub use error::Error;
pub use memory::SessionOwner;
pub use session::{Options, Outcome, Part, Query, QueryStream, Rows, Sink, Sql};

use crate::heap::Heap;
use crate::tables::{ObjectsTable, RefsTable, SmallTable};

/// Every table of the schema over `heap`, by name.
fn tables(heap: &Arc<Heap>) -> Vec<(&'static str, Arc<dyn TableProvider>)> {
    let h = || Arc::clone(heap);
    let mut list: Vec<(&'static str, Arc<dyn TableProvider>)> = vec![
        ("objects", Arc::new(ObjectsTable::table(h(), false))),
        ("all_objects", Arc::new(ObjectsTable::table(h(), true))),
        ("refs", Arc::new(RefsTable::new(h(), false))),
        ("all_refs", Arc::new(RefsTable::new(h(), true))),
        (
            "strings",
            Arc::new(passes::StringsTable::new(h(), passes::STRING_CHARS)),
        ),
        ("collections", Arc::new(passes::CollectionsTable::new(h()))),
    ];
    let small: [(&'static str, tables::Builder); 10] = [
        ("classes", small::classes),
        ("gc_roots", small::gc_roots),
        ("threads", small::threads),
        ("stack_frames", small::stack_frames),
        ("frame_locals", small::frame_locals),
        ("unreachable_classes", small::unreachable_classes),
        ("static_fields", small::static_fields),
        ("instance_fields", small::instance_fields),
        ("system_properties", small::system_properties),
        ("summary", small::summary),
    ];
    for (name, build) in small {
        list.push((name, Arc::new(SmallTable::new(h(), name, build))));
    }
    list
}

/// Registers every table and function of the schema on `ctx`.
fn register(ctx: &SessionContext, heap: &Arc<Heap>) {
    for (name, t) in tables(heap) {
        // Only fails on a name registered twice, which the fixed list rules out.
        let _ = ctx.register_table(name, t);
    }
    functions::register(ctx, heap);
}

/// Registers the tables of another dump's `heap` under the schema `schema` of `ctx`, and its
/// functions as `<schema>_<function>` (`DataFusion` looks table functions up by their first
/// name only, so `schema.function(...)` cannot name them).
#[cfg(not(target_family = "wasm"))]
fn register_attached(ctx: &SessionContext, schema: &str, heap: &Arc<Heap>) -> Result<(), Error> {
    let catalog_name = ctx.state().config_options().catalog.default_catalog.clone();
    let catalog = ctx.catalog(&catalog_name).ok_or_else(|| Error::Sql {
        message: format!("no catalog {catalog_name}"),
    })?;
    if catalog.schema(schema).is_some() {
        return Err(Error::Sql {
            message: format!("a schema named {schema} exists already; attach under another name"),
        });
    }
    let provider = Arc::new(MemorySchemaProvider::new());
    for (name, t) in tables(heap) {
        // Only fails on a name registered twice, which the fixed list rules out.
        let _ = provider.register_table(name.to_owned(), t);
    }
    let _ = catalog.register_schema(schema, provider);
    // The functions, bound to `heap`, built on a session of their own and moved over renamed.
    let own = SessionContext::new();
    functions::register(&own, heap);
    for f in schema::FUNCTIONS {
        let renamed = format!("{schema}_{}", f.name);
        if f.table {
            let t = own
                .table_function(f.name)
                .map_err(|e| Error::from_datafusion(&e, heap.stage()))?;
            ctx.register_udtf(&renamed, Arc::clone(t.function()));
        } else {
            let udf = own
                .udf(f.name)
                .map_err(|e| Error::from_datafusion(&e, heap.stage()))?;
            ctx.register_udf(ScalarUDF::new_from_impl(Renamed {
                name: renamed,
                inner: udf,
            }));
        }
    }
    Ok(())
}

/// A scalar function under another name (an attached dump's `<schema>_<function>`).
#[cfg(not(target_family = "wasm"))]
#[derive(Debug, PartialEq, Eq, Hash)]
struct Renamed {
    name: String,
    inner: Arc<ScalarUDF>,
}

#[cfg(not(target_family = "wasm"))]
impl ScalarUDFImpl for Renamed {
    fn name(&self) -> &str {
        &self.name
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn return_type(&self, args: &[DataType]) -> datafusion::common::Result<DataType> {
        self.inner.return_type(args)
    }

    fn invoke_with_args(
        &self,
        args: ScalarFunctionArgs,
    ) -> datafusion::common::Result<ColumnarValue> {
        self.inner.invoke_with_args(args)
    }
}

//! DataFusion spike for verne: heap tables over fixed-width column files.

pub mod heap;
pub mod pushdown;
pub mod scan;
pub mod tables;
#[cfg(feature = "native")]
pub mod service;

use std::sync::Arc;

use datafusion::common::Result;
use datafusion::logical_expr::ScalarUDF;
use datafusion::prelude::SessionContext;

pub use heap::Heap;

/// Register `objects`, `refs`, `dominated(id)` and `class_name(class_id)`.
pub fn register(ctx: &SessionContext, heap: Arc<Heap>, copy: scan::BufferMode) -> Result<()> {
    ctx.register_table("objects", Arc::new(tables::ObjectsTable::new(heap.clone(), copy)))?;
    ctx.register_table("refs", Arc::new(tables::RefsTable::new(heap.clone(), copy)))?;
    ctx.register_udtf("dominated", Arc::new(tables::Dominated { heap: heap.clone(), copy }));
    ctx.register_udf(ScalarUDF::from(tables::ClassName::new(heap.class_names.clone())));
    Ok(())
}

#[doc(hidden)]
pub use datafusion::arrow as __arrow;
#[doc(hidden)]
pub use datafusion::prelude::{SessionConfig as __SessionConfig, SessionContext as __SessionContext};

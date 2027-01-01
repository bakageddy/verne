//! `verne schema`: every table, column, type and function `verne sql` serves, and example
//! queries. The same text as `docs/sql-schema.md`.

use crate::output::{self, Format};

pub(crate) fn run(format: Option<Format>) -> anyhow::Result<()> {
    match Format::resolve(format) {
        Format::Table => output::text(&verne_sql::schema::markdown()),
        Format::Json => output::json(&verne_sql::schema::json()),
    }
}

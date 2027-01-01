//! Hints appended to `DataFusion`'s messages when a name is wrong: the names that exist.

use std::fmt::Write as _;

use crate::schema::{FUNCTIONS, TABLES};

/// `message`, plus the valid table or function names when it is about an unknown one.
/// (`DataFusion` already lists the valid columns when a column is unknown.)
pub(crate) fn with_hints(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let mut out = message.to_owned();
    let unknown_table = lower.contains("table") && lower.contains("not found");
    let unknown_function = lower.contains("invalid function")
        || lower.contains("table function")
            && (lower.contains("not found") || lower.contains("does not exist"))
        || lower.contains("function") && lower.contains("not found");
    if unknown_table && !lower.contains("table function") {
        let names: Vec<&str> = TABLES.iter().map(|t| t.name).collect();
        let _ = write!(
            out,
            "\nTables: {}. Run `verne schema` for their columns.",
            names.join(", ")
        );
    } else if unknown_function {
        let (tables, scalars): (Vec<_>, Vec<_>) = FUNCTIONS.iter().partition(|f| f.table);
        let list = |v: &[&crate::schema::FunctionDoc]| {
            v.iter().map(|f| f.signature).collect::<Vec<_>>().join("; ")
        };
        let _ = write!(
            out,
            "\nverne's table functions: {}.\nverne's scalar functions: {}.",
            list(&tables),
            list(&scalars)
        );
    }
    out
}

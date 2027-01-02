//! Errors, worded for an agent: what went wrong and what to do instead.

use std::time::Duration;

use datafusion::common::SchemaError;
use datafusion::error::DataFusionError;
use verne_store::Stage;

use crate::schema::TABLES;

/// Why a query failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The query uses dominators, retained sizes or reachability and the index has the graph
    /// stage only.
    #[error(
        "{what} needs the full stage (dominators, retained sizes, reachability); run the query \
         with `verne sql --full`, or build it once with `verne index --full <dump>`"
    )]
    NeedsFull { what: String },
    /// The SQL does not parse, names something that does not exist, or fails while running.
    #[error("{message}")]
    Sql { message: String },
    /// `--timeout` elapsed; the query was stopped.
    #[error("the query ran longer than {0:?} and was stopped (raise --timeout)")]
    Timeout(Duration),
    #[error(transparent)]
    Index(#[from] verne_index::IndexError),
    #[error("the index is inconsistent ({0}); rebuild it with `verne index --force <dump>`")]
    BadIndex(&'static str),
    /// [`crate::Sql::open_memory`] was given a session over a stored index.
    #[error("the session's index is stored on disk, not held in memory; open it with Sql::open")]
    NotInMemory,
    #[error("cannot start the query engine")]
    Runtime(#[source] std::io::Error),
    #[error("writing the result")]
    Output(#[source] std::io::Error),
}

impl Error {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn store(e: verne_store::index::IndexError) -> Self {
        Self::Index(verne_index::IndexError::Stored(e))
    }

    /// A short machine-readable kind: `needs_full`, `sql`, `timeout`, `index`, `io`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NeedsFull { .. } => "needs_full",
            Self::Sql { .. } => "sql",
            Self::Timeout(_) => "timeout",
            Self::Index(_) | Self::BadIndex(_) | Self::NotInMemory => "index",
            Self::Runtime(_) | Self::Output(_) => "io",
        }
    }

    /// Into a `DataFusion` error (from inside a table provider or function), so that it comes
    /// back out of the query as itself ([`Error::from_datafusion`]).
    pub(crate) fn into_datafusion(self) -> DataFusionError {
        DataFusionError::External(Box::new(self))
    }

    /// Out of a `DataFusion` error: our own errors are found wherever `DataFusion` wrapped them;
    /// anything else becomes [`Error::Sql`] with its message, plus hints for names.
    pub(crate) fn from_datafusion(e: &DataFusionError, stage: Stage) -> Self {
        if let Some(own) = find_own(e) {
            return own;
        }
        if stage < Stage::Full
            && let Some(what) = full_only_name(e)
        {
            return Self::NeedsFull { what };
        }
        let message = strip_noise(&e.to_string());
        Self::Sql {
            message: crate::hints::with_hints(&message),
        }
    }
}

/// Takes one of our errors out of a `DataFusion` error chain.
fn find_own(e: &DataFusionError) -> Option<Error> {
    let mut cur: &(dyn std::error::Error + 'static) = e;
    loop {
        if let Some(own) = cur.downcast_ref::<Error>() {
            return Some(match own {
                Error::NeedsFull { what } => Error::NeedsFull { what: what.clone() },
                Error::BadIndex(w) => Error::BadIndex(w),
                Error::Timeout(d) => Error::Timeout(*d),
                other => Error::Sql {
                    message: other.to_string(),
                },
            });
        }
        if let Some(df) = cur.downcast_ref::<DataFusionError>() {
            match df {
                DataFusionError::External(inner) => {
                    cur = inner.as_ref();
                    continue;
                }
                DataFusionError::Context(_, inner) | DataFusionError::Diagnostic(_, inner) => {
                    cur = inner.as_ref();
                    continue;
                }
                DataFusionError::Shared(inner) => {
                    cur = inner.as_ref();
                    continue;
                }
                DataFusionError::Collection(all) => {
                    return all.iter().find_map(find_own);
                }
                _ => {}
            }
        }
        cur = cur.source()?;
    }
}

/// On a graph-stage index the full-stage columns are not in the schema: an unknown column
/// that exists with the full stage is a [`Error::NeedsFull`], not a typo.
fn full_only_name(e: &DataFusionError) -> Option<String> {
    let mut cur: &(dyn std::error::Error + 'static) = e;
    loop {
        if let Some(DataFusionError::SchemaError(err, _)) = cur.downcast_ref::<DataFusionError>()
            && let SchemaError::FieldNotFound { field, .. } = err.as_ref()
        {
            let table = field.relation.as_ref().map(|r| r.table().to_owned());
            let hit = TABLES.iter().find_map(|t| {
                if table
                    .as_deref()
                    .is_some_and(|q| TABLES.iter().any(|x| x.name == q) && q != t.name)
                {
                    return None;
                }
                t.columns
                    .iter()
                    .find(|c| c.full && c.name == field.name)
                    .map(|c| format!("column {}.{}", t.name, c.name))
            });
            return hit;
        }
        cur = match cur.downcast_ref::<DataFusionError>() {
            Some(DataFusionError::Context(_, inner) | DataFusionError::Diagnostic(_, inner)) => {
                inner.as_ref()
            }
            _ => cur.source()?,
        };
    }
}

/// `DataFusion` prefixes some messages with where they come from and a backtrace hint; an
/// agent needs neither.
fn strip_noise(msg: &str) -> String {
    let mut m = msg.trim().to_owned();
    for p in [
        "External error: ",
        "Error during planning: ",
        "Execution error: ",
    ] {
        while let Some(rest) = m.strip_prefix(p) {
            m = rest.to_owned();
        }
    }
    m
}

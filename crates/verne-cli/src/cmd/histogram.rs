//! `verne histogram`: objects and bytes per class.
//!
//! With the graph stage only, every object in the dump is counted, unreachable ones included
//! (the output says so). With the full stage, only objects reachable from the GC roots are
//! counted, as Eclipse MAT does, and each class gets its retained size.

use std::fmt::Write as _;

use std::path::Path;

use serde_json::{Value as Json, json};
use verne_index::disk::{FullSummary, PlacementPolicy, StoredIndex};
use verne_store::index::Stage;

use super::{CliError, Context, Dump};
use crate::output::{self, Align, Format, Table};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Sort {
    /// Shallow bytes, largest first.
    Shallow,
    /// Object count, largest first.
    Count,
    /// Retained bytes, largest first (needs the full stage).
    Retained,
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) limit: Option<usize>,
    pub(crate) sort: Sort,
    pub(crate) threads: Option<usize>,
    pub(crate) no_mmap: bool,
}

struct Row<'a> {
    class: u32,
    name: &'a str,
    objects: u64,
    shallow: u64,
    retained: Option<u64>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let dump = Dump::open(ctx, a.dump, a.no_mmap)?;
    // Builds the graph stage if there is no index; an existing index is used as it is.
    let report = dump.ensure(
        Stage::Graph,
        false,
        ctx.threads(a.threads),
        PlacementPolicy::Auto,
    )?;
    let idx = StoredIndex::open(&report.dir)?;
    if a.sort == Sort::Retained && idx.stage() < Stage::Full {
        return Err(
            CliError::NeedsFull("sorting by retained size", a.dump.display().to_string()).into(),
        );
    }
    let tables = idx.tables()?;
    let all = idx.histogram()?;
    let summary = idx.class_summary()?;
    let per_class = summary.map_or(all.as_slice(), |(reachable, _)| reachable);
    let retained = summary.map(|(_, r)| r);
    let mut rows: Vec<Row<'_>> = tables
        .classes
        .classes
        .iter()
        .zip(per_class)
        .zip(0u32..)
        .filter(|((_, h), _)| h[0] > 0)
        .map(|((c, h), class)| Row {
            class,
            name: &c.name,
            objects: h[0],
            shallow: h[1],
            retained: retained.and_then(|r| r.get(class as usize).copied()),
        })
        .collect();
    let key = |r: &Row<'_>| match a.sort {
        Sort::Shallow => r.shallow,
        Sort::Count => r.objects,
        Sort::Retained => r.retained.unwrap_or(0),
    };
    rows.sort_by(|x, y| {
        key(y)
            .cmp(&key(x))
            .then(x.name.cmp(y.name))
            .then(x.class.cmp(&y.class))
    });
    let classes = rows.len();
    let objects: u64 = rows.iter().map(|r| r.objects).sum();
    let shallow: u64 = rows.iter().map(|r| r.shallow).sum();
    rows.truncate(a.limit.unwrap_or(usize::MAX));
    let scope = if summary.is_some() {
        "reachable"
    } else {
        "all"
    };
    let full = idx.meta().full.as_ref();
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-histogram/1",
            "dump": dump.path.display().to_string(),
            "stage": idx.stage().name(),
            "objects_counted": scope,
            "sort": format!("{:?}", a.sort).to_lowercase(),
            "totals": {
                "classes": classes,
                "objects": objects,
                "shallow_bytes": shallow,
                "unreachable_objects": full.map(|f| f.unreachable_objects),
                "unreachable_bytes": full.map(|f| f.unreachable_bytes),
            },
            "classes": rows.iter().map(|r| json!({
                "class": r.name,
                "objects": r.objects,
                "shallow_bytes": r.shallow,
                "retained_bytes": r.retained,
            })).collect::<Vec<Json>>(),
        })),
        Format::Table => output::text(&table(
            &rows,
            summary.is_some(),
            full,
            classes,
            objects,
            shallow,
        )),
    }
}

/// The rows as a table, with a line of totals saying which objects were counted.
fn table(
    rows: &[Row<'_>],
    with_retained: bool,
    full: Option<&FullSummary>,
    classes: usize,
    objects: u64,
    shallow: u64,
) -> String {
    let mut cols = vec![("objects", Align::Right), ("shallow", Align::Right)];
    if with_retained {
        cols.push(("retained", Align::Right));
    }
    cols.push(("class", Align::Left));
    let mut t = Table::new(&cols);
    for r in rows {
        let mut cells = vec![output::count(r.objects), output::count(r.shallow)];
        if with_retained {
            cells.push(output::count(r.retained.unwrap_or(0)));
        }
        cells.push(r.name.to_owned());
        t.row(cells);
    }
    let mut s = t.render();
    let _ = write!(
        s,
        "\n{} classes, {} objects, {} shallow",
        output::count(classes as u64),
        output::count(objects),
        output::bytes(shallow)
    );
    match full {
        Some(f) => {
            let _ = writeln!(
                s,
                "; reachable objects only ({} unreachable objects, {} not counted)",
                output::count(f.unreachable_objects),
                output::bytes(f.unreachable_bytes)
            );
        }
        None => s.push_str(
            "; all objects, unreachable ones included (run `verne index --full` for \
             reachable objects and retained sizes)\n",
        ),
    }
    s
}

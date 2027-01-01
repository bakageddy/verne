//! `verne histogram`: objects and bytes per class (or superclass, class loader, package), over
//! the whole heap, a set of objects, or the unreachable objects.
//!
//! With the graph stage only, every object in the dump is counted, unreachable ones included
//! (the output says so). With the full stage, only objects reachable from the GC roots are
//! counted, as Eclipse MAT does, and each group gets its retained size: a lower bound (MAT's
//! minimum retained size).

use std::fmt::Write as _;

use std::path::Path;

use serde_json::{Value as Json, json};
use verne_engine::{
    Histogram, HistogramGrouping, HistogramOptions, HistogramScope, HistogramSort, Pattern,
    histogram,
};

use super::select::{SetArgs, summary_line};
use super::{CliError, Context, Needs, Opened};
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

/// `--group-by` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum GroupBy {
    Class,
    Superclass,
    Loader,
    Package,
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) limit: Option<usize>,
    pub(crate) sort: Sort,
    pub(crate) group_by: GroupBy,
    pub(crate) filter: Option<&'a str>,
    pub(crate) min_objects: u64,
    pub(crate) min_retained: u64,
    pub(crate) unreachable: bool,
    pub(crate) no_retained: bool,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

fn grouping(g: GroupBy) -> HistogramGrouping {
    match g {
        GroupBy::Class => HistogramGrouping::Class,
        GroupBy::Superclass => HistogramGrouping::Superclass,
        GroupBy::Loader => HistogramGrouping::ClassLoader,
        GroupBy::Package => HistogramGrouping::Package,
    }
}

#[allow(clippy::too_many_lines)] // the checks of the options, then one output per format
pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs_full = if a.unreachable {
        Some("--unreachable")
    } else if a.sort == Sort::Retained {
        Some("sorting by retained size")
    } else if a.min_retained > 0 {
        Some("--min-retained")
    } else {
        None
    };
    if a.no_retained && (a.sort == Sort::Retained || a.min_retained > 0) {
        anyhow::bail!(usage(
            "--no-retained cannot be combined with retained sizes"
        ));
    }
    if a.group_by == GroupBy::Superclass && (a.sort == Sort::Retained || a.min_retained > 0) {
        anyhow::bail!(usage("superclass groups overlap and have no retained size"));
    }
    if a.unreachable && !a.set.is_empty() {
        anyhow::bail!(usage("--unreachable takes no object selectors"));
    }
    let needs = match needs_full {
        Some(what) => Needs::Full {
            what,
            build: a.full,
        },
        None if a.full => Needs::Full {
            what: "histogram",
            build: true,
        },
        None => Needs::Graph,
    };
    let o = Opened::open(ctx, a.dump, needs, a.threads)?;
    let view = o.index.view()?;
    let filter = a.filter.map(Pattern::find).transpose()?;
    let set = if a.set.is_empty() {
        None
    } else {
        Some(a.set.resolve(&view)?)
    };
    let scope = match &set {
        Some(s) => HistogramScope::Set(s),
        None if a.unreachable => HistogramScope::Unreachable,
        None => HistogramScope::Heap,
    };
    let h = histogram(
        &view,
        scope,
        &HistogramOptions {
            grouping: grouping(a.group_by),
            sort: match a.sort {
                Sort::Shallow => HistogramSort::Shallow,
                Sort::Count => HistogramSort::Count,
                Sort::Retained => HistogramSort::Retained,
            },
            filter: filter.as_ref(),
            min_objects: a.min_objects,
            min_retained: a.min_retained,
            retained: !a.no_retained,
        },
    )?;
    let summary = set.as_ref().map(|s| a.set.summary(&view, s));
    let full = o.index.meta().full.as_ref();
    let mut rows = h.rows.clone();
    let matching = rows.len();
    rows.truncate(a.limit.unwrap_or(usize::MAX));
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-histogram/2",
            "dump": a.dump.display().to_string(),
            "stage": o.stage(),
            "objects_counted": h.objects_counted,
            "sort": format!("{:?}", a.sort).to_lowercase(),
            "grouping": h.grouping,
            "filter": a.filter,
            "set": summary,
            "totals": {
                "classes": h.groups,
                "objects": h.objects,
                "shallow_bytes": h.shallow_bytes,
                "unreachable_objects": full.map(|f| f.unreachable_objects),
                "unreachable_bytes": full.map(|f| f.unreachable_bytes),
            },
            "matching_groups": matching,
            "classes": rows.iter().map(|r| json!({
                "class": r.label,
                "key_id": r.key_id,
                "parent_id": r.parent_id,
                "objects": r.objects,
                "shallow_bytes": r.shallow_bytes,
                "retained_bytes": r.retained_bytes,
            })).collect::<Vec<Json>>(),
        })),
        Format::Table => {
            let mut s = String::new();
            if let Some(sum) = &summary {
                let _ = writeln!(s, "{}\n", summary_line(sum));
            }
            s.push_str(&table(&h, &rows, matching, full));
            output::text(&s)
        }
    }
}

fn usage(msg: &str) -> CliError {
    CliError::Usage(msg.to_owned())
}

/// The rows as a table, with a line of totals saying which objects were counted.
fn table(
    h: &Histogram<'_>,
    rows: &[verne_engine::HistogramRow<'_>],
    matching: usize,
    full: Option<&verne_index::disk::FullSummary>,
) -> String {
    let with_retained = rows.iter().any(|r| r.retained_bytes.is_some());
    let mut cols = vec![("objects", Align::Right), ("shallow", Align::Right)];
    if with_retained {
        cols.push((">= retained", Align::Right));
    }
    let label = match h.grouping {
        HistogramGrouping::Class => "class",
        HistogramGrouping::Superclass => "class (with its subclasses)",
        HistogramGrouping::ClassLoader => "class loader",
        HistogramGrouping::Package => "package",
    };
    cols.push((label, Align::Left));
    let mut t = Table::new(&cols);
    for r in rows {
        let mut cells = vec![output::count(r.objects), output::count(r.shallow_bytes)];
        if with_retained {
            cells.push(output::count(r.retained_bytes.unwrap_or(0)));
        }
        cells.push(match (h.grouping, r.key_id) {
            (HistogramGrouping::ClassLoader, Some(id)) => format!("{} (id {id})", r.label),
            (HistogramGrouping::Package, _) if r.label.is_empty() => "(no package)".to_owned(),
            _ => r.label.to_owned(),
        });
        t.row(cells);
    }
    let mut s = t.render();
    let what = match h.grouping {
        HistogramGrouping::Class | HistogramGrouping::Superclass => "classes",
        HistogramGrouping::ClassLoader => "class loaders",
        HistogramGrouping::Package => "packages",
    };
    let _ = write!(
        s,
        "\n{} of {} {what} shown; {} objects, {} shallow",
        rows.len(),
        output::count(matching as u64),
        output::count(h.objects),
        output::bytes(h.shallow_bytes)
    );
    match (h.objects_counted, full) {
        ("set", _) => s.push_str(" in the set"),
        ("unreachable", _) => s.push_str("; unreachable objects only"),
        (_, Some(f)) => {
            let _ = write!(
                s,
                "; reachable objects only ({} unreachable objects, {} not counted)",
                output::count(f.unreachable_objects),
                output::bytes(f.unreachable_bytes)
            );
        }
        (_, None) => s.push_str(
            "; all objects, unreachable ones included (run `verne index --full` for \
             reachable objects and retained sizes)",
        ),
    }
    if with_retained {
        s.push_str(
            "\nretained: a lower bound, what the objects no other object of their group \
             dominates retain (Eclipse MAT's minimum retained size)",
        );
    }
    s.push('\n');
    s
}

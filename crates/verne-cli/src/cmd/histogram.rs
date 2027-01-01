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

/// The histogram options, shared by the commands that show one (`histogram`, `retained`).
#[derive(Debug, Clone, clap::Args)]
pub(crate) struct HistArgs {
    /// Show at most this many groups (0: all of them, the default).
    #[arg(long)]
    pub(crate) limit: Option<usize>,
    /// Order of the groups, largest first.
    #[arg(long, value_enum, default_value_t = Sort::Shallow)]
    pub(crate) sort: Sort,
    /// Group the objects (superclass: a class's row counts its subclasses' objects too).
    #[arg(long, value_enum, default_value_t = GroupBy::Class)]
    pub(crate) group_by: GroupBy,
    /// Only groups whose name matches this regular expression (anywhere in the name).
    #[arg(long, value_name = "REGEX")]
    pub(crate) filter: Option<String>,
    /// Only groups with at least this many objects.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_objects: u64,
    /// Only groups whose retained size (the lower bound) is at least this many bytes.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_retained: u64,
    /// Do not compute retained sizes (they cost a pass over the heap for groupings other
    /// than classes).
    #[arg(long)]
    pub(crate) no_retained: bool,
}

impl HistArgs {
    /// What needs the full stage, if anything; usage errors for options that do not go
    /// together.
    pub(crate) fn check(&self) -> Result<Option<&'static str>, CliError> {
        let retained = self.sort == Sort::Retained || self.min_retained > 0;
        if self.no_retained && retained {
            return Err(usage(
                "--no-retained cannot be combined with retained sizes",
            ));
        }
        if self.group_by == GroupBy::Superclass && retained {
            return Err(usage("superclass groups overlap and have no retained size"));
        }
        Ok(if self.sort == Sort::Retained {
            Some("sorting by retained size")
        } else if self.min_retained > 0 {
            Some("--min-retained")
        } else {
            None
        })
    }

    /// The histogram of `scope`.
    pub(crate) fn query<'v>(
        &self,
        view: &verne_index::HeapView<'v>,
        scope: HistogramScope<'_>,
    ) -> anyhow::Result<Histogram<'v>> {
        let filter = self.filter.as_deref().map(Pattern::find).transpose()?;
        Ok(histogram(
            view,
            scope,
            &HistogramOptions {
                grouping: grouping(self.group_by),
                sort: match self.sort {
                    Sort::Shallow => HistogramSort::Shallow,
                    Sort::Count => HistogramSort::Count,
                    Sort::Retained => HistogramSort::Retained,
                },
                filter: filter.as_ref(),
                min_objects: self.min_objects,
                min_retained: self.min_retained,
                retained: !self.no_retained,
            },
        )?)
    }

    /// The JSON fields of a histogram: `sort`, `grouping`, `filter`, `matching_groups`,
    /// `classes` (at most `--limit`) and `more`.
    pub(crate) fn json_fields(&self, h: &Histogram<'_>) -> serde_json::Map<String, Json> {
        let mut m = serde_json::Map::new();
        m.insert(
            "sort".into(),
            json!(format!("{:?}", self.sort).to_lowercase()),
        );
        m.insert("grouping".into(), json!(h.grouping));
        m.insert("filter".into(), json!(self.filter));
        m.insert("matching_groups".into(), json!(h.rows.len()));
        m.insert(
            "classes".into(),
            h.rows
                .iter()
                .take(self.shown())
                .map(|r| {
                    json!({
                        "class": r.label,
                        "key_id": r.key_id,
                        "parent_id": r.parent_id,
                        "objects": r.objects,
                        "shallow_bytes": r.shallow_bytes,
                        "retained_bytes": r.retained_bytes,
                    })
                })
                .collect::<Vec<Json>>()
                .into(),
        );
        m.insert("more".into(), json!(h.rows.len() > self.shown()));
        m
    }

    /// Rows shown.
    pub(crate) fn shown(&self) -> usize {
        super::limit_opt(self.limit).unwrap_or(usize::MAX)
    }
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) hist: &'a HistArgs,
    pub(crate) unreachable: bool,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn grouping(g: GroupBy) -> HistogramGrouping {
    match g {
        GroupBy::Class => HistogramGrouping::Class,
        GroupBy::Superclass => HistogramGrouping::Superclass,
        GroupBy::Loader => HistogramGrouping::ClassLoader,
        GroupBy::Package => HistogramGrouping::Package,
    }
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs_full = a.hist.check()?;
    let needs_full = if a.unreachable {
        Some("--unreachable")
    } else {
        needs_full
    };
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
    o.with(|q| print(ctx, a, o, q.index))
}

fn print(
    ctx: &Context,
    a: &Args<'_>,
    o: &Opened,
    view: &verne_index::HeapView<'_>,
) -> anyhow::Result<()> {
    let set = if a.set.is_empty() {
        None
    } else {
        Some(a.set.resolve(view)?)
    };
    let scope = match &set {
        Some(s) => HistogramScope::Set(s),
        None if a.unreachable => HistogramScope::Unreachable,
        None => HistogramScope::Heap,
    };
    let h = a.hist.query(view, scope)?;
    let summary = set.as_ref().map(|s| a.set.summary(view, s));
    let full = o.index().meta().full.as_ref();
    match ctx.format {
        Format::Json => {
            let mut m = serde_json::Map::new();
            m.insert("format".into(), json!("verne-histogram/2"));
            m.insert("dump".into(), json!(a.dump.display().to_string()));
            m.insert("stage".into(), json!(o.stage()));
            m.insert("objects_counted".into(), json!(h.objects_counted));
            m.insert("set".into(), json!(summary));
            m.insert(
                "totals".into(),
                json!({
                    "classes": h.groups,
                    "objects": h.objects,
                    "shallow_bytes": h.shallow_bytes,
                    "unreachable_objects": full.map(|f| f.unreachable_objects),
                    "unreachable_bytes": full.map(|f| f.unreachable_bytes),
                }),
            );
            m.extend(a.hist.json_fields(&h));
            ctx.list_json(&Json::Object(m), &["classes"])
        }
        Format::Table => {
            let mut s = String::new();
            if let Some(sum) = &summary {
                let _ = writeln!(s, "{}\n", summary_line(sum));
            }
            s.push_str(&table(&h, a.hist.shown(), full));
            output::text(&s)
        }
    }
}

fn usage(msg: &str) -> CliError {
    CliError::Usage(msg.to_owned())
}

/// The rows as a table, with a line of totals saying which objects were counted.
pub(crate) fn table(
    h: &Histogram<'_>,
    limit: usize,
    full: Option<&verne_index::disk::FullSummary>,
) -> String {
    let matching = h.rows.len();
    let rows = h.rows.get(..limit.min(matching)).unwrap_or_default();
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
        ("set", _) => s.push_str(" counted"),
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

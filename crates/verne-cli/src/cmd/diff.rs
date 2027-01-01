//! `verne diff <baseline> <dump>`: two dumps of one program compared (the older one is the
//! baseline). Objects cannot be matched between dumps, so the comparison is by class name
//! (the histogram's difference, Eclipse MAT's "Compare Snapshots"), by the path of class names
//! in the class-grouped dominator tree (`--dominators`), or by thread name (`--threads`).

use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;
use verne_engine::{
    DiffOptions, DiffRow, DiffSort, DomDiff, DomDiffOptions, HeapView, HistogramDiff, Pattern,
    Presence, Query, SignedBytes, ThreadDiff, ThreadNames, dominator_diff, histogram_diff,
    thread_diff, thread_name, thread_objects,
};

use super::histogram::GroupBy;
use super::{CliError, Context, Needs, Opened, limit_opt};
use crate::output::{self, Align, Format, Table};

/// `--sort` of `verne diff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Sort {
    /// Difference in shallow bytes, largest growth first.
    Shallow,
    /// Difference in objects.
    Objects,
    /// Difference in the retained lower bound (needs the full stage of both).
    Retained,
    /// Growth of shallow bytes relative to the baseline (new groups first).
    Percent,
}

/// The options of `verne diff`.
#[derive(Debug, Clone, clap::Args)]
#[allow(clippy::struct_excessive_bools)] // command-line flags
pub(crate) struct DiffArgs {
    /// Compare the top of the dominator tree grouped by class, matched by the path of class
    /// names (needs the full stage of both).
    #[arg(long, conflicts_with = "threads")]
    pub(crate) dominators: bool,
    /// With --dominators: levels listed.
    #[arg(long, default_value_t = 1)]
    pub(crate) depth: u32,
    /// Compare the threads, matched by name (needs the full stage of both).
    #[arg(long)]
    pub(crate) threads: bool,
    /// Show at most this many rows (with --dominators: per parent; default 25 there; 0: all
    /// of them).
    #[arg(long)]
    pub(crate) limit: Option<usize>,
    /// Order of the groups, largest growth first.
    #[arg(long, value_enum, default_value_t = Sort::Shallow)]
    pub(crate) sort: Sort,
    /// Group the objects (superclass: a class's row counts its subclasses' objects too).
    #[arg(long, value_enum, default_value_t = GroupBy::Class)]
    pub(crate) group_by: GroupBy,
    /// Only groups whose name matches this regular expression (anywhere in the name).
    #[arg(long, value_name = "REGEX")]
    pub(crate) filter: Option<String>,
    /// Only groups whose difference in objects is at least this (may be negative).
    #[arg(long, allow_negative_numbers = true)]
    pub(crate) min_objects: Option<i64>,
    /// Only groups whose difference in shallow bytes is at least this (may be negative).
    #[arg(long, allow_negative_numbers = true)]
    pub(crate) min_shallow: Option<i64>,
    /// Only groups whose difference in retained bytes is at least this (may be negative;
    /// needs the full stage of both).
    #[arg(long, allow_negative_numbers = true)]
    pub(crate) min_retained: Option<i64>,
    /// Also list groups that did not change.
    #[arg(long)]
    pub(crate) all: bool,
    /// Do not compute retained sizes.
    #[arg(long)]
    pub(crate) no_retained: bool,
}

pub(crate) struct Args<'a> {
    pub(crate) baseline: &'a Path,
    pub(crate) dump: &'a Path,
    pub(crate) diff: &'a DiffArgs,
    pub(crate) full: bool,
    pub(crate) workers: Option<usize>,
}

fn usage(msg: &str) -> CliError {
    CliError::Usage(msg.to_owned())
}

/// The first fields of every `verne diff` document.
#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    format: &'static str,
    baseline: &'a Path,
    dump: &'a Path,
    baseline_stage: &'static str,
    stage: &'static str,
    #[serde(flatten)]
    result: T,
}

impl DiffArgs {
    /// What needs the full stage of both dumps, if anything.
    fn needs_full(&self) -> Result<Option<&'static str>, CliError> {
        let retained = self.sort == Sort::Retained || self.min_retained.is_some();
        if self.no_retained && retained {
            return Err(usage(
                "--no-retained cannot be combined with retained sizes",
            ));
        }
        if self.group_by == GroupBy::Superclass && retained {
            return Err(usage("superclass groups overlap and have no retained size"));
        }
        Ok(if self.dominators {
            Some("diff --dominators")
        } else if self.threads {
            Some("diff --threads")
        } else if self.sort == Sort::Retained {
            Some("sorting by retained size")
        } else if self.min_retained.is_some() {
            Some("--min-retained")
        } else {
            None
        })
    }
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let d = a.diff;
    let needs_full = d.needs_full()?;
    let needs = match needs_full {
        Some(what) => Needs::Full {
            what,
            build: a.full,
        },
        None if a.full => Needs::Full {
            what: "diff",
            build: true,
        },
        None => Needs::Graph,
    };
    let base = Opened::open(ctx, a.baseline, needs, a.workers)?;
    let cur = Opened::open(ctx, a.dump, needs, a.workers)?;
    base.with_pair(cur, |b, c| {
        let two = Two { base, cur, b, c };
        if d.dominators {
            dominators(ctx, a, &two)
        } else if d.threads {
            threads(ctx, a, &two)
        } else {
            histogram(ctx, a, &two)
        }
    })
}

/// The two dumps, each with the views of its query.
struct Two<'o, 'q, 'v, 's> {
    base: &'o Opened,
    cur: &'o Opened,
    b: &'q Query<'v, 's>,
    c: &'q Query<'v, 's>,
}

fn dominators(ctx: &Context, a: &Args<'_>, two: &Two<'_, '_, '_, '_>) -> anyhow::Result<()> {
    let d = a.diff;
    let env = |format: &'static str| (format, two.base.stage(), two.cur.stage());
    {
        let (bh, ch) = (two.b.heap()?, two.c.heap()?);
        let t = dominator_diff(
            bh,
            ch,
            &DomDiffOptions {
                depth: d.depth.max(1),
                limit: match d.limit {
                    Some(0) => usize::MAX,
                    Some(n) => n,
                    None => 25,
                },
            },
        );
        let (format, bs, cs) = env("verne-diff-dominators/1");
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format,
                    baseline: a.baseline,
                    dump: a.dump,
                    baseline_stage: bs,
                    stage: cs,
                    result: &t,
                },
                &["nodes"],
            ),
            Format::Table => output::text(&dominator_table(&t)),
        }
    }
}

fn threads(ctx: &Context, a: &Args<'_>, two: &Two<'_, '_, '_, '_>) -> anyhow::Result<()> {
    let d = a.diff;
    let env = |format: &'static str| (format, two.base.stage(), two.cur.stage());
    {
        let (bh, ch) = (two.b.heap()?, two.c.heap()?);
        let names = |q: &Query<'_, '_>, h: &HeapView<'_>| {
            ThreadNames::resolve(&thread_objects(h), |t| thread_name(&q.objects, t))
        };
        let bn = names(two.b, bh)?;
        let cn = names(two.c, ch)?;
        let mut t = thread_diff(bh, &bn, ch, &cn);
        let total = t.rows.len();
        t.rows.truncate(limit_opt(d.limit).unwrap_or(usize::MAX));
        let (format, bs, cs) = env("verne-diff-threads/1");
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format,
                    baseline: a.baseline,
                    dump: a.dump,
                    baseline_stage: bs,
                    stage: cs,
                    result: ThreadsJson {
                        diff: &t,
                        total,
                        more: t.rows.len() < total,
                    },
                },
                &["rows"],
            ),
            Format::Table => output::text(&thread_table(&t)),
        }
    }
}

fn histogram(ctx: &Context, a: &Args<'_>, two: &Two<'_, '_, '_, '_>) -> anyhow::Result<()> {
    let d = a.diff;
    let env = |format: &'static str| (format, two.base.stage(), two.cur.stage());
    let filter = d.filter.as_deref().map(Pattern::find).transpose()?;
    let h = histogram_diff(
        two.b.index,
        two.c.index,
        &DiffOptions {
            grouping: super::histogram::grouping(d.group_by),
            sort: match d.sort {
                Sort::Shallow => DiffSort::Shallow,
                Sort::Objects => DiffSort::Objects,
                Sort::Retained => DiffSort::Retained,
                Sort::Percent => DiffSort::Percent,
            },
            filter: filter.as_ref(),
            min_objects: d.min_objects,
            min_shallow: d.min_shallow,
            min_retained: d.min_retained,
            retained: !d.no_retained,
            changed_only: !d.all,
        },
    )?;
    let (format, bs, cs) = env("verne-diff/1");
    let shown = limit_opt(d.limit).unwrap_or(usize::MAX);
    match ctx.format {
        Format::Json => ctx.list_json(
            &Envelope {
                format,
                baseline: a.baseline,
                dump: a.dump,
                baseline_stage: bs,
                stage: cs,
                result: HistJson {
                    objects_counted: h.objects_counted,
                    grouping: h.grouping,
                    sort: d.sort_name(),
                    filter: d.filter.as_deref(),
                    retained: h.retained,
                    baseline_totals: h.baseline,
                    totals: h.current,
                    groups: h.groups,
                    matching_groups: h.rows.len() as u64,
                    rows: h.rows.get(..shown.min(h.rows.len())).unwrap_or_default(),
                    more: h.rows.len() > shown,
                },
            },
            &["rows"],
        ),
        Format::Table => output::text(&histogram_table(&h, shown)),
    }
}

impl DiffArgs {
    fn sort_name(&self) -> &'static str {
        match self.sort {
            Sort::Shallow => "shallow",
            Sort::Objects => "objects",
            Sort::Retained => "retained",
            Sort::Percent => "percent",
        }
    }
}

#[derive(Serialize)]
struct HistJson<'r, 'v> {
    objects_counted: &'static str,
    grouping: verne_engine::HistogramGrouping,
    sort: &'static str,
    filter: Option<&'r str>,
    retained: bool,
    baseline_totals: verne_engine::DiffTotals,
    totals: verne_engine::DiffTotals,
    groups: u64,
    matching_groups: u64,
    rows: &'r [DiffRow<'v>],
    more: bool,
}

/// `verne diff --threads`: the rows shown, with the count of all of them.
#[derive(Serialize)]
struct ThreadsJson<'r, 'n> {
    #[serde(flatten)]
    diff: &'r ThreadDiff<'n>,
    total: usize,
    more: bool,
}

/// A signed count with separators (`+1,234`, `-5`, `0`).
fn signed_count(n: i64) -> String {
    let c = output::count(n.unsigned_abs());
    match n {
        0 => c,
        n if n < 0 => format!("-{c}"),
        _ => format!("+{c}"),
    }
}

fn histogram_table(h: &HistogramDiff<'_>, limit: usize) -> String {
    let matching = h.rows.len();
    let rows = h.rows.get(..limit.min(matching)).unwrap_or_default();
    let mut cols = vec![
        ("objects", Align::Right),
        ("+/- objects", Align::Right),
        ("shallow", Align::Right),
        ("+/- shallow", Align::Right),
        ("%", Align::Right),
    ];
    if h.retained {
        cols.push((">= retained", Align::Right));
        cols.push(("+/- retained", Align::Right));
    }
    cols.push((group_label(h.grouping), Align::Left));
    let mut t = Table::new(&cols);
    for r in rows {
        let cur = r.current;
        let mut cells = vec![
            output::count(cur.map_or(0, |s| s.objects)),
            signed_count(r.objects_delta),
            output::count(cur.map_or(0, |s| s.shallow_bytes)),
            signed_count(r.shallow_delta),
            match r.shallow_growth_percent {
                Some(p) => format!("{p:+.1}"),
                None => "new".to_owned(),
            },
        ];
        if h.retained {
            cells.push(output::count(
                cur.and_then(|s| s.retained_bytes).unwrap_or(0),
            ));
            cells.push(signed_count(r.retained_delta.unwrap_or(0)));
        }
        let mut label = match h.grouping {
            verne_engine::HistogramGrouping::Package if r.label.is_empty() => {
                "(no package)".to_owned()
            }
            _ => r.label.to_owned(),
        };
        if r.current.is_none() {
            label.push_str(" (gone)");
        }
        let defs = r.current.or(r.baseline).map_or(1, |s| s.definitions);
        if defs > 1 {
            let _ = write!(label, " ({defs} definitions)");
        }
        cells.push(label);
        t.row(cells);
    }
    let mut s = t.render();
    let _ = writeln!(
        s,
        "\n{} of {} changed groups shown ({} in either dump); objects {} -> {} ({}), \
         shallow {} -> {} ({})",
        rows.len(),
        output::count(matching as u64),
        output::count(h.groups),
        output::count(h.baseline.objects),
        output::count(h.current.objects),
        signed_count(delta(h.current.objects, h.baseline.objects)),
        output::bytes(h.baseline.shallow_bytes),
        output::bytes(h.current.shallow_bytes),
        SignedBytes(delta(h.current.shallow_bytes, h.baseline.shallow_bytes)),
    );
    s.push_str(if h.objects_counted == "reachable" {
        "reachable objects only (both dumps have the full stage)\n"
    } else {
        "all objects, unreachable ones included (`--full` counts reachable objects and \
         adds retained sizes)\n"
    });
    s
}

fn delta(c: u64, b: u64) -> i64 {
    i64::try_from(c)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(b).unwrap_or(i64::MAX))
}

fn group_label(g: verne_engine::HistogramGrouping) -> &'static str {
    use verne_engine::HistogramGrouping as G;
    match g {
        G::Class => "class",
        G::Superclass => "class (with its subclasses)",
        G::ClassLoader => "class loader (by class)",
        G::Package => "package",
    }
}

fn indent(depth: u32) -> String {
    "  ".repeat(usize::try_from(depth.saturating_sub(1).min(40)).unwrap_or(40))
}

fn dominator_table(t: &DomDiff<'_>) -> String {
    let mut s = format!(
        "top of the dominator tree by class: {} -> {} objects, reachable heap {} -> {}\n\n",
        output::count(t.baseline_top_level),
        output::count(t.current_top_level),
        output::bytes(t.baseline_reachable_bytes),
        output::bytes(t.current_reachable_bytes),
    );
    let mut tb = Table::new(&[
        ("retained", Align::Right),
        ("+/- retained", Align::Right),
        ("objects", Align::Right),
        ("+/- objects", Align::Right),
        ("class", Align::Left),
    ]);
    for n in &t.nodes {
        let mut label = format!("{}{}", indent(n.depth), n.label);
        if n.current.is_none() {
            label.push_str(" (gone)");
        } else if n.baseline.is_none() {
            label.push_str(" (new)");
        }
        tb.row(vec![
            output::count(n.current.map_or(0, |c| c.retained_bytes)),
            signed_count(n.retained_delta),
            output::count(n.current.map_or(0, |c| c.objects)),
            signed_count(n.objects_delta),
            label,
        ]);
    }
    s.push_str(&tb.render());
    s.push_str("\nlargest growth first; --depth for more levels, --limit for more rows\n");
    s
}

fn thread_table(t: &ThreadDiff<'_>) -> String {
    let mut tb = Table::new(&[
        ("retained", Align::Right),
        ("+/- retained", Align::Right),
        ("threads", Align::Right),
        ("", Align::Left),
        ("name", Align::Left),
    ]);
    for r in &t.rows {
        tb.row(vec![
            output::count(r.current.map_or(0, |c| c.retained_bytes)),
            signed_count(r.retained_delta),
            format!(
                "{} -> {}",
                r.baseline.map_or(0, |b| b.threads),
                r.current.map_or(0, |c| c.threads)
            ),
            match r.presence {
                Presence::Both => "",
                Presence::New => "new",
                Presence::Gone => "gone",
            }
            .to_owned(),
            r.name.unwrap_or("?").to_owned(),
        ]);
    }
    let mut s = tb.render();
    let _ = writeln!(
        s,
        "\n{} -> {} threads: {} names in both, {} new, {} gone; largest growth first",
        t.baseline_threads, t.current_threads, t.matched, t.new, t.gone
    );
    s
}

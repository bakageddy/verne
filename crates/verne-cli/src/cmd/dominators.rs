//! `verne dominators`: the top of the dominator tree, or what one object dominates, largest
//! retained size first, some levels deep; optionally grouped by class, class loader or package.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{
    DomOptions, DomTree, Grouping, ObjectKind, ObjectRef, RowFilter, dominators_where,
};

use super::{Context, Envelope, Filtered, Needs, Opened, RowFilterArgs, limit, object_id};
use crate::output::{self, Align, Format, Table};

/// `--group-by` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum GroupBy {
    Class,
    Loader,
    Package,
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) object: Option<&'a str>,
    pub(crate) depth: u32,
    pub(crate) limit: usize,
    pub(crate) group_by: Option<GroupBy>,
    pub(crate) rows: &'a RowFilterArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let pattern = a.rows.pattern()?;
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "dominators",
            build: a.full,
        },
        a.threads,
    )?;
    o.with(|q| {
        let root = a.object.map(|s| object_id(q.index, s)).transpose()?;
        let t = dominators_where(
            q.heap()?,
            root,
            &DomOptions {
                depth: a.depth.max(1),
                limit: limit(a.limit),
                grouping: match a.group_by {
                    None => Grouping::None,
                    Some(GroupBy::Class) => Grouping::Class,
                    Some(GroupBy::Loader) => Grouping::ClassLoader,
                    Some(GroupBy::Package) => Grouping::Package,
                },
            },
            &RowFilter {
                name: pattern.as_ref(),
                min_retained: a.rows.min_retained,
            },
        )?;
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-dominators/1",
                    dump: a.dump,
                    stage: o.stage(),
                    result: &Filtered {
                        result: &t,
                        filter: a.rows.filter.as_deref(),
                        min_retained: a.rows.min_retained,
                    },
                },
                &[if t.grouping == Grouping::None {
                    "rows"
                } else {
                    "groups"
                }],
            ),
            Format::Table => output::text(&table(&t)),
        }
    })
}

/// An object of the report's kind in one line.
pub(crate) fn object_ref(o: &ObjectRef<'_>) -> String {
    match (o.kind, o.describes) {
        (ObjectKind::Class, Some(d)) => format!("class {d} (id {})", o.id),
        _ => format!("{} (id {})", o.class, o.id),
    }
}

fn indent(depth: u32) -> String {
    "  ".repeat(usize::try_from(depth.saturating_sub(1).min(40)).unwrap_or(40))
}

fn table(t: &DomTree<'_>) -> String {
    let mut s = match &t.root {
        Some(r) => format!(
            "dominated by {} (retains {}): {} children\n\n",
            object_ref(r),
            output::count(r.retained_bytes),
            output::count(t.children)
        ),
        None => format!(
            "top of the dominator tree: {} objects\n\n",
            output::count(t.children)
        ),
    };
    if t.grouping == Grouping::None {
        let mut tb = Table::new(&[
            ("retained", Align::Right),
            ("%", Align::Right),
            ("shallow", Align::Right),
            ("objects", Align::Right),
            ("object", Align::Left),
        ]);
        for r in &t.rows {
            tb.row(vec![
                output::count(r.object.retained_bytes),
                format!("{:.2}", r.object.retained_percent),
                output::count(r.object.shallow_bytes),
                output::count(r.object.retained_objects),
                format!("{}{}", indent(r.depth), object_ref(&r.object)),
            ]);
        }
        s.push_str(&tb.render());
    } else {
        let mut tb = Table::new(&[
            ("retained", Align::Right),
            ("%", Align::Right),
            ("shallow", Align::Right),
            ("objects", Align::Right),
            ("group", Align::Left),
        ]);
        for g in &t.groups {
            let label = match (t.grouping, g.key_id) {
                (Grouping::ClassLoader, Some(id)) => format!("{} (id {id})", g.label),
                (Grouping::Package, _) if g.label.is_empty() => "(no package)".to_owned(),
                _ => g.label.to_owned(),
            };
            tb.row(vec![
                output::count(g.retained_bytes),
                format!("{:.2}", g.retained_percent),
                output::count(g.shallow_bytes),
                output::count(g.objects),
                format!("{}{label}", indent(g.depth)),
            ]);
        }
        s.push_str(&tb.render());
    }
    let _ = writeln!(
        s,
        "\nlargest first; --depth for more levels, --limit for more rows"
    );
    s
}

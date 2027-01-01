//! `verne instances`: the objects of a class, by name (optionally with its subclasses): with
//! the full stage the reachable ones, largest retained size first; with the graph stage every
//! one, in file order. Paged.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{InstanceOptions, InstancePage, RowFilter, instances_where};

use super::{Context, Envelope, Filtered, More, Needs, Opened, RowFilterArgs, brief, limit};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) class: &'a str,
    pub(crate) subclasses: bool,
    pub(crate) offset: u64,
    pub(crate) limit: usize,
    pub(crate) chars: usize,
    pub(crate) rows: &'a RowFilterArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let pattern = a.rows.pattern()?;
    let needs = if a.rows.min_retained > 0 {
        Needs::Full {
            what: "--min-retained",
            build: a.full,
        }
    } else if a.full {
        Needs::Full {
            what: "instances",
            build: true,
        }
    } else {
        Needs::Graph
    };
    let o = Opened::open(ctx, a.dump, needs, a.threads)?;
    o.with(|q| {
        let page = instances_where(
            &q.objects,
            a.class,
            &InstanceOptions {
                subclasses: a.subclasses,
                offset: a.offset,
                limit: limit(a.limit),
                string_chars: a.chars,
            },
            &RowFilter {
                name: pattern.as_ref(),
                min_retained: a.rows.min_retained,
            },
        )?;
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-instances/1",
                    dump: a.dump,
                    stage: o.stage(),
                    result: &More {
                        result: &Filtered {
                            result: &page,
                            filter: a.rows.filter.as_deref(),
                            min_retained: a.rows.min_retained,
                        },
                        more: a.offset.saturating_add(page.instances.len() as u64) < page.total,
                    },
                },
                &["instances"],
            ),
            Format::Table => output::text(&table(&page)),
        }
    })
}

fn table(p: &InstancePage<'_>) -> String {
    let mut s = String::new();
    for c in &p.classes {
        let _ = write!(
            s,
            "{} (class id {}): {} objects, {} shallow",
            c.class,
            c.class_id,
            output::count(c.objects),
            output::bytes(c.shallow_bytes)
        );
        if let Some(r) = c.retained_bytes {
            let _ = write!(s, ", {} retained", output::bytes(r));
        }
        s.push('\n');
    }
    s.push('\n');
    let with_retained = p.order == "retained";
    let mut cols = vec![("shallow", Align::Right)];
    if with_retained {
        cols.push(("retained", Align::Right));
    }
    cols.push(("object", Align::Left));
    let mut t = Table::new(&cols);
    for b in &p.instances {
        let mut row = vec![output::count(b.shallow_bytes)];
        if with_retained {
            row.push(output::count(b.retained_bytes.unwrap_or(0)));
        }
        row.push(brief(b));
        t.row(row);
    }
    s.push_str(&t.render());
    let _ = writeln!(
        s,
        "\n{} objects ({}), {} shown from {} on (--offset, --limit); {}",
        output::count(p.total),
        if p.objects_counted == "reachable" {
            "reachable ones"
        } else {
            "all, unreachable ones included"
        },
        p.instances.len(),
        p.offset,
        if with_retained {
            "largest retained first"
        } else {
            "in file order (run `verne index --full` for retained sizes)"
        }
    );
    s
}

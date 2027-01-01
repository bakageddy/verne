//! `verne loaders`: the class loaders, with their parent, the classes each defined and the
//! objects of those classes (Eclipse MAT's "Class Loader Explorer"); and
//! `verne duplicate-classes`: class names several loaders define.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{Query, class_loaders, duplicate_classes};

use super::{Context, Envelope, Needs, Opened, brief, limit_opt};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) limit: Option<usize>,
    pub(crate) threads: Option<usize>,
}

#[derive(serde::Serialize)]
struct LoaderList<'r, T> {
    total: usize,
    loaders: &'r [T],
    more: bool,
}

pub(crate) fn loaders(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let opened = Opened::open(ctx, a.dump, Needs::Graph, a.threads)?;
    opened.with(|q| print_loaders(ctx, a, opened, q))
}

fn print_loaders(
    ctx: &Context,
    a: &Args<'_>,
    opened: &Opened,
    q: &Query<'_, '_>,
) -> anyhow::Result<()> {
    let view = q.index;
    let rows = class_loaders(&q.objects)?;
    let shown = &rows[..limit_opt(a.limit).unwrap_or(usize::MAX).min(rows.len())];
    match ctx.format {
        Format::Json => ctx.list_json(
            &Envelope {
                format: "verne-loaders/1",
                dump: a.dump,
                stage: opened.stage(),
                result: &LoaderList {
                    total: rows.len(),
                    loaders: shown,
                    more: shown.len() < rows.len(),
                },
            },
            &["loaders"],
        ),
        Format::Table => {
            let with_retained = view.full.is_some();
            let mut cols = vec![
                ("classes", Align::Right),
                ("objects", Align::Right),
                ("shallow", Align::Right),
            ];
            if with_retained {
                cols.push(("retained", Align::Right));
            }
            cols.extend([("loader", Align::Left), ("parent", Align::Left)]);
            let mut table = Table::new(&cols);
            for r in shown {
                let mut cells = vec![
                    output::count(r.classes),
                    output::count(r.instances),
                    output::count(r.instances_shallow_bytes),
                ];
                if with_retained {
                    cells.push(output::count(r.loader.retained_bytes.unwrap_or(0)));
                }
                let mut name = brief(&r.loader);
                if let Some(n) = &r.name {
                    let _ = write!(name, " {n:?}");
                }
                cells.push(name);
                cells.push(
                    r.parent
                        .map_or_else(|| "-".to_owned(), |p| format!("id {p}")),
                );
                table.row(cells);
            }
            let mut s = table.render();
            let _ = writeln!(
                s,
                "\n{} of {} class loaders shown; objects: of the classes each defined{}",
                shown.len(),
                rows.len(),
                if with_retained {
                    " (reachable ones); retained: the loader object's"
                } else {
                    ""
                }
            );
            output::text(&s)
        }
    }
}
#[derive(serde::Serialize)]
struct Duplicates<'r, T> {
    total: usize,
    classes: &'r [T],
    more: bool,
}

pub(crate) fn duplicates(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let opened = Opened::open(ctx, a.dump, Needs::Graph, a.threads)?;
    opened.with(|q| print_duplicates(ctx, a, opened, q))
}

fn print_duplicates(
    ctx: &Context,
    a: &Args<'_>,
    opened: &Opened,
    q: &Query<'_, '_>,
) -> anyhow::Result<()> {
    let rows = duplicate_classes(q.index);
    let shown = &rows[..limit_opt(a.limit).unwrap_or(usize::MAX).min(rows.len())];
    match ctx.format {
        Format::Json => ctx.list_json(
            &Envelope {
                format: "verne-duplicate-classes/1",
                dump: a.dump,
                stage: opened.stage(),
                result: &Duplicates {
                    total: rows.len(),
                    classes: shown,
                    more: shown.len() < rows.len(),
                },
            },
            &["classes"],
        ),
        Format::Table => {
            let mut table = Table::new(&[
                ("objects", Align::Right),
                ("class id", Align::Right),
                ("class / loader", Align::Left),
            ]);
            for d in shown {
                table.row(vec![
                    String::new(),
                    String::new(),
                    format!("{} ({} definitions)", d.name, d.definitions.len()),
                ]);
                for x in &d.definitions {
                    table.row(vec![
                        output::count(x.instances),
                        x.class_id.to_string(),
                        match x.loader {
                            Some(l) => format!("  {} (id {l})", x.loader_class),
                            None => "  (no loader)".to_owned(),
                        },
                    ]);
                }
            }
            let mut s = table.render();
            let _ = writeln!(
                s,
                "\n{} of {} class names defined by more than one loader shown",
                shown.len(),
                rows.len()
            );
            output::text(&s)
        }
    }
}

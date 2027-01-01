//! `verne loaders`: the class loaders, with their parent, the classes each defined and the
//! objects of those classes (Eclipse MAT's "Class Loader Explorer").

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{DumpReader, Objects, class_loaders};

use super::{Context, Envelope, Needs, Opened, brief};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) limit: Option<usize>,
    pub(crate) threads: Option<usize>,
}

#[derive(serde::Serialize)]
struct Loaders<'r, T> {
    total: usize,
    loaders: &'r [T],
}

pub(crate) fn loaders(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let opened = Opened::open(ctx, a.dump, Needs::Graph, a.threads)?;
    let view = opened.index.view()?;
    let reader = DumpReader::new(&view, &opened.dump.src);
    let objects = Objects::new(&view, &reader);
    let rows = class_loaders(&objects)?;
    let shown = &rows[..a.limit.unwrap_or(usize::MAX).min(rows.len())];
    match ctx.format {
        Format::Json => output::serialize(&Envelope {
            format: "verne-loaders/1",
            dump: a.dump,
            stage: opened.stage(),
            result: &Loaders {
                total: rows.len(),
                loaders: shown,
            },
        }),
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

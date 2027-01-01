//! `verne big-drops`: accumulation points in the dominator tree, as Eclipse MAT's "Big Drops in
//! Dominator Tree" finds them.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value as Json, json};
use verne_engine::{JDK_CLASSES, Pattern, Query, big_drops, brief};

use super::{Context, Needs, Opened};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threshold: u32,
    pub(crate) skip: Option<&'a str>,
    pub(crate) no_skip: bool,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let skip_source = if a.no_skip {
        None
    } else {
        Some(a.skip.unwrap_or(JDK_CLASSES))
    };
    let skip = skip_source.map(Pattern::whole).transpose()?;
    let opened = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "big drops",
            build: a.full,
        },
        a.threads,
    )?;
    opened.with(|q| run_on(ctx, a, opened, q, skip.as_ref(), skip_source))
}

fn run_on(
    ctx: &Context,
    a: &Args<'_>,
    opened: &Opened,
    q: &Query<'_, '_>,
    skip: Option<&Pattern>,
    skip_source: Option<&str>,
) -> anyhow::Result<()> {
    let objects = q.objects;
    let found = big_drops(q.index, a.threshold, skip)?;
    let mut rows = Vec::with_capacity(found.drops.len());
    for d in &found.drops {
        rows.push((
            d,
            brief(&objects, d.object, 0)?,
            d.dominator.map(|x| brief(&objects, x, 0)).transpose()?,
        ));
    }
    match ctx.format {
        Format::Json => ctx.list_json(
            &json!({
                "format": "verne-big-drops/1",
                "dump": a.dump.display().to_string(),
                "stage": opened.stage(),
                "threshold_percent": a.threshold,
                "threshold_bytes": found.threshold_bytes,
                "used_heap_bytes": found.used_heap_bytes,
                "skip": skip_source,
                "drops": rows.iter().map(|(d, o, dom)| json!({
                    "object": o,
                    "children": d.children,
                    "dominator": dom,
                    "dominator_retained_bytes": d.dominator_retained_bytes,
                    "depth": d.depth,
                    "parent": d.parent,
                })).collect::<Vec<Json>>(),
            }),
            &["drops"],
        ),
        Format::Table => {
            let mut t = Table::new(&[
                ("retained", Align::Right),
                ("children", Align::Right),
                ("dom. retained", Align::Right),
                ("accumulation point / dominator", Align::Left),
            ]);
            for (d, o, dom) in &rows {
                let indent = "  ".repeat(d.depth as usize);
                t.row(vec![
                    output::count(d.retained_bytes),
                    output::count(d.children),
                    output::count(d.dominator_retained_bytes),
                    format!(
                        "{indent}{}  <- {}",
                        super::brief(o),
                        dom.as_ref()
                            .map_or_else(|| "<ROOT>".to_owned(), super::brief)
                    ),
                ]);
            }
            let mut s = t.render();
            let _ = writeln!(
                s,
                "\n{} accumulation points; threshold {}% of the used heap ({} of {}); \
                 dominators skip classes matching {}",
                rows.len(),
                a.threshold,
                output::bytes(found.threshold_bytes),
                output::bytes(found.used_heap_bytes),
                skip_source.unwrap_or("(nothing)")
            );
            output::text(&s)
        }
    }
}

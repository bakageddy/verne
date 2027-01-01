//! `verne top`: the top consumers, as Eclipse MAT's "Top Consumers": the biggest objects,
//! classes, class loaders and packages by retained size, over the whole heap or a set.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::json;
use verne_engine::{Query, TopGroup, brief, top_consumers};

use super::select::{SetArgs, summary_line};
use super::{Context, Needs, Opened};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) threshold: u32,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let opened = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "top consumers",
            build: a.full,
        },
        a.threads,
    )?;
    opened.with(|q| run_on(ctx, a, opened, q))
}

fn run_on(ctx: &Context, a: &Args<'_>, opened: &Opened, q: &Query<'_, '_>) -> anyhow::Result<()> {
    let view = q.index;
    let set = if a.set.is_empty() {
        None
    } else {
        Some(a.set.resolve(view)?)
    };
    let summary = set.as_ref().map(|s| a.set.summary(view, s));
    let top = top_consumers(view, set.as_ref(), a.threshold)?;
    let biggest = top
        .biggest_objects
        .iter()
        .map(|o| brief(&q.objects, o.id, 0))
        .collect::<Result<Vec<_>, _>>()?;
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-top/1",
            "dump": a.dump.display().to_string(),
            "stage": opened.stage(),
            "set": summary,
            "threshold_percent": a.threshold,
            "threshold_bytes": top.threshold_bytes,
            "objects": top.objects,
            "total_retained_bytes": top.total_retained_bytes,
            "biggest_objects": biggest,
            "classes": top.classes,
            "class_loaders": top.class_loaders,
            "packages": top.packages,
        })),
        Format::Table => output::text(&table(&top, &biggest, summary.as_ref(), a.threshold)),
    }
}

fn table(
    top: &verne_engine::TopConsumers<'_>,
    biggest: &[verne_engine::ObjectBrief<'_>],
    summary: Option<&super::select::SetSummary>,
    threshold: u32,
) -> String {
    let mut s = String::new();
    if let Some(sum) = summary {
        let _ = writeln!(s, "{}\n", summary_line(sum));
    }
    let pct = |r: u64| {
        #[allow(clippy::cast_precision_loss)] // a percentage
        let p = r as f64 * 100.0 / top.total_retained_bytes.max(1) as f64;
        format!("{p:.1}%")
    };
    s.push_str("biggest objects\n");
    let mut t = Table::new(&[
        ("retained", Align::Right),
        ("%", Align::Right),
        ("object", Align::Left),
    ]);
    for b in biggest {
        let r = b.retained_bytes.unwrap_or(0);
        t.row(vec![output::count(r), pct(r), super::brief(b)]);
    }
    s.push_str(&t.render());
    let groups = |title: &str, rows: &[TopGroup<'_>], s: &mut String| {
        let _ = writeln!(s, "\n{title}");
        let mut t = Table::new(&[
            ("objects", Align::Right),
            ("shallow", Align::Right),
            ("retained", Align::Right),
            ("%", Align::Right),
            ("name", Align::Left),
        ]);
        for g in rows {
            t.row(vec![
                output::count(g.objects),
                output::count(g.shallow_bytes),
                output::count(g.retained_bytes),
                pct(g.retained_bytes),
                match g.key_id {
                    Some(id) if title == "class loaders" => {
                        format!("{} (id {id})", g.label)
                    }
                    _ => g.label.to_owned(),
                },
            ]);
        }
        s.push_str(&t.render());
    };
    groups("classes", &top.classes, &mut s);
    groups("class loaders", &top.class_loaders, &mut s);
    s.push_str("\npackages\n");
    let mut t = Table::new(&[
        ("objects", Align::Right),
        ("retained", Align::Right),
        ("%", Align::Right),
        ("package", Align::Left),
    ]);
    for p in &top.packages {
        t.row(vec![
            output::count(p.objects),
            output::count(p.retained_bytes),
            pct(p.retained_bytes),
            format!("{}{}", "  ".repeat(p.depth as usize), p.name),
        ]);
    }
    s.push_str(&t.render());
    let _ = writeln!(
        s,
        "\n{} top-level objects retaining {}; listed: above {}% ({})",
        output::count(top.objects),
        output::bytes(top.total_retained_bytes),
        threshold,
        output::bytes(top.threshold_bytes)
    );
    s
}

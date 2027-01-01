//! `verne immediate-dominators`: who keeps a set of objects alive, by the dominator's class,
//! skipping JDK classes as Eclipse MAT's "Immediate Dominators" does.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::json;
use verne_engine::{JDK_CLASSES, Pattern, immediate_dominators};

use super::select::{SetArgs, summary_line};
use super::{CliError, Context, Needs, Opened, limit_opt};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) set: &'a SetArgs,
    pub(crate) skip: Option<&'a str>,
    pub(crate) no_skip: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    if a.set.is_empty() {
        anyhow::bail!(CliError::Usage(
            "give the set: --object, --class, --loader or --ids-from".to_owned()
        ));
    }
    let skip_source = if a.no_skip {
        None
    } else {
        Some(a.skip.unwrap_or(JDK_CLASSES))
    };
    let skip = skip_source.map(Pattern::whole).transpose()?;
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "immediate dominators",
            build: a.full,
        },
        a.threads,
    )?;
    o.with(|q| run_on(ctx, a, o, q.index, skip.as_ref(), skip_source))
}

fn run_on(
    ctx: &Context,
    a: &Args<'_>,
    o: &Opened,
    view: &verne_index::HeapView<'_>,
    skip: Option<&Pattern>,
    skip_source: Option<&str>,
) -> anyhow::Result<()> {
    let set = a.set.resolve(view)?;
    let summary = a.set.summary(view, &set);
    let doms = immediate_dominators(view, &set, skip)?;
    let shown = &doms.rows[..limit_opt(a.limit)
        .unwrap_or(usize::MAX)
        .min(doms.rows.len())];
    match ctx.format {
        Format::Json => ctx.list_json(
            &json!({
                "format": "verne-immediate-dominators/1",
                "dump": a.dump.display().to_string(),
                "stage": o.stage(),
                "set": summary,
                "skip": skip_source,
                "unreachable_members": doms.unreachable_members,
                "matching_classes": doms.rows.len(),
                "classes": shown,
                "more": shown.len() < doms.rows.len(),
            }),
            &["classes"],
        ),
        Format::Table => {
            let mut s = String::new();
            let _ = writeln!(s, "{}", summary_line(&summary));
            let _ = writeln!(
                s,
                "skipping dominators of classes matching: {}\n",
                skip_source.unwrap_or("(nothing)")
            );
            let mut t = Table::new(&[
                ("dominators", Align::Right),
                ("shallow", Align::Right),
                ("dominated", Align::Right),
                ("dom. shallow", Align::Right),
                ("dominator class", Align::Left),
            ]);
            for r in shown {
                t.row(vec![
                    output::count(r.dominators),
                    output::count(r.dominators_shallow_bytes),
                    output::count(r.dominated),
                    output::count(r.dominated_shallow_bytes),
                    r.class.to_owned(),
                ]);
            }
            s.push_str(&t.render());
            let _ = writeln!(
                s,
                "\n{} of {} classes shown; {} members not reachable (no dominator)",
                shown.len(),
                doms.rows.len(),
                output::count(doms.unreachable_members)
            );
            output::text(&s)
        }
    }
}

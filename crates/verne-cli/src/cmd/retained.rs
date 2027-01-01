//! `verne retained`: the retained set of a set of objects (Eclipse MAT's "Show Retained Set"
//! and "Calculate Precise Retained Size"): its precise size, the lower bound for comparison,
//! and the histogram of the objects it holds.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value as Json, json};
use verne_engine::{HistogramScope, retained_set_of};

use super::histogram::{HistArgs, table};
use super::select::{SetArgs, summary_line};
use super::{CliError, Context, Needs, Opened};
use crate::output::{self, Format};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) hist: &'a HistArgs,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    a.hist.check()?;
    if a.set.is_empty() {
        anyhow::bail!(CliError::Usage(
            "give the set: --object, --class, --loader or --ids-from".to_owned()
        ));
    }
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "retained sets",
            build: a.full,
        },
        a.threads,
    )?;
    o.with(|q| run_on(ctx, a, o, q.index))
}

fn run_on(
    ctx: &Context,
    a: &Args<'_>,
    o: &Opened,
    view: &verne_index::HeapView<'_>,
) -> anyhow::Result<()> {
    let set = a.set.resolve(view)?;
    let summary = a.set.summary(view, &set);
    let rs = retained_set_of(view, &set)?;
    let h = a.hist.query(view, HistogramScope::Set(&rs.objects))?;
    match ctx.format {
        Format::Json => {
            let mut m = serde_json::Map::new();
            m.insert("format".into(), json!("verne-retained/1"));
            m.insert("dump".into(), json!(a.dump.display().to_string()));
            m.insert("stage".into(), json!(o.stage()));
            m.insert("set".into(), json!(summary));
            m.insert("retained_objects".into(), json!(rs.objects.len()));
            m.insert("retained_bytes".into(), json!(rs.bytes));
            m.insert("lower_bound_bytes".into(), json!(rs.lower_bound_bytes));
            m.extend(a.hist.json_fields(&h));
            ctx.list_json(&Json::Object(m), &["classes"])
        }
        Format::Table => {
            let mut s = String::new();
            let _ = writeln!(s, "{}", summary_line(&summary));
            let _ = writeln!(
                s,
                "retains: {} objects, {} ({} bytes); lower bound {} ({} bytes)\n",
                output::count(rs.objects.len()),
                output::bytes(rs.bytes),
                output::count(rs.bytes),
                output::bytes(rs.lower_bound_bytes),
                output::count(rs.lower_bound_bytes),
            );
            s.push_str(&table(&h, a.hist.shown(), None));
            output::text(&s)
        }
    }
}

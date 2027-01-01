//! `verne system-properties`: the JVM's system properties (Eclipse MAT's System Properties),
//! by key.

use std::path::Path;

use verne_engine::{SystemProperties, system_properties};

use super::{Context, Envelope, Needs, Opened, brief};
use crate::output::{self, Format, Table};

pub(crate) fn run(ctx: &Context, dump: &Path, threads: Option<usize>) -> anyhow::Result<()> {
    let o = Opened::open(ctx, dump, Needs::Graph, threads)?;
    o.with(|q| {
        let Some(p) = system_properties(&q.objects)? else {
            anyhow::bail!(
                "the dump has no system properties verne can read (java.lang.System's props is \
                 missing, null or of no known layout)"
            );
        };
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-system-properties/1",
                    dump,
                    stage: o.stage(),
                    result: &p,
                },
                &["entries"],
            ),
            Format::Table => output::text(&table(&p)),
        }
    })
}

fn table(p: &SystemProperties<'_>) -> String {
    let mut s = format!(
        "{} properties in {} (java.lang.System.{})\n\n",
        p.entries.len(),
        brief(&p.properties),
        p.field
    );
    let mut t = Table::new(&[("Key", output::Align::Left), ("Value", output::Align::Left)]);
    let shown = |x: Option<&String>, address: u64| match x {
        Some(t) => format!("{t:?}"),
        None if address == 0 => "null".to_owned(),
        None => format!("(no string @ {address:#x})"),
    };
    for e in &p.entries {
        let mut v = shown(e.value.as_ref(), e.value_address);
        if !e.complete {
            v.push_str("...");
        }
        t.row(vec![shown(e.key.as_ref(), e.key_address), v]);
    }
    s.push_str(&t.render());
    s
}

//! `verne refs`: an object's outgoing references (the field or index holding each), or its
//! incoming ones (the referrer's field that points here; needs the full stage), paged.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{DumpReader, Objects, RefPage, incoming, outgoing};

use super::{Context, Envelope, Needs, Opened, brief, object_id};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) object: &'a str,
    pub(crate) incoming: bool,
    pub(crate) offset: u64,
    pub(crate) limit: usize,
    pub(crate) chars: usize,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs = if a.incoming || a.full {
        Needs::Full {
            what: if a.incoming { "refs --in" } else { "refs" },
            build: a.full,
        }
    } else {
        Needs::Graph
    };
    let o = Opened::open(ctx, a.dump, needs, a.threads)?;
    let view = o.index.view()?;
    let reader = DumpReader::new(&view, &o.dump.src);
    let objects = Objects::new(&view, &reader);
    let id = object_id(&view, a.object)?;
    let page = if a.incoming {
        incoming(&objects, id, a.offset, a.limit, a.chars)?
    } else {
        outgoing(&objects, id, a.offset, a.limit, a.chars)?
    };
    match ctx.format {
        Format::Json => output::serialize(&Envelope {
            format: "verne-refs/1",
            dump: a.dump,
            stage: o.stage(),
            result: &page,
        }),
        Format::Table => output::text(&table(&page)),
    }
}

fn table(p: &RefPage<'_>) -> String {
    let incoming = p.direction == "incoming";
    let mut s = format!(
        "{} references {} {}\n\n",
        if incoming { "incoming" } else { "outgoing" },
        if incoming { "to" } else { "of" },
        brief(&p.object)
    );
    let mut t = Table::new(&[
        (
            if incoming {
                "referrer's field"
            } else {
                "field"
            },
            Align::Left,
        ),
        ("retained", Align::Right),
        (if incoming { "referrer" } else { "object" }, Align::Left),
    ]);
    for r in &p.references {
        t.row(vec![
            r.via.to_string(),
            r.object
                .retained_bytes
                .map_or_else(String::new, output::count),
            brief(&r.object),
        ]);
    }
    s.push_str(&t.render());
    let shown = p.references.len() as u64;
    let unit = if incoming { "referrers" } else { "references" };
    let _ = writeln!(
        s,
        "\n{} {unit}; from {} on, {} rows shown (--offset, --limit)",
        output::count(p.total),
        p.offset,
        shown
    );
    if incoming {
        s.push_str("incoming references come from reachable objects only\n");
    }
    s
}

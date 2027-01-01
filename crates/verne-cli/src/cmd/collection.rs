//! `verne collection`: one collection's contents, paged (Eclipse MAT's Hash Entries, Extract
//! List Values and Hash Set Values): a map's entries, a list's or set's elements, in the
//! order the collection stores them.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{
    CollectionContents, ContentItem, DumpReader, NotACollection, Objects, collection_contents,
};

use super::{Context, Envelope, Needs, Opened, brief, object_id};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) object: &'a str,
    pub(crate) offset: u64,
    pub(crate) limit: usize,
    pub(crate) chars: usize,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs = if a.full {
        Needs::Full {
            what: "collection",
            build: true,
        }
    } else {
        Needs::Graph
    };
    let o = Opened::open(ctx, a.dump, needs, a.threads)?;
    let view = o.index.view()?;
    let reader = DumpReader::new(&view, &o.dump.src);
    let objects = Objects::new(&view, &reader);
    let id = object_id(&view, a.object)?;
    let page = match collection_contents(&objects, id, a.offset, a.limit, a.chars)? {
        Ok(p) => p,
        Err(NotACollection::Unknown) => {
            anyhow::bail!("object {id} is not a collection verne knows (see docs/mat-parity.md)")
        }
        Err(NotACollection::UnknownLayout(c)) => anyhow::bail!(
            "object {id} is a {c}, but its fields match no layout of that class verne knows"
        ),
        Err(NotACollection::NoContent(c)) => {
            anyhow::bail!("object {id} is read as a {c}, which has no contents to read (as in MAT)")
        }
    };
    match ctx.format {
        Format::Json => output::serialize(&Envelope {
            format: "verne-collection/1",
            dump: a.dump,
            stage: o.stage(),
            result: &page,
        }),
        Format::Table => output::text(&table(&page)),
    }
}

fn item(i: &ContentItem<'_>) -> String {
    match &i.object {
        // A string's brief shows its text already.
        Some(b) => match &i.label {
            Some(l) if b.string.is_none() && b.describes.is_none() => format!("{} {l:?}", brief(b)),
            _ => brief(b),
        },
        None if i.address == 0 => "null".to_owned(),
        None => format!("0x{:x} (not in the dump)", i.address),
    }
}

fn table(p: &CollectionContents<'_>) -> String {
    let mut s = format!("{}\n", brief(&p.collection));
    let opt = |v: Option<i64>| v.map_or_else(|| "-".to_owned(), |x| x.to_string());
    let ratio = |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |x| format!("{x:.3}"));
    let _ = writeln!(
        s,
        "read as {} ({:?}); size {}, capacity {}, fill ratio {}{}\n",
        p.layout,
        p.kind,
        opt(p.size),
        opt(p.capacity),
        ratio(p.fill_ratio),
        p.collision_ratio
            .map_or_else(String::new, |c| format!(", collision ratio {c:.3}")),
    );
    let map = p.members.iter().any(|m| m.key.is_some());
    let mut t = if map {
        Table::new(&[
            ("#", Align::Right),
            ("Key", Align::Left),
            ("Value", Align::Left),
        ])
    } else {
        Table::new(&[("#", Align::Right), ("Element", Align::Left)])
    };
    for (n, m) in (p.offset..).zip(&p.members) {
        let mut row = vec![n.to_string()];
        if let Some(k) = &m.key {
            row.push(item(k));
        }
        row.push(item(&m.value));
        t.row(row);
    }
    s.push_str(&t.render());
    if p.more {
        let _ = writeln!(s, "(more: --offset {})", p.offset + p.members.len() as u64);
    }
    s
}

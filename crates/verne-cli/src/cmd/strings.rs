//! The string commands (Eclipse MAT's "Java Basics" queries on strings):
//! `duplicate-strings`, `find-strings` and `char-array-waste`, over the heap or a set.

// Short names for the arguments, the opened dump and its query, as in every command.
#![allow(clippy::many_single_char_names)]

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value as Json, json};
use verne_engine::{
    CharArrayWaste, DuplicateStrings, FoundStrings, Pattern, StringsIn, char_array_waste,
    duplicate_strings, find_strings,
};

use super::select::{SetArgs, SetSummary, summary_line};
use super::{Context, Needs, Opened, brief};
use crate::output::{self, Align, Format, Table};

/// Which query.
pub(crate) enum Query<'a> {
    Duplicates {
        min_count: u64,
        limit: usize,
    },
    Find {
        pattern: &'a str,
        whole: bool,
        offset: u64,
        limit: usize,
    },
    Waste {
        min_waste: u64,
        limit: usize,
    },
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) query: Query<'a>,
    pub(crate) chars: usize,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs = if a.full {
        Needs::Full {
            what: "string queries",
            build: true,
        }
    } else {
        Needs::Graph
    };
    let opened = Opened::open(ctx, a.dump, needs, a.threads)?;
    opened.with(|q| run_on(ctx, a, opened, q))
}

fn run_on(
    ctx: &Context,
    a: &Args<'_>,
    opened: &Opened,
    q: &verne_engine::Query<'_, '_>,
) -> anyhow::Result<()> {
    let view = q.index;
    let set = if a.set.is_empty() {
        None
    } else {
        Some(a.set.resolve(view)?)
    };
    let summary = set.as_ref().map(|s| a.set.summary(view, s));
    let scope = set.as_ref().map_or(StringsIn::Heap, StringsIn::Set);
    let objects = q.objects;
    let threads = ctx.threads(a.threads);
    let reachable_only = view.full.is_some();
    let (format, result, text) = match a.query {
        Query::Duplicates { min_count, limit } => {
            let r = duplicate_strings(
                &objects,
                scope,
                min_count,
                super::limit(limit),
                a.chars,
                threads,
            )?;
            let mut v = serde_json::to_value(&r)?;
            v["min_count"] = json!(min_count.max(2));
            v["more"] = json!((r.rows.len() as u64) < r.groups);
            ("verne-duplicate-strings/1", v, duplicates_table(&r))
        }
        Query::Find {
            pattern,
            whole,
            offset,
            limit,
        } => {
            let p = if whole {
                Pattern::whole(pattern)?
            } else {
                Pattern::find(pattern)?
            };
            let limit = super::limit(limit);
            let r = find_strings(&objects, scope, &p, offset, limit, a.chars, threads)?;
            let mut v = serde_json::to_value(&r)?;
            v["pattern"] = json!(pattern);
            v["whole"] = json!(whole);
            v["more"] = json!(offset.saturating_add(r.page.len() as u64) < r.matches);
            ("verne-find-strings/1", v, found_table(&r))
        }
        Query::Waste { min_waste, limit } => {
            let r = char_array_waste(&objects, scope, min_waste, super::limit(limit), threads)?;
            let mut v = serde_json::to_value(&r)?;
            v["more"] = json!((r.rows.len() as u64) < r.arrays);
            ("verne-char-array-waste/1", v, waste_table(&r))
        }
    };
    match ctx.format {
        Format::Json => {
            let mut m = serde_json::Map::new();
            m.insert("format".into(), json!(format));
            m.insert("dump".into(), json!(a.dump.display().to_string()));
            m.insert("stage".into(), json!(opened.stage()));
            m.insert("set".into(), json!(summary));
            m.insert("reachable_only".into(), json!(reachable_only));
            if let Json::Object(r) = result {
                m.extend(r);
            }
            let rows = match a.query {
                Query::Find { .. } => "page",
                Query::Duplicates { .. } | Query::Waste { .. } => "rows",
            };
            ctx.list_json(&Json::Object(m), &[rows])
        }
        Format::Table => {
            let mut s = header(summary.as_ref(), reachable_only);
            s.push_str(&text);
            output::text(&s)
        }
    }
}

fn header(summary: Option<&SetSummary>, reachable_only: bool) -> String {
    let mut s = String::new();
    if let Some(sum) = summary {
        let _ = writeln!(s, "{}", summary_line(sum));
    } else if !reachable_only {
        s.push_str("Every string in the dump, unreachable ones included (graph stage).\n");
    }
    s
}

fn duplicates_table(r: &DuplicateStrings) -> String {
    let mut s = format!(
        "{} strings read; {} texts held by {} strings waste {}\n\n",
        output::count(r.strings),
        output::count(r.groups),
        output::count(r.duplicated_strings),
        output::bytes(r.wasted_bytes),
    );
    let mut t = Table::new(&[
        ("Wasted", Align::Right),
        ("Strings", Align::Right),
        ("Arrays", Align::Right),
        ("Length", Align::Right),
        ("Text", Align::Left),
    ]);
    for row in &r.rows {
        let mut text = format!("{:?}", row.text);
        if !row.complete {
            text.push_str("...");
        }
        t.row(vec![
            output::bytes(row.wasted_bytes),
            output::count(row.strings),
            output::count(row.value_arrays),
            row.length.to_string(),
            text,
        ]);
    }
    s.push_str(&t.render());
    if (r.rows.len() as u64) < r.groups {
        let _ = writeln!(s, "({} more texts)", r.groups - r.rows.len() as u64);
    }
    s
}

fn found_table(r: &FoundStrings<'_>) -> String {
    let mut s = format!(
        "{} of {} strings match\n\n",
        output::count(r.matches),
        output::count(r.strings)
    );
    for (n, b) in (r.offset..).zip(&r.page) {
        let _ = writeln!(s, "{n:>6}  {}", brief(b));
    }
    let next = r.offset + r.page.len() as u64;
    if next < r.matches {
        let _ = writeln!(s, "(more: --offset {next})");
    }
    s
}

fn waste_table(r: &CharArrayWaste) -> String {
    if !r.applies {
        return format!(
            "This dump's strings ({} layout) own their whole character arrays: none can be \
             partly unused.\n",
            r.layout.name()
        );
    }
    let mut s = format!(
        "{} char[]s leave {} characters unused ({}){}\n\n",
        output::count(r.arrays),
        output::count(r.unused_chars),
        output::bytes(r.wasted_bytes),
        if r.referrers_checked {
            ""
        } else {
            "; referrers other than strings not checked (graph stage)"
        },
    );
    let mut t = Table::new(&[
        ("Array", Align::Right),
        ("Length", Align::Right),
        ("Unused", Align::Right),
        ("Wasted", Align::Right),
        ("Strings", Align::Right),
    ]);
    for row in &r.rows {
        t.row(vec![
            row.array.to_string(),
            output::count(row.length),
            output::count(row.unused_chars),
            output::bytes(row.wasted_bytes),
            output::count(row.strings),
        ]);
    }
    s.push_str(&t.render());
    if (r.rows.len() as u64) < r.arrays {
        let _ = writeln!(s, "({} more arrays)", r.arrays - r.rows.len() as u64);
    }
    s
}

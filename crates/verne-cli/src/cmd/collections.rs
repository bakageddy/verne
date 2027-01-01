//! The whole-heap collection and array commands (Eclipse MAT's "Java Collections" queries):
//! `collections-by-size`, `collection-fill`, `map-collisions`, `arrays-by-size`, `array-fill`
//! and `constant-arrays`, over the heap or a set.
//!
//! With the graph stage only, every object in the dump is read, unreachable ones included
//! (the output says so); with the full stage, the reachable ones, as MAT does.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value as Json, json};
use verne_engine::{
    ArraysBySize, CollectionCounts, CollectionScope, ConstantArrays, Ratios, ValueView,
    array_fill_ratio, arrays_by_size, collection_fill_ratio, collections_by_size, constant_arrays,
    map_collision_ratio,
};

use super::select::{SetArgs, SetSummary, summary_line};
use super::{Context, Needs, Opened};
use crate::output::{self, Align, Format, Table};

/// Which query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Query {
    BySize,
    Fill,
    Collisions,
    ArraysBySize,
    ArrayFill,
    Constant,
}

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) query: Query,
    /// Buckets per unit of the ratio queries.
    pub(crate) segments: u32,
    /// Rows shown by the table (JSON has them all).
    pub(crate) limit: Option<usize>,
    pub(crate) set: &'a SetArgs,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs = if a.full {
        Needs::Full {
            what: "collection queries",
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
    let scope = set
        .as_ref()
        .map_or(CollectionScope::Heap, CollectionScope::Set);
    let objects = q.objects;
    let threads = ctx.threads(a.threads);
    let reachable_only = view.full.is_some();
    let limit = super::limit_opt(a.limit);
    let (format, mut result, text) = match a.query {
        Query::BySize => {
            let r = collections_by_size(&objects, scope, threads)?;
            let text = by_size_table(&r, limit);
            (
                "verne-collections-by-size/1",
                serde_json::to_value(&r)?,
                text,
            )
        }
        Query::Fill => {
            let r = collection_fill_ratio(&objects, scope, a.segments, threads)?;
            let text = ratio_table(&r, "Fill ratio", true);
            ("verne-collection-fill/1", serde_json::to_value(&r)?, text)
        }
        Query::Collisions => {
            let r = map_collision_ratio(&objects, scope, a.segments, threads)?;
            let text = ratio_table(&r, "Collision ratio", false);
            ("verne-map-collisions/1", serde_json::to_value(&r)?, text)
        }
        Query::ArraysBySize => {
            let r = arrays_by_size(&objects, scope, threads)?;
            let text = arrays_table(&r, limit);
            ("verne-arrays-by-size/1", serde_json::to_value(&r)?, text)
        }
        Query::ArrayFill => {
            let r = array_fill_ratio(&objects, scope, a.segments, threads)?;
            let text = ratio_table(&r, "Fill ratio", true);
            ("verne-array-fill/1", serde_json::to_value(&r)?, text)
        }
        Query::Constant => {
            let r = constant_arrays(&objects, scope, threads)?;
            let text = constant_table(&r, limit);
            ("verne-constant-arrays/1", serde_json::to_value(&r)?, text)
        }
    };
    // The lists by size and of constant arrays: at most --limit rows, the count of all of them.
    if matches!(
        a.query,
        Query::BySize | Query::ArraysBySize | Query::Constant
    ) && let Some(Json::Array(rows)) = result.get_mut("rows")
    {
        let total = rows.len();
        rows.truncate(limit.unwrap_or(usize::MAX));
        let more = rows.len() < total;
        result["total"] = json!(total);
        result["more"] = json!(more);
    }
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
            ctx.list_json(&Json::Object(m), &["rows"])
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
        s.push_str("Every object in the dump, unreachable ones included (graph stage).\n");
    }
    s
}

fn counts_line(c: &CollectionCounts) -> String {
    let mut s = format!("{} collections read", output::count(c.collections));
    if c.unknown_layout > 0 {
        let _ = write!(
            s,
            "; {} of a known class in a layout this JDK does not match",
            output::count(c.unknown_layout)
        );
    }
    if c.skipped > 0 {
        let _ = write!(s, "; {} with no content to read", output::count(c.skipped));
    }
    s.push('\n');
    s
}

fn by_size_table(r: &verne_engine::CollectionsBySize, limit: Option<usize>) -> String {
    let mut s = counts_line(&r.counts);
    let _ = writeln!(
        s,
        "{} empty collections, {} shallow\n",
        output::count(r.empty_objects),
        output::bytes(r.empty_shallow_bytes)
    );
    let mut t = Table::new(&[
        ("Size", Align::Right),
        ("Objects", Align::Right),
        ("Shallow", Align::Right),
    ]);
    for row in r.rows.iter().take(limit.unwrap_or(usize::MAX)) {
        t.row(vec![
            row.size.to_string(),
            output::count(row.objects),
            output::bytes(row.shallow_bytes),
        ]);
    }
    s.push_str(&t.render());
    more(&mut s, r.rows.len(), limit, "sizes");
    s
}

fn more(s: &mut String, rows: usize, limit: Option<usize>, what: &str) {
    if let Some(l) = limit
        && rows > l
    {
        let _ = writeln!(s, "({} more {what})", rows - l);
    }
}

fn arrays_table(r: &ArraysBySize, limit: Option<usize>) -> String {
    let mut s = format!("{} arrays read\n\n", output::count(r.counts.arrays));
    let mut t = Table::new(&[
        ("Length", Align::Right),
        ("Size of one", Align::Right),
        ("Objects", Align::Right),
        ("Shallow", Align::Right),
    ]);
    for row in r.rows.iter().take(limit.unwrap_or(usize::MAX)) {
        t.row(vec![
            row.length.to_string(),
            output::bytes(row.instance_bytes),
            output::count(row.objects),
            output::bytes(row.shallow_bytes),
        ]);
    }
    s.push_str(&t.render());
    more(&mut s, r.rows.len(), limit, "groups");
    s
}

fn constant_table(r: &ConstantArrays, limit: Option<usize>) -> String {
    let mut s = format!(
        "{} primitive arrays read, {} of more than one element",
        output::count(r.counts.arrays),
        output::count(r.candidates)
    );
    if r.counts.without_data > 0 {
        let _ = write!(
            s,
            "; {} written without their elements",
            output::count(r.counts.without_data)
        );
    }
    s.push_str("\n\n");
    let mut t = Table::new(&[
        ("Type", Align::Left),
        ("Length", Align::Right),
        ("Value", Align::Left),
        ("Objects", Align::Right),
        ("Shallow", Align::Right),
    ]);
    for row in r.rows.iter().take(limit.unwrap_or(usize::MAX)) {
        t.row(vec![
            row.element.to_owned(),
            row.length.to_string(),
            super::value(&ValueView::Primitive(row.value)),
            output::count(row.objects),
            output::bytes(row.shallow_bytes),
        ]);
    }
    s.push_str(&t.render());
    more(&mut s, r.rows.len(), limit, "groups");
    s
}

/// A bucket's bound as MAT prints it (at most five decimals), `> upper` for the overflow.
fn bound(v: f64, upper: f64) -> String {
    if v.to_bits() == f64::MAX.to_bits() {
        return format!("> {upper}");
    }
    let t = format!("{v:.5}");
    let t = t.trim_end_matches('0').trim_end_matches('.');
    t.to_string()
}

fn ratio_table(r: &Ratios, title: &'static str, wasted: bool) -> String {
    let mut s = counts_line(&r.counts);
    let _ = writeln!(s, "{} bucketed\n", output::count(r.bucketed));
    let mut cols = vec![
        (title, Align::Right),
        ("Objects", Align::Right),
        ("Shallow", Align::Right),
    ];
    if wasted {
        cols.push(("Wasted", Align::Right));
    }
    let mut t = Table::new(&cols);
    for row in &r.rows {
        let mut cells = vec![
            bound(row.upper, r.upper_bound),
            output::count(row.objects),
            output::bytes(row.shallow_bytes),
        ];
        if wasted {
            cells.push(output::bytes(row.wasted_bytes.unwrap_or(0)));
        }
        t.row(cells);
    }
    s.push_str(&t.render());
    s
}

#[cfg(test)]
mod tests {
    use super::bound;

    #[test]
    fn bounds_print_as_mat_does() {
        assert_eq!(bound(0.399_999_999_999_999_9, 1.0), "0.4");
        assert_eq!(bound(0.0, 1.0), "0");
        assert_eq!(bound(1.0, 1.0), "1");
        assert_eq!(bound(f64::MAX, 5.0), "> 5");
    }
}

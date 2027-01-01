//! `verne roots`: the GC roots by kind, then class, with counts and sizes; or with `--kind`,
//! the objects of one kind, a page at a time.

// Short names for the arguments, the opened dump and its query, as in every command.
#![allow(clippy::many_single_char_names)]

use std::fmt::Write as _;
use std::path::Path;

use serde_json::json;
use verne_engine::{
    At, ObjectBrief, Query, brief, gc_roots, root_kind, root_objects, thread_roots, thread_scoped,
};

use super::{Context, Needs, Opened, limit};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) kind: Option<&'a str>,
    pub(crate) offset: u64,
    pub(crate) limit: usize,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let o = Opened::open(ctx, a.dump, Needs::Graph, a.threads)?;
    o.with(|q| match a.kind {
        Some(kind) => one_kind(ctx, a, o, q, kind),
        None => all_kinds(ctx, a, o, q),
    })
}

/// The objects of one kind.
fn one_kind(
    ctx: &Context,
    a: &Args<'_>,
    o: &Opened,
    q: &Query<'_, '_>,
    kind: &str,
) -> anyhow::Result<()> {
    let view = q.index;
    let set = root_objects(view, kind)?;
    let ids = set.page(view, a.offset, limit(a.limit));
    let page: Vec<ObjectBrief<'_>> = ids
        .iter()
        .map(|&id| brief(&q.objects, id, 0))
        .collect::<Result<_, _>>()?;
    let k = root_kind(kind)?;
    // The threads' names only for the kinds that have threads (a read of each thread's name).
    let names = if thread_scoped(k) && !ids.is_empty() {
        Some(o.session.thread_names()?)
    } else {
        None
    };
    let held = thread_roots(view, Some(q.stacks), names, k, &ids);
    match ctx.format {
        Format::Json => ctx.list_json(
            &json!({
                "format": "verne-root-objects/1",
                "dump": a.dump.display().to_string(),
                "stage": o.stage(),
                "kind": kind,
                "total": set.len(),
                "offset": a.offset,
                "objects": page,
                "more": a.offset.saturating_add(page.len() as u64) < set.len(),
                "thread_scoped": thread_scoped(k),
                "thread_roots": held,
            }),
            &["objects"],
        ),
        Format::Table => {
            let with_retained = view.full.is_some();
            let mut cols = vec![("shallow", Align::Right)];
            if with_retained {
                cols.push(("retained", Align::Right));
            }
            cols.push(("object", Align::Left));
            let mut t = Table::new(&cols);
            for b in &page {
                let mut row = vec![output::count(b.shallow_bytes)];
                if with_retained {
                    row.push(output::count(b.retained_bytes.unwrap_or(0)));
                }
                row.push(super::brief(b));
                t.row(row);
                for h in held.iter().filter(|h| h.object == b.id) {
                    let mut line = match h.thread {
                        Some(th) => {
                            format!("  thread {:?} (id {th})", h.thread_name.unwrap_or("?"))
                        }
                        None => "  thread not in the dump".to_owned(),
                    };
                    match (&h.frame, h.frame_depth) {
                        (Some(f), _) => {
                            let _ = write!(line, ", frame {} at {}", f.depth, At(f));
                        }
                        (None, Some(d)) => {
                            let _ = write!(line, ", frame {d}");
                        }
                        (None, None) => {}
                    }
                    let mut cells = vec![String::new(); cols.len() - 1];
                    cells.push(line);
                    t.row(cells);
                }
            }
            let mut s = t.render();
            let _ = writeln!(
                s,
                "\n{} objects held by {kind} roots, {} shown from {} on (--offset, --limit)",
                output::count(set.len()),
                page.len(),
                a.offset
            );
            output::text(&s)
        }
    }
}

/// Every kind, with its classes.
fn all_kinds(ctx: &Context, a: &Args<'_>, o: &Opened, q: &Query<'_, '_>) -> anyhow::Result<()> {
    let view = q.index;
    let roots = gc_roots(view);
    match ctx.format {
        Format::Json => ctx.list_json(
            &super::Envelope {
                format: "verne-roots/1",
                dump: a.dump,
                stage: o.stage(),
                result: &roots,
            },
            &["kinds"],
        ),
        Format::Table => {
            let with_retained = view.full.is_some();
            let mut cols = vec![
                ("records", Align::Right),
                ("objects", Align::Right),
                ("shallow", Align::Right),
            ];
            if with_retained {
                cols.push(("retained", Align::Right));
            }
            cols.push(("kind / class", Align::Left));
            let mut t = Table::new(&cols);
            let sizes = |shallow: u64, retained: Option<u64>| {
                let mut cells = vec![output::count(shallow)];
                if with_retained {
                    cells.push(output::count(retained.unwrap_or(0)));
                }
                cells
            };
            for k in &roots.kinds {
                let mut row = vec![output::count(k.records), output::count(k.objects)];
                row.extend(sizes(k.shallow_bytes, k.retained_bytes));
                row.push(k.kind.to_owned());
                t.row(row);
                let per_kind = limit(a.limit);
                for c in k.classes.iter().take(per_kind) {
                    let mut row = vec![String::new(), output::count(c.objects)];
                    row.extend(sizes(c.shallow_bytes, c.retained_bytes));
                    row.push(format!("  {}", c.class));
                    t.row(row);
                }
                if k.classes.len() > per_kind {
                    t.row(
                        vec![String::new(); cols.len() - 1]
                            .into_iter()
                            .chain([format!("  ({} more classes)", k.classes.len() - per_kind)])
                            .collect(),
                    );
                }
            }
            let mut s = t.render();
            let _ = writeln!(
                s,
                "\n{} root records, {} distinct objects; {} records without their object, {} \
                 thread roots without their thread{}",
                output::count(roots.records),
                output::count(roots.objects),
                output::count(roots.missing_objects),
                output::count(roots.lost_thread_locals),
                if roots.synthesized_sticky_classes > 0 {
                    format!(
                        "; {} sticky-class roots added (the dump had none)",
                        output::count(roots.synthesized_sticky_classes)
                    )
                } else {
                    String::new()
                }
            );
            if with_retained {
                s.push_str("retained: each object's own, added up\n");
            }
            output::text(&s)
        }
    }
}

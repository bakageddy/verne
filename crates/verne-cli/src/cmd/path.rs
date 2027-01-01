//! `verne path`: what keeps an object alive. The shortest path from a GC root, or with `--all`
//! the merged tree of shortest paths from every root that reaches it. Weak, soft and phantom
//! referents are left out as Eclipse MAT does by default, unless `--include-weak`; `--exclude`
//! leaves out more references.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{
    At, Excludes, GcRootPath, MergedPaths, PATH_EXCLUDES, PathOptions, PathThread, Query,
    merged_paths, path_to_root, thread_frame,
};

use super::{Context, Envelope, Needs, Opened, brief, limit, object_id};
use crate::output::{self, Format};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) object: &'a str,
    pub(crate) all: bool,
    pub(crate) include_weak: bool,
    pub(crate) exclude: &'a [String],
    pub(crate) limit: usize,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "path",
            build: a.full,
        },
        a.threads,
    )?;
    o.with(|q| run_on(ctx, a, o, q))
}

fn run_on(ctx: &Context, a: &Args<'_>, o: &Opened, q: &Query<'_, '_>) -> anyhow::Result<()> {
    let objects = q.objects;
    let id = object_id(q.index, a.object)?;
    let heap = q.heap()?;
    let stacks = q.stacks;
    let frames = |t: u32, d: u32| thread_frame(heap, stacks, t, d);
    // MAT's list unless --include-weak, then the --exclude entries.
    let entries: Vec<&str> = (if a.include_weak {
        &[][..]
    } else {
        PATH_EXCLUDES
    })
    .iter()
    .copied()
    .chain(a.exclude.iter().map(String::as_str))
    .collect();
    let mat = Excludes::from_entries(objects, &entries)?;
    let filter = &mat;
    let opts = PathOptions {
        max_paths: limit(a.limit),
        ..PathOptions::default()
    };
    let excludes = !a.include_weak;
    if a.all {
        let m = merged_paths(&objects, filter, excludes, &frames, id, &opts)?;
        if let Some(e) = mat.take_error() {
            return Err(e.into());
        }
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-paths/1",
                    dump: a.dump,
                    stage: o.stage(),
                    result: &m,
                },
                &["nodes"],
            ),
            Format::Table => output::text(&merged_table(&m)),
        }
    } else {
        let p = path_to_root(&objects, filter, excludes, &frames, id, &opts)?;
        if let Some(e) = mat.take_error() {
            return Err(e.into());
        }
        match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-path/1",
                    dump: a.dump,
                    stage: o.stage(),
                    result: &p,
                },
                &["steps"],
            ),
            Format::Table => output::text(&path_table(&p)),
        }
    }
}

fn thread_line(t: &PathThread<'_>) -> String {
    let mut s = format!(
        "thread {:?} (id {})",
        t.name.as_deref().unwrap_or("?"),
        t.thread
    );
    if let Some(k) = t.root_kind {
        let _ = write!(s, ", {k}");
    }
    if let Some(f) = &t.frame {
        let _ = write!(s, " in frame {} at {}", f.depth, At(f));
    }
    s
}

fn status_note(status: verne_engine::PathStatus, excludes: bool) -> String {
    let weak = if excludes {
        "; weak, soft and phantom referents left out (--include-weak to follow them)"
    } else {
        "; every reference followed"
    };
    match status {
        verne_engine::PathStatus::Found => format!("path found{weak}\n"),
        verne_engine::PathStatus::SearchLimit => {
            format!("the search stopped at its limit before reaching a GC root{weak}\n")
        }
        verne_engine::PathStatus::NotFound => {
            format!("no path from a GC root (the object is unreachable){weak}\n")
        }
    }
}

fn path_table(p: &GcRootPath<'_, '_>) -> String {
    let mut s = String::new();
    if !p.root_kinds.is_empty() {
        let _ = writeln!(s, "GC root: {}", p.root_kinds.join(", "));
    }
    if let Some(t) = &p.thread {
        let _ = writeln!(s, "held by {}", thread_line(t));
    }
    if !s.is_empty() {
        s.push('\n');
    }
    for (i, step) in p.steps.iter().enumerate() {
        let ret = step
            .object
            .retained_bytes
            .map_or_else(String::new, |r| format!("  [retains {}]", output::count(r)));
        let _ = writeln!(s, "{}{}{ret}", "  ".repeat(i.min(40)), brief(&step.object));
        if let Some(v) = &step.via {
            let _ = writeln!(s, "{}  via {v}", "  ".repeat(i.min(40)));
        }
    }
    s.push('\n');
    s.push_str(&status_note(p.status, p.excludes_weak_references));
    s
}

fn merged_table(m: &MergedPaths<'_, '_>) -> String {
    let mut s = String::new();
    for n in &m.nodes {
        let indent = "  ".repeat(usize::try_from(n.depth.min(40)).unwrap_or(40));
        let via = n.via.map_or_else(String::new, |v| format!("{v} of "));
        let _ = write!(s, "{indent}{via}{}", brief(&n.object));
        if !n.root_kinds.is_empty() {
            let _ = write!(s, "  [GC root: {}]", n.root_kinds.join(", "));
        }
        s.push('\n');
        if let Some(t) = &n.thread {
            let _ = writeln!(s, "{indent}  {}", thread_line(t));
        }
    }
    let _ = writeln!(
        s,
        "\n{} paths{}",
        m.paths,
        if m.truncated {
            " (stopped at a limit; --limit for more)"
        } else {
            ""
        }
    );
    s.push_str(&status_note(m.status, m.excludes_weak_references));
    s
}

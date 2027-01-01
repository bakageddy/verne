//! `verne threads`: every thread with its name, class and retained size; or one thread (by id,
//! address or name) with its stack and the objects each frame holds. The report's thread
//! section, on its own.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{
    At, Local, Objects, Options, Query, Thread, ThreadAttributes, ThreadNames, thread,
    thread_attributes, thread_name, thread_objects, threads,
};

use super::dominators::object_ref;
use super::{CliError, Context, Envelope, Needs, Opened, object_id};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) thread: Option<&'a str>,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

/// A thread and what its object says of it.
#[derive(serde::Serialize)]
struct Row<'r, 'a> {
    #[serde(flatten)]
    thread: &'r Thread<'a>,
    #[serde(flatten)]
    attributes: ThreadAttributes<'a>,
}

#[derive(serde::Serialize)]
struct List<'r, 'a> {
    threads: Vec<Row<'r, 'a>>,
}

#[derive(serde::Serialize)]
struct One<'r, 'a> {
    thread: Row<'r, 'a>,
}

fn row<'r, 'a>(objects: &Objects<'a, '_>, thread: &'r Thread<'a>) -> anyhow::Result<Row<'r, 'a>> {
    Ok(Row {
        thread,
        attributes: thread_attributes(objects, thread.object.id)?,
    })
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let o = Opened::open(
        ctx,
        a.dump,
        Needs::Full {
            what: "threads",
            build: a.full,
        },
        a.threads,
    )?;
    o.with(|q| run_on(ctx, a, o, q))
}

fn run_on(ctx: &Context, a: &Args<'_>, o: &Opened, q: &Query<'_, '_>) -> anyhow::Result<()> {
    let heap = q.heap()?;
    let stacks = q.stacks;
    let all = thread_objects(heap);
    let names = ThreadNames::resolve(&all, |t| thread_name(&q.objects, t))?;
    let opts = Options {
        thread_details: 0,
        ..Options::default()
    };
    let Some(arg) = a.thread else {
        let list = threads(heap, Some(stacks), &names, &opts);
        let rows = list
            .iter()
            .map(|t| row(&q.objects, t))
            .collect::<anyhow::Result<Vec<_>>>()?;
        return match ctx.format {
            Format::Json => ctx.list_json(
                &Envelope {
                    format: "verne-threads/1",
                    dump: a.dump,
                    stage: o.stage(),
                    result: &List { threads: rows },
                },
                &["threads"],
            ),
            Format::Table => output::text(&list_table(&rows)),
        };
    };
    let id = match object_id(q.index, arg) {
        Ok(id) => id,
        Err(_) => all
            .iter()
            .copied()
            .find(|&t| names.get(t) == Some(arg))
            .ok_or_else(|| CliError::BadObject(arg.to_owned()))?,
    };
    let t = thread(heap, Some(stacks), &names, id, &opts)
        .ok_or_else(|| anyhow::anyhow!("object {id} is not a thread (no thread-object root)"))?;
    match ctx.format {
        Format::Json => ctx.list_json(
            &Envelope {
                format: "verne-thread/1",
                dump: a.dump,
                stage: o.stage(),
                result: &One {
                    thread: row(&q.objects, &t)?,
                },
            },
            &["thread", "frames"],
        ),
        Format::Table => output::text(&one_table(&row(&q.objects, &t)?)),
    }
}

/// `RUNNABLE`, `daemon`, `priority 5`, as far as the thread object says.
fn attribute_cells(a: &ThreadAttributes<'_>) -> [String; 4] {
    let opt = |v: Option<String>| v.unwrap_or_else(|| "?".to_owned());
    [
        opt(a.tid.map(|t| t.to_string())),
        opt(a.state.map(|s| s.name().to_owned())),
        opt(a.daemon.map(|d| if d { "daemon" } else { "" }.to_owned())),
        opt(a.priority.map(|p| p.to_string())),
    ]
}

fn list_table(list: &[Row<'_, '_>]) -> String {
    let mut t = Table::new(&[
        ("retained", Align::Right),
        ("%", Align::Right),
        ("id", Align::Right),
        ("tid", Align::Right),
        ("state", Align::Left),
        ("daemon", Align::Left),
        ("prio", Align::Right),
        ("class", Align::Left),
        ("name", Align::Left),
    ]);
    for r in list {
        let th = r.thread;
        let [tid, state, daemon, prio] = attribute_cells(&r.attributes);
        t.row(vec![
            output::count(th.object.retained_bytes),
            format!("{:.2}", th.object.retained_percent),
            th.object.id.to_string(),
            tid,
            state,
            daemon,
            prio,
            th.object.class.to_owned(),
            th.name.unwrap_or("?").to_owned(),
        ]);
    }
    let mut s = t.render();
    let _ = writeln!(
        s,
        "\n{} threads, largest retained first; `verne threads <dump> <id or name>` for a stack",
        list.len()
    );
    s
}

fn locals(s: &mut String, list: &[Local<'_>], indent: &str) {
    for l in list {
        let _ = writeln!(
            s,
            "{indent}{} [{}] retains {}{}",
            object_ref(&l.object),
            l.root_kind,
            output::count(l.object.retained_bytes),
            if l.dominated_by_thread {
                ", only through this thread"
            } else {
                ""
            }
        );
    }
}

fn one_table(r: &Row<'_, '_>) -> String {
    let t = r.thread;
    let [tid, state, daemon, prio] = attribute_cells(&r.attributes);
    let daemon = if daemon.is_empty() {
        "not daemon"
    } else {
        &daemon
    };
    let mut s = format!(
        "thread {:?}: {} retains {} ({:.2}% of the heap)\n",
        t.name.unwrap_or("?"),
        object_ref(&t.object),
        output::count(t.object.retained_bytes),
        t.object.retained_percent
    );
    let _ = writeln!(s, "tid {tid}, {state}, {daemon}, priority {prio}");
    if let Some(l) = &r.attributes.context_class_loader {
        let _ = writeln!(s, "context class loader: {} (id {})", l.class, l.id);
    }
    s.push('\n');
    if t.frames.is_empty() {
        s.push_str("no stack trace in the dump\n");
    }
    for f in &t.frames {
        let _ = writeln!(s, "  at {}", At(&f.frame));
        locals(&mut s, &f.objects, "      ");
    }
    if !t.other_locals.is_empty() {
        s.push_str("\n  held by root records without a frame:\n");
        locals(&mut s, &t.other_locals, "      ");
    }
    s
}

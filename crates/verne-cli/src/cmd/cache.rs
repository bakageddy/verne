//! `verne cache ls|rm|gc`: the indexes in the index root.

use std::fmt::Write as _;

use serde_json::{Value as Json, json};
use verne_store::index::{IndexInfo, IndexState};

use super::{Context, age, unix_ms};
use crate::output::{self, Align, Format, Table};

fn info_json(i: &IndexInfo) -> Json {
    let (state, dump_path, stage_name, reason) = match &i.state {
        IndexState::Complete {
            dump_path, stage, ..
        } => (
            "complete",
            Some(dump_path.as_str()),
            Some(stage.name()),
            None,
        ),
        IndexState::Unreadable { reason } => ("unreadable", None, None, Some(reason.as_str())),
    };
    json!({
        "name": i.name,
        "dir": i.dir.display().to_string(),
        "state": state,
        "stage": stage_name,
        "dump": dump_path,
        "unreadable_because": reason,
        "bytes": i.bytes,
        "last_used_unix_ms": unix_ms(i.last_used),
    })
}

fn table(list: &[IndexInfo]) -> String {
    let mut t = Table::new(&[
        ("name", Align::Left),
        ("stage", Align::Left),
        ("size", Align::Right),
        ("used", Align::Right),
        ("dump", Align::Left),
    ]);
    for i in list {
        let (stage, dump) = match &i.state {
            IndexState::Complete {
                dump_path, stage, ..
            } => (stage.name().to_owned(), dump_path.clone()),
            IndexState::Unreadable { reason } => ("unreadable".to_owned(), reason.clone()),
        };
        t.row(vec![
            i.name.clone(),
            stage,
            output::bytes(i.bytes),
            format!("{} ago", age(i.last_used)),
            dump,
        ]);
    }
    t.render()
}

/// `verne cache ls`.
pub(crate) fn ls(ctx: &Context) -> anyhow::Result<()> {
    let list = ctx.root.list()?;
    let total: u64 = list.iter().map(|i| i.bytes).sum();
    match ctx.format {
        Format::Json => ctx.list_json(
            &json!({
                "format": "verne-cache-ls/1",
                "root": ctx.root.dir().display().to_string(),
                "bytes": total,
                "indexes": list.iter().map(info_json).collect::<Vec<_>>(),
            }),
            &["indexes"],
        ),
        Format::Table => {
            let mut s = format!("root  {}\n", ctx.root.dir().display());
            if list.is_empty() {
                s.push_str("no indexes\n");
            } else {
                s.push('\n');
                s.push_str(&table(&list));
                let _ = writeln!(s, "\n{} indexes, {}", list.len(), output::bytes(total));
            }
            output::text(&s)
        }
    }
}

/// `verne cache rm [NAME...] [--all]`.
pub(crate) fn rm(ctx: &Context, names: &[String], all: bool) -> anyhow::Result<()> {
    let targets: Vec<String> = if all {
        ctx.root.list()?.into_iter().map(|i| i.name).collect()
    } else {
        names.to_vec()
    };
    let mut removed = Vec::new();
    let mut missing = Vec::new();
    for n in &targets {
        if ctx.root.remove(n)? {
            removed.push(n.as_str());
        } else {
            missing.push(n.as_str());
        }
    }
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-cache-rm/1",
            "removed": removed,
            "missing": missing,
        })),
        Format::Table => {
            let mut s = String::new();
            for n in &removed {
                let _ = writeln!(s, "removed {n}");
            }
            for n in &missing {
                let _ = writeln!(s, "no index {n}");
            }
            if targets.is_empty() {
                s.push_str("nothing to remove\n");
            }
            output::text(&s)
        }
    }
}

/// `verne cache gc --max-size SIZE`.
pub(crate) fn gc(ctx: &Context, max_size: u64) -> anyhow::Result<()> {
    let ev = ctx.root.evict_to(max_size)?;
    for (i, e) in &ev.skipped {
        output::note(&format!("kept {}: {e}", i.name));
    }
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-cache-gc/1",
            "max_bytes": max_size,
            "removed": ev.removed.iter().map(info_json).collect::<Vec<_>>(),
            "skipped": ev.skipped.iter().map(|(i, e)| json!({
                "name": i.name, "reason": format!("{e}"),
            })).collect::<Vec<_>>(),
            "bytes_left": ev.bytes_left,
        })),
        Format::Table => {
            let mut s = String::new();
            for i in &ev.removed {
                let _ = writeln!(s, "removed {} ({})", i.name, output::bytes(i.bytes));
            }
            let _ = writeln!(
                s,
                "{} removed, {} left",
                ev.removed.len(),
                output::bytes(ev.bytes_left)
            );
            output::text(&s)
        }
    }
}

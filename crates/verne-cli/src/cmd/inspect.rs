//! `verne inspect`: one object in full: class chain, sizes, dominator, fields and their values,
//! array elements, a class's statics and loader, a thread's name.

use std::fmt::Write as _;
use std::path::Path;

use verne_engine::{Dominator, DumpReader, InspectOptions, Inspection, Objects, inspect};

use super::{Context, Envelope, Needs, Opened, brief, object_id, value};
use crate::output::{self, Align, Format, Table};

pub(crate) struct Args<'a> {
    pub(crate) dump: &'a Path,
    pub(crate) object: &'a str,
    pub(crate) elements: u64,
    pub(crate) chars: usize,
    pub(crate) full: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(ctx: &Context, a: &Args<'_>) -> anyhow::Result<()> {
    let needs = if a.full {
        Needs::Full {
            what: "inspect",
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
    let r = inspect(
        &objects,
        id,
        &InspectOptions {
            elements: a.elements,
            string_chars: a.chars,
        },
    )?;
    match ctx.format {
        Format::Json => output::serialize(&Envelope {
            format: "verne-inspect/1",
            dump: a.dump,
            stage: o.stage(),
            result: &r,
        }),
        Format::Table => output::text(&table(&r)),
    }
}

#[allow(clippy::too_many_lines)] // one section per kind of object
fn table(r: &Inspection<'_>) -> String {
    let b = &r.object;
    let mut rows = vec![
        ("object", brief(b)),
        ("kind", format!("{:?}", b.kind).to_lowercase()),
        ("class", r.class_chain.join(" < ")),
        ("shallow", output::count(b.shallow_bytes)),
    ];
    if let Some(ret) = b.retained_bytes {
        rows.push((
            "retained",
            format!(
                "{} ({} objects)",
                output::count(ret),
                output::count(r.retained_objects.unwrap_or(0))
            ),
        ));
    }
    match &r.dominator {
        Some(Dominator::Root) => rows.push(("dominator", "<root> (top level)".to_owned())),
        Some(Dominator::Object(d)) => rows.push(("dominator", brief(d))),
        Some(Dominator::Unreachable) => rows.push(("dominator", "unreachable".to_owned())),
        None => rows.push(("retained", "needs the full stage (--full)".to_owned())),
    }
    if !r.gc_roots.is_empty() {
        rows.push(("gc root", r.gc_roots.join(", ")));
    }
    if let Some(n) = &r.thread_name {
        rows.push(("thread", n.clone()));
    }
    let mut s = output::fields(&rows);
    if !r.fields.is_empty() {
        let mut t = Table::new(&[
            ("declared in", Align::Left),
            ("field", Align::Left),
            ("type", Align::Left),
            ("value", Align::Left),
        ]);
        for f in &r.fields {
            t.row(vec![
                f.declared_in.to_owned(),
                f.name.to_string(),
                f.ty.name().to_owned(),
                value(&f.value),
            ]);
        }
        s.push('\n');
        s.push_str(&t.render());
    }
    if let Some(arr) = &r.array {
        let _ = writeln!(
            s,
            "\n{} elements of type {}{}",
            output::count(arr.length),
            arr.element_type,
            if (arr.elements.len() as u64) < arr.length {
                format!(", the first {} shown", arr.elements.len())
            } else {
                String::new()
            }
        );
        let mut t = Table::new(&[("index", Align::Right), ("value", Align::Left)]);
        for e in &arr.elements {
            t.row(vec![e.index.to_string(), value(&e.value)]);
        }
        s.push_str(&t.render());
    }
    if let Some(c) = &r.class {
        let mut rows = vec![("describes", c.name.to_owned())];
        if let Some(sup) = &c.superclass {
            rows.push(("superclass", brief(sup)));
        }
        if let Some(l) = &c.class_loader {
            rows.push(("class loader", brief(l)));
        }
        rows.push(("instance size", c.declared_instance_size.to_string()));
        rows.push(("instance shallow", c.instance_shallow_bytes.to_string()));
        rows.push(("instances", output::count(c.instances)));
        s.push('\n');
        s.push_str(&output::fields(&rows));
        if !c.statics.is_empty() {
            let mut t = Table::new(&[
                ("static", Align::Left),
                ("type", Align::Left),
                ("value", Align::Left),
            ]);
            for f in &c.statics {
                t.row(vec![
                    f.name.to_string(),
                    f.ty.name().to_owned(),
                    value(&f.value),
                ]);
            }
            s.push('\n');
            s.push_str(&t.render());
        }
        if !c.instance_fields.is_empty() {
            let mut t = Table::new(&[("instance field", Align::Left), ("type", Align::Left)]);
            for f in &c.instance_fields {
                t.row(vec![f.name.to_string(), f.ty.to_owned()]);
            }
            s.push('\n');
            s.push_str(&t.render());
        }
    }
    s
}

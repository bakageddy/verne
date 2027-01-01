//! The report for a person: the verdict paragraph and the plain-text report. Both are written
//! straight into the formatter; nothing is rendered into an intermediate string.

use std::fmt::{self, Display, Formatter, Write as _};

use serde::{Serialize, Serializer};

use crate::report::{
    Accumulation, Frame, KeptAlive, Local, ObjectKind, ObjectRef, PathStatus, Report, Suspect,
    SuspectKind, Thread,
};

/// A formatted value on the stack, so width and alignment (`{:>12}`) apply to it.
struct Small {
    buf: [u8; 48],
    len: usize,
}

impl fmt::Write for Small {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        let dst = self.buf.get_mut(self.len..end).ok_or(fmt::Error)?;
        dst.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Formats `args` into a [`Small`] and pads it as `f` asks.
fn pad(f: &mut Formatter<'_>, args: fmt::Arguments<'_>) -> fmt::Result {
    let mut s = Small {
        buf: [0; 48],
        len: 0,
    };
    s.write_fmt(args)?;
    let text = s
        .buf
        .get(..s.len)
        .and_then(|b| std::str::from_utf8(b).ok())
        .ok_or(fmt::Error)?;
    f.pad(text)
}

/// Bytes in binary units (`18.4 MiB`).
#[derive(Debug, Clone, Copy)]
pub struct Bytes(pub u64);

impl Display for Bytes {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
        if self.0 < 1024 {
            return pad(f, format_args!("{} B", self.0));
        }
        let mut v = self.0 as f64 / 1024.0;
        let mut unit = 0;
        while v >= 1024.0 && unit + 1 < UNITS.len() {
            v /= 1024.0;
            unit += 1;
        }
        pad(
            f,
            format_args!("{v:.1} {}", UNITS.get(unit).copied().unwrap_or("?")),
        )
    }
}

/// A count with thousands separators (`46,200,000`).
#[derive(Debug, Clone, Copy)]
pub struct Count(pub u64);

impl Display for Count {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // Groups of three digits, most significant first.
        let mut groups = [0u16; 7];
        let (mut v, mut n) = (self.0, 0);
        loop {
            if let Some(g) = groups.get_mut(n) {
                *g = u16::try_from(v % 1000).unwrap_or(0);
            }
            n += 1;
            v /= 1000;
            if v == 0 {
                break;
            }
        }
        let mut s = Small {
            buf: [0; 48],
            len: 0,
        };
        for i in (0..n).rev() {
            let g = groups.get(i).copied().unwrap_or(0);
            if i + 1 == n {
                write!(s, "{g}")?;
            } else {
                write!(s, ",{g:03}")?;
            }
        }
        let text = s
            .buf
            .get(..s.len)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or(fmt::Error)?;
        f.pad(text)
    }
}

/// A share in percent (`94.7%`).
#[derive(Debug, Clone, Copy)]
struct Pct(f64);

impl Display for Pct {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.0 > 0.0 && self.0 < 0.1 {
            f.pad("<0.1%")
        } else {
            pad(f, format_args!("{:.1}%", self.0))
        }
    }
}

/// An object in words: `class fixture.Roots (id 29)`, `java.util.HashMap (id 7)`.
#[derive(Debug, Clone, Copy)]
struct Obj<'r, 'a>(&'r ObjectRef<'a>);

impl Display for Obj<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let o = self.0;
        match (o.kind, o.describes) {
            (ObjectKind::Class, Some(name)) => write!(f, "class {name} (id {})", o.id),
            (ObjectKind::ClassLoader, _) => write!(f, "class loader {} (id {})", o.class, o.id),
            (ObjectKind::Thread, _) => write!(f, "thread object {} (id {})", o.class, o.id),
            _ => write!(f, "{} (id {})", o.class, o.id),
        }
    }
}

/// `java.lang.Thread.run(Thread.java:1583)`.
#[derive(Debug, Clone, Copy)]
pub struct At<'r, 'a>(pub &'r Frame<'a>);

impl Display for At<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let fr = self.0;
        write!(f, "{}.{}(", fr.class, fr.method)?;
        match (fr.source, fr.line) {
            (Some(s), l) if l > 0 => write!(f, "{s}:{l}")?,
            (_, -2) => f.write_str("compiled")?,
            (_, -3) => f.write_str("native")?,
            (Some(s), _) => write!(f, "{s}")?,
            (None, _) => f.write_str("unknown")?,
        }
        f.write_char(')')
    }
}

/// A frame as the text report writes it: `java.lang.Thread.run(Thread.java:1583)`.
impl Display for Frame<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        At(self).fmt(f)
    }
}

/// A list in words: `a, b and c`.
fn list<T>(
    f: &mut Formatter<'_>,
    items: &[T],
    one: impl Fn(&mut Formatter<'_>, &T) -> fmt::Result,
) -> fmt::Result {
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(if i + 1 == items.len() { " and " } else { ", " })?;
        }
        one(f, x)?;
    }
    Ok(())
}

/// The one-paragraph answer: the most likely leak, how much it holds, where it accumulates and
/// what keeps it alive; or that no retainer reaches the threshold, with the largest few.
#[derive(Debug, Clone, Copy)]
pub struct Verdict<'r, 'a>(pub &'r Report<'a>);

impl Serialize for Verdict<'_, '_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl Display for Verdict<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let r = self.0;
        let heap = Bytes(r.summary.reachable_bytes);
        let Some(s) = r.suspects.first() else {
            write!(
                f,
                "No single retainer holds {}% ({}) or more of the {heap} reachable heap.",
                r.options.threshold_percent,
                Bytes(r.threshold_bytes)
            )?;
            if !r.top_objects.is_empty() {
                f.write_str(" The largest top-level objects are ")?;
                let n = r.top_objects.len().min(3);
                list(f, r.top_objects.get(..n).unwrap_or_default(), |f, o| {
                    write!(
                        f,
                        "{} with {} ({})",
                        Obj(o),
                        Bytes(o.retained_bytes),
                        Pct(o.retained_percent)
                    )
                })?;
                f.write_char('.')?;
            }
            if let Some(c) = r.top_classes.first() {
                write!(
                    f,
                    " The class whose instances retain most is {} ({} instances, {}, {}).",
                    c.class,
                    Count(c.instances),
                    Bytes(c.retained_bytes),
                    Pct(c.retained_percent)
                )?;
            }
            return Ok(());
        };
        suspect_sentence(f, s, heap)?;
        accumulation_sentence(f, s)?;
        kept_alive_sentence(f, &s.kept_alive_by)?;
        match r.suspects.len() {
            1 => {}
            2 => f.write_str(" One more suspect follows.")?,
            n => write!(f, " {} more suspects follow.", n - 1)?,
        }
        Ok(())
    }
}

fn suspect_sentence(f: &mut Formatter<'_>, s: &Suspect<'_>, heap: Bytes) -> fmt::Result {
    let (bytes, pct) = (Bytes(s.retained_bytes), Pct(s.retained_percent));
    match (s.kind, &s.object, &s.group) {
        (SuspectKind::Thread, Some(o), _) => write!(
            f,
            "The most likely leak is thread \"{}\" ({}), which keeps {bytes} alive, {pct} of the \
             {heap} reachable heap.",
            s.thread_name.unwrap_or("(unnamed)"),
            Obj(o)
        ),
        (_, Some(o), _) => write!(
            f,
            "The most likely leak is one {}, which keeps {bytes} alive, {pct} of the {heap} \
             reachable heap.",
            Obj(o)
        ),
        (_, None, Some(g)) => write!(
            f,
            "The most likely leak is {} instances of {} that together keep {bytes} alive, {pct} \
             of the {heap} reachable heap; the largest, {}, holds {}.",
            Count(g.instances),
            g.class,
            Obj(&g.largest),
            Bytes(g.largest.retained_bytes)
        ),
        _ => write!(f, "The most likely leak keeps {bytes} alive ({pct})."),
    }
}

fn holds_words(f: &mut Formatter<'_>, a: &Accumulation<'_>) -> fmt::Result {
    let n = a.holds.len().min(3);
    if n == 0 {
        return Ok(());
    }
    f.write_str(", mostly ")?;
    list(f, a.holds.get(..n).unwrap_or_default(), |f, c| {
        write!(f, "{} {} ({})", Count(c.objects), c.class, Pct(c.percent))
    })
}

fn accumulation_sentence(f: &mut Formatter<'_>, s: &Suspect<'_>) -> fmt::Result {
    let a = &s.accumulation;
    let p = &a.point;
    if let Some(run) = &a.linked_run {
        write!(
            f,
            " The memory is spread along a chain of {} {} objects that starts at {}",
            Count(run.objects),
            run.class,
            Obj(p)
        )?;
        if a.depth > 0 {
            write!(f, ", {} levels down", Count(a.depth))?;
        }
    } else if a.depth == 0 {
        write!(
            f,
            " It holds the memory itself, not through one child: {} objects",
            Count(p.retained_objects)
        )?;
    } else {
        write!(
            f,
            " The memory accumulates {} levels down, in {}, which retains {} ({})",
            Count(a.depth),
            Obj(p),
            Bytes(p.retained_bytes),
            Pct(p.retained_percent)
        )?;
    }
    holds_words(f, a)?;
    f.write_char('.')
}

fn kept_alive_sentence(f: &mut Formatter<'_>, k: &KeptAlive<'_>) -> fmt::Result {
    match (k.status, k.path.first()) {
        (PathStatus::Found, Some(root)) => {
            let kinds = if k.root_kinds.is_empty() {
                "a".to_owned()
            } else {
                k.root_kinds.join("/")
            };
            if k.path.len() == 1 {
                write!(f, " It is itself a GC root ({kinds}).")?;
            } else {
                write!(f, " It is kept alive by the {kinds} GC root {}", Obj(root))?;
                if let Some(t) = &k.thread {
                    match t.name {
                        Some(n) => write!(f, ", thread \"{n}\"")?,
                        None => f.write_str(", an unnamed thread")?,
                    }
                    match &t.frame {
                        Some(fr) => write!(f, ", in a local variable of {}", At(fr))?,
                        None if t.root_kind.is_some() => {
                            write!(f, ", through a {} root", t.root_kind.unwrap_or("?"))?;
                        }
                        None => f.write_str(", through a field")?,
                    }
                }
                match k.path.len() - 1 {
                    1 => f.write_str(", which refers to it directly.")?,
                    n => write!(f, ", {n} references away.")?,
                }
            }
        }
        (PathStatus::SearchLimit, _) => {
            f.write_str(" No path from a GC root was found within the search limit.")?;
        }
        _ => f.write_str(" No path from a GC root was found.")?,
    }
    if let Some(l) = &k.class_loader {
        write!(f, " Its class loader is {}.", Obj(l))?;
    }
    Ok(())
}

/// Writes `text` wrapped at `width` columns, every line indented by `indent`.
fn wrap(f: &mut Formatter<'_>, text: &str, indent: &str, width: usize) -> fmt::Result {
    let mut col = 0;
    for word in text.split_whitespace() {
        if col > 0 && col + 1 + word.len() > width {
            f.write_char('\n')?;
            col = 0;
        }
        if col == 0 {
            f.write_str(indent)?;
            col = indent.len();
        } else {
            f.write_char(' ')?;
            col += 1;
        }
        f.write_str(word)?;
        col += word.len();
    }
    f.write_char('\n')
}

/// The whole report as plain text.
#[derive(Debug, Clone, Copy)]
pub struct TextReport<'r, 'a> {
    pub report: &'r Report<'a>,
    /// Threads listed (all of them are in the JSON).
    pub thread_rows: usize,
}

impl<'r, 'a> TextReport<'r, 'a> {
    pub fn new(report: &'r Report<'a>) -> Self {
        Self {
            report,
            thread_rows: 20,
        }
    }
}

const WIDTH: usize = 100;

impl Display for TextReport<'_, '_> {
    #[allow(clippy::too_many_lines)] // the report's sections in order
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let r = self.report;
        f.write_str("Verdict\n")?;
        // The paragraph is built once to wrap it (a few hundred bytes).
        wrap(f, &Verdict(r).to_string(), "  ", WIDTH)?;

        let s = &r.summary;
        f.write_str("\nSummary\n")?;
        writeln!(
            f,
            "  Reachable heap      {} in {} objects",
            Bytes(s.reachable_bytes),
            Count(s.reachable_objects)
        )?;
        writeln!(
            f,
            "  Unreachable         {} in {} objects (not in any retained size)",
            Bytes(s.unreachable_bytes),
            Count(s.unreachable_objects)
        )?;
        writeln!(f, "  Classes             {}", Count(s.classes))?;
        writeln!(f, "  Top-level objects   {}", Count(s.top_level_objects))?;
        writeln!(f, "  Threads             {}", Count(s.threads))?;
        f.write_str("  GC roots            ")?;
        for (i, c) in s.gc_roots.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{} {}", c.kind, Count(c.roots))?;
            if c.thread_local > 0 {
                write!(f, " (+{} thread-local)", Count(c.thread_local))?;
            }
        }
        f.write_char('\n')?;

        writeln!(
            f,
            "\nSuspects (at least {}% of the reachable heap, {})",
            r.options.threshold_percent,
            Bytes(r.threshold_bytes)
        )?;
        if r.suspects.is_empty() {
            f.write_str("  none\n")?;
        }
        for (i, sus) in r.suspects.iter().enumerate() {
            suspect(f, i + 1, sus)?;
        }

        writeln!(
            f,
            "\nThreads ({}, largest retained size first)",
            Count(s.threads)
        )?;
        if !r.threads.is_empty() {
            writeln!(
                f,
                "  {:>12} {:>7}  {:<40} name",
                "retained", "share", "class"
            )?;
        }
        for t in r.threads.iter().take(self.thread_rows) {
            writeln!(
                f,
                "  {:>12} {:>7}  {:<40} {}{}",
                Bytes(t.object.retained_bytes),
                Pct(t.object.retained_percent),
                t.object.class,
                t.name.unwrap_or("(unnamed)"),
                if t.is_suspect { "  [suspect]" } else { "" }
            )?;
        }
        if r.threads.len() > self.thread_rows {
            writeln!(
                f,
                "  ... and {} more (all are in --format json)",
                Count((r.threads.len() - self.thread_rows) as u64)
            )?;
        }
        for t in r.threads.iter().filter(|t| t.detailed) {
            thread(f, t)?;
        }

        f.write_str(
            "\nTop classes by retained size (instances not inside another of their class)\n",
        )?;
        writeln!(
            f,
            "  {:>12} {:>7} {:>12}  class",
            "retained", "share", "instances"
        )?;
        for c in &r.top_classes {
            writeln!(
                f,
                "  {:>12} {:>7} {:>12}  {}",
                Bytes(c.retained_bytes),
                Pct(c.retained_percent),
                Count(c.instances),
                c.class
            )?;
        }
        f.write_str("\nTop top-level objects by retained size\n")?;
        writeln!(
            f,
            "  {:>12} {:>7} {:>12}  object",
            "retained", "share", "objects"
        )?;
        for o in &r.top_objects {
            object_row(f, o)?;
        }
        Ok(())
    }
}

fn object_row(f: &mut Formatter<'_>, o: &ObjectRef<'_>) -> fmt::Result {
    writeln!(
        f,
        "  {:>12} {:>7} {:>12}  {}",
        Bytes(o.retained_bytes),
        Pct(o.retained_percent),
        Count(o.retained_objects),
        Obj(o)
    )
}

#[allow(clippy::too_many_lines)] // one suspect's parts in order
fn suspect(f: &mut Formatter<'_>, n: usize, s: &Suspect<'_>) -> fmt::Result {
    let (bytes, pct) = (Bytes(s.retained_bytes), Pct(s.retained_percent));
    match (&s.object, &s.group) {
        (Some(o), _) if s.kind == SuspectKind::Thread => writeln!(
            f,
            "\n  {n}. thread \"{}\", {}: retains {bytes} ({pct})",
            s.thread_name.unwrap_or("(unnamed)"),
            Obj(o)
        )?,
        (Some(o), _) => writeln!(f, "\n  {n}. {}: retains {bytes} ({pct})", Obj(o))?,
        (None, Some(g)) => writeln!(
            f,
            "\n  {n}. {} instances of {}: retain {bytes} ({pct}) together; the largest is {}, {}",
            Count(g.instances),
            g.class,
            Obj(&g.largest),
            Bytes(g.largest.retained_bytes)
        )?,
        (None, None) => writeln!(f, "\n  {n}. retains {bytes} ({pct})")?,
    }
    let a = &s.accumulation;
    if a.depth == 0 {
        f.write_str("     Accumulation point: the object itself\n")?;
    } else {
        writeln!(
            f,
            "     Accumulation point, {} levels down: {}, retains {} ({})",
            Count(a.depth),
            Obj(&a.point),
            Bytes(a.point.retained_bytes),
            Pct(a.point.retained_percent)
        )?;
    }
    if let Some(run) = &a.linked_run {
        writeln!(
            f,
            "     It heads a chain of {} {} objects, each dominating the next.",
            Count(run.objects),
            run.class
        )?;
    }
    if a.chain.len() > 1 {
        f.write_str("     Dominator chain (largest objects on it):\n")?;
        let mut last = 0;
        for l in &a.chain {
            if l.depth > last + 1 {
                writeln!(f, "       {:>8}  ...", "")?;
            }
            last = l.depth;
            writeln!(
                f,
                "       {:>8}  {}, shallow {}, retains {}",
                Count(l.depth),
                Obj(&l.object),
                Bytes(l.object.shallow_bytes),
                Bytes(l.object.retained_bytes)
            )?;
        }
    }
    writeln!(f, "     The accumulation point holds:")?;
    writeln!(
        f,
        "       {:>12} {:>12} {:>7}  class",
        "objects", "shallow", "share"
    )?;
    for c in &a.holds {
        writeln!(
            f,
            "       {:>12} {:>12} {:>7}  {}",
            Count(c.objects),
            Bytes(c.shallow_bytes),
            Pct(c.percent),
            c.class
        )?;
    }
    if a.holds_rest.classes > 0 {
        writeln!(
            f,
            "       and {} more classes: {} objects, {}",
            Count(a.holds_rest.classes),
            Count(a.holds_rest.objects),
            Bytes(a.holds_rest.shallow_bytes)
        )?;
    }
    let k = &s.kept_alive_by;
    match k.status {
        PathStatus::Found => {
            writeln!(
                f,
                "     Kept alive by ({} GC root, shortest path):",
                k.root_kinds.join("/")
            )?;
            for (i, o) in k.path.iter().enumerate() {
                let arrow = if i == 0 { "  " } else { "->" };
                writeln!(f, "       {arrow} {}", Obj(o))?;
                if i == 0
                    && let Some(t) = &k.thread
                {
                    write!(f, "          thread \"{}\"", t.name.unwrap_or("(unnamed)"))?;
                    match (&t.frame, t.root_kind) {
                        (Some(fr), _) => {
                            writeln!(f, ", local variable of frame {}: {}", fr.depth, At(fr))?;
                        }
                        (None, Some(kind)) => writeln!(f, ", {kind} root record")?,
                        (None, None) => writeln!(f, ", field of the thread object")?,
                    }
                }
            }
        }
        PathStatus::SearchLimit => {
            f.write_str("     Kept alive by: no path found within the search limit\n")?;
        }
        PathStatus::NotFound => f.write_str("     Kept alive by: no path found\n")?,
    }
    if let Some(l) = &k.class_loader {
        writeln!(f, "     Class loader: {}", Obj(l))?;
    }
    Ok(())
}

fn local(f: &mut Formatter<'_>, l: &Local<'_>) -> fmt::Result {
    writeln!(
        f,
        "          holds {}, retains {}{}",
        Obj(&l.object),
        Bytes(l.object.retained_bytes),
        if l.dominated_by_thread {
            ""
        } else {
            " (also held elsewhere)"
        }
    )
}

fn thread(f: &mut Formatter<'_>, t: &Thread<'_>) -> fmt::Result {
    writeln!(
        f,
        "\n  Stack of \"{}\" ({}, retains {}):",
        t.name.unwrap_or("(unnamed)"),
        Obj(&t.object),
        Bytes(t.object.retained_bytes)
    )?;
    if t.frames.is_empty() {
        f.write_str("      (no stack trace in the dump)\n")?;
    }
    for fr in &t.frames {
        writeln!(f, "      at {}", At(&fr.frame))?;
        for l in &fr.objects {
            local(f, l)?;
        }
    }
    if !t.other_locals.is_empty() {
        f.write_str("      not in a frame:\n")?;
        for l in &t.other_locals {
            local(f, l)?;
        }
    }
    Ok(())
}

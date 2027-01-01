//! The only place in the workspace that prints. Results go to stdout, diagnostics to stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};

/// Prints one JSON value on stdout, followed by a newline.
pub(crate) fn json(value: &serde_json::Value) -> anyhow::Result<()> {
    // Buffered: the serializer writes token by token, one system call each otherwise.
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

/// Prints an error and its causes on stderr.
pub(crate) fn error(err: &anyhow::Error) {
    eprintln!("error: {err:#}");
}

/// Prints any serializable value as JSON on stdout, followed by a newline (written as it is
/// serialized: no intermediate `serde_json::Value`).
pub(crate) fn serialize<T: serde::Serialize + ?Sized>(value: &T) -> anyhow::Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

/// Prints text on stdout as it is formatted.
pub(crate) fn text(value: &dyn std::fmt::Display) -> anyhow::Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    write!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

#[cfg(feature = "sql")]
/// Buffered stdout, for results written as they are produced (`verne sql`).
pub(crate) fn stdout() -> std::io::BufWriter<std::io::StdoutLock<'static>> {
    std::io::BufWriter::new(std::io::stdout().lock())
}

#[cfg(feature = "sql")]
/// Prints an error as one JSON object on stderr: `{"error": {...}}`.
pub(crate) fn error_json(value: &serde_json::Value) {
    eprintln!("{}", serde_json::json!({ "error": value }));
}

#[cfg(feature = "sql")]
/// Whether stdin is a terminal (nothing is piped in).
pub(crate) fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

#[cfg(feature = "sql")]
/// Whether stdout is a terminal.
pub(crate) fn stdout_is_terminal() -> bool {
    std::io::stdout().is_terminal()
}

/// Prints a diagnostic line on stderr.
pub(crate) fn note(line: &dyn std::fmt::Display) {
    eprintln!("{line}");
}

/// How results are printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    /// Aligned columns for people.
    Table,
    /// One JSON document for programs.
    Json,
}

impl Format {
    /// The format asked for, else `table` when stdout is a terminal and `json` otherwise.
    pub(crate) fn resolve(asked: Option<Self>) -> Self {
        asked.unwrap_or_else(|| {
            if std::io::stdout().is_terminal() {
                Self::Table
            } else {
                Self::Json
            }
        })
    }
}

/// `--format`: how results are printed. A list's rows alone (`ndjson`, `csv`) only by the
/// commands that list rows; the others accept `table` and `json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OutputFormat {
    /// Aligned columns for people.
    Table,
    /// One JSON document (`docs/cli-json.md`).
    Json,
    /// One JSON object per row.
    Ndjson,
    /// Comma-separated values with a header line.
    Csv,
}

/// A list's rows alone, without the rest of its document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowFormat {
    /// One JSON object per line: the row objects of the JSON document, as they are.
    Ndjson,
    /// A header line, then one line per row: the rows' scalar fields, nested objects'
    /// fields under dotted names (`baseline.objects`), arrays left out.
    Csv,
}

impl OutputFormat {
    /// The document format, and the row format when only the rows are asked for.
    pub(crate) fn split(self) -> (Format, Option<RowFormat>) {
        match self {
            Self::Table => (Format::Table, None),
            Self::Json => (Format::Json, None),
            Self::Ndjson => (Format::Json, Some(RowFormat::Ndjson)),
            Self::Csv => (Format::Json, Some(RowFormat::Csv)),
        }
    }
}

/// Progress on stderr, only when stderr is a terminal (so logs and pipes stay clean).
pub(crate) fn progress(msg: &str) {
    if std::io::stderr().is_terminal() {
        eprintln!("{msg}");
    }
}

/// Column alignment in a [`Table`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
}

/// A table of text cells, printed with aligned columns.
#[derive(Debug)]
pub(crate) struct Table {
    header: Vec<&'static str>,
    align: Vec<Align>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub(crate) fn new(columns: &[(&'static str, Align)]) -> Self {
        Self {
            header: columns.iter().map(|c| c.0).collect(),
            align: columns.iter().map(|c| c.1).collect(),
            rows: Vec::new(),
        }
    }

    pub(crate) fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    /// The table as text, one line per row, a header line first.
    pub(crate) fn render(&self) -> String {
        let mut width: Vec<usize> = self.header.iter().map(|h| h.chars().count()).collect();
        for r in &self.rows {
            for (w, c) in width.iter_mut().zip(r) {
                *w = (*w).max(c.chars().count());
            }
        }
        let mut out = String::new();
        let header: Vec<String> = self.header.iter().map(|h| (*h).to_owned()).collect();
        for cells in std::iter::once(&header).chain(&self.rows) {
            let mut line = String::new();
            for (i, c) in cells.iter().enumerate() {
                let w = width.get(i).copied().unwrap_or(0);
                let pad = w.saturating_sub(c.chars().count());
                let last = i + 1 == cells.len();
                if i > 0 {
                    line.push_str("  ");
                }
                match self.align.get(i).copied().unwrap_or(Align::Left) {
                    Align::Right => {
                        line.push_str(&" ".repeat(pad));
                        line.push_str(c);
                    }
                    Align::Left => {
                        line.push_str(c);
                        if !last {
                            line.push_str(&" ".repeat(pad));
                        }
                    }
                }
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

/// `key  value` lines, keys aligned.
pub(crate) fn fields(pairs: &[(&str, String)]) -> String {
    let w = pairs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (k, v) in pairs {
        let _ = writeln!(out, "{k:<w$}  {v}");
    }
    out
}

/// `1234567` as `1,234,567`.
pub(crate) fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A byte size with a binary unit: `512 B`, `1.5 KiB`, `2.7 GiB`.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS.get(unit).copied().unwrap_or("?"))
}

/// Seconds as `0.84 s` or `12 ms`.
pub(crate) fn seconds(s: f64) -> String {
    if s < 1.0 {
        format!("{:.0} ms", s * 1000.0)
    } else {
        format!("{s:.2} s")
    }
}

/// Prints the rows of `doc`, the array at `path` in its JSON form, in `format`.
pub(crate) fn rows<T: serde::Serialize + ?Sized>(
    format: RowFormat,
    doc: &T,
    path: &[&str],
) -> anyhow::Result<()> {
    // The document as a tree that keeps the order of its fields, to take the rows out of it
    // (so they are exactly the JSON's): a copy, made for these two formats only.
    let tree: Node = serde_json::from_slice(&serde_json::to_vec(doc)?)?;
    let rows = path
        .iter()
        .try_fold(&tree, |v, k| v.get(k))
        .and_then(Node::as_array)
        .ok_or_else(|| anyhow::anyhow!("the document has no rows at {}", path.join(".")))?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    match format {
        RowFormat::Ndjson => {
            for r in rows {
                serde_json::to_writer(&mut out, r)?;
                writeln!(out)?;
            }
        }
        RowFormat::Csv => write_csv(&mut out, rows)?,
    }
    out.flush()?;
    Ok(())
}

/// A JSON value whose objects keep their fields in order (`serde_json::Value` sorts them).
#[derive(Debug)]
enum Node {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
}

impl serde::Serialize for Node {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self {
            Self::Null => s.serialize_unit(),
            Self::Bool(b) => s.serialize_bool(*b),
            Self::Number(n) => n.serialize(s),
            Self::String(t) => s.serialize_str(t),
            Self::Array(a) => {
                let mut q = s.serialize_seq(Some(a.len()))?;
                for x in a {
                    q.serialize_element(x)?;
                }
                q.end()
            }
            Self::Object(m) => {
                let mut q = s.serialize_map(Some(m.len()))?;
                for (k, v) in m {
                    q.serialize_entry(k, v)?;
                }
                q.end()
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for Node {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

impl<'de> serde::de::Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_none<E>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
        Ok(Node::Bool(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Node, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Node::Null, Node::Number))
    }

    fn visit_str<E>(self, v: &str) -> Result<Node, E> {
        Ok(Node::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Node, E> {
        Ok(Node::String(v))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
        let mut v = Vec::new();
        while let Some(x) = a.next_element()? {
            v.push(x);
        }
        Ok(Node::Array(v))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
        let mut v = Vec::new();
        while let Some(kv) = a.next_entry()? {
            v.push(kv);
        }
        Ok(Node::Object(v))
    }
}

/// The CSV of `rows` (see [`RowFormat::Csv`]): the columns are the scalar fields of every row,
/// in the order they first appear.
fn write_csv(out: &mut impl Write, rows: &[Node]) -> std::io::Result<()> {
    let mut columns: Vec<Vec<&str>> = Vec::new();
    let mut path = Vec::new();
    for r in rows {
        scalar_paths(r, &mut path, &mut columns);
    }
    // A field that is null in some rows and an object in others is the object's fields.
    let columns: Vec<&Vec<&str>> = columns
        .iter()
        .filter(|c| {
            !columns
                .iter()
                .any(|o| o.len() > c.len() && o.starts_with(c))
        })
        .collect();
    let mut line = String::new();
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        csv_cell(&mut line, &c.join("."));
    }
    writeln!(out, "{line}")?;
    for r in rows {
        line.clear();
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            match c.iter().try_fold(r, |v, k| v.get(k)) {
                Some(Node::String(s)) => csv_cell(&mut line, s),
                Some(Node::Number(n)) => {
                    let _ = write!(line, "{n}");
                }
                Some(Node::Bool(b)) => {
                    let _ = write!(line, "{b}");
                }
                _ => {}
            }
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// Adds the paths of `v`'s scalar fields (and nulls) not in `columns` yet.
fn scalar_paths<'j>(v: &'j Node, path: &mut Vec<&'j str>, columns: &mut Vec<Vec<&'j str>>) {
    match v {
        Node::Object(m) => {
            for (k, x) in m {
                path.push(k);
                scalar_paths(x, path, columns);
                path.pop();
            }
        }
        Node::Array(_) => {}
        _ => {
            if !path.is_empty() && !columns.iter().any(|c| c == path) {
                columns.push(path.clone());
            }
        }
    }
}

/// `s` as a CSV cell: quoted when it holds a comma, a quote or a line break.
fn csv_cell(line: &mut String, s: &str) {
    if s.contains([',', '"', '\n', '\r']) {
        line.push('"');
        line.push_str(&s.replace('"', "\"\""));
        line.push('"');
    } else {
        line.push_str(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_sizes_format() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(46_235_721), "46,235,721");
        assert_eq!(bytes(10), "10 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(3 << 30), "3.0 GiB");
        assert_eq!(seconds(0.0123), "12 ms");
        assert_eq!(seconds(2.5), "2.50 s");
    }

    #[test]
    fn csv_flattens_objects_and_leaves_out_arrays() {
        let rows: Node = serde_json::from_str(
            r#"[{"a": 1, "b": null, "c": [1, 2], "d": "x,\"y\""},
                {"a": 2.5, "b": {"n": 3, "m": true}, "c": [], "d": "z"}]"#,
        )
        .unwrap();
        let mut out = Vec::new();
        write_csv(&mut out, rows.as_array().unwrap()).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "a,d,b.n,b.m\n1,\"x,\"\"y\"\"\",,\n2.5,z,3,true\n"
        );
    }

    #[test]
    fn rows_keep_the_order_of_their_fields() {
        let n: Node = serde_json::from_str(r#"{"z": 1, "a": [{"y": 0.1, "b": null}]}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&n).unwrap(),
            r#"{"z":1,"a":[{"y":0.1,"b":null}]}"#
        );
    }

    #[test]
    fn tables_align() {
        let mut t = Table::new(&[("name", Align::Left), ("n", Align::Right)]);
        t.row(vec!["a".into(), "1".into()]);
        t.row(vec!["long".into(), "1,000".into()]);
        assert_eq!(t.render(), "name      n\na         1\nlong  1,000\n");
    }
}

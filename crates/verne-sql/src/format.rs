//! Writing results: an aligned table, one JSON document, NDJSON or CSV, as the batches come
//! (the table waits for the last batch to align its columns).

use std::io::Write;

use datafusion::arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use datafusion::arrow::datatypes::{
    DataType, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, SchemaRef,
    UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
use serde_json::Value as Json;

use crate::error::Error;
use crate::session::{Outcome, Sink};

/// How a result is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Aligned columns, numbers right-aligned.
    Table,
    /// One JSON document: `columns`, `rows` (objects), `row_count`, `truncated`, `limit`.
    Json,
    /// One JSON object per row.
    Ndjson,
    /// A header line, then one line per row (RFC 4180 quoting; NULL is empty).
    Csv,
}

/// The `format` of the JSON document.
pub const FORMAT: &str = "verne-sql/1";

/// A [`Sink`] that writes in a [`Format`]. Call [`Writer::finish`] after the query.
pub struct Writer<W: Write> {
    format: Format,
    out: W,
    schema: Option<SchemaRef>,
    /// Table cells, kept until `finish` (the header first).
    cells: Vec<Vec<String>>,
    right: Vec<bool>,
    rows: u64,
    /// Fields of the JSON document before `columns` (`format` first).
    fields: Vec<(&'static str, Json)>,
}

impl<W: Write> std::fmt::Debug for Writer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("format", &self.format)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

fn io(e: std::io::Error) -> Error {
    Error::Output(e)
}

fn is_number(t: &DataType) -> bool {
    t.is_numeric()
}

/// The SQL spelling of a column type for the JSON header.
fn type_name(t: &DataType) -> String {
    match t {
        DataType::UInt32 => "INT UNSIGNED".to_owned(),
        DataType::UInt64 => "BIGINT UNSIGNED".to_owned(),
        DataType::Int32 => "INT".to_owned(),
        DataType::Int64 => "BIGINT".to_owned(),
        DataType::Float64 => "DOUBLE".to_owned(),
        DataType::Boolean => "BOOLEAN".to_owned(),
        DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 => "VARCHAR".to_owned(),
        other => other.to_string(),
    }
}

/// One cell as JSON.
fn json_cell(a: &ArrayRef, i: usize, fmt: &ArrayFormatter<'_>) -> Json {
    if a.is_null(i) {
        return Json::Null;
    }
    match a.data_type() {
        DataType::UInt8 => a.as_primitive::<UInt8Type>().value(i).into(),
        DataType::UInt16 => a.as_primitive::<UInt16Type>().value(i).into(),
        DataType::UInt32 => a.as_primitive::<UInt32Type>().value(i).into(),
        DataType::UInt64 => a.as_primitive::<UInt64Type>().value(i).into(),
        DataType::Int8 => a.as_primitive::<Int8Type>().value(i).into(),
        DataType::Int16 => a.as_primitive::<Int16Type>().value(i).into(),
        DataType::Int32 => a.as_primitive::<Int32Type>().value(i).into(),
        DataType::Int64 => a.as_primitive::<Int64Type>().value(i).into(),
        DataType::Float32 => {
            serde_json::Number::from_f64(f64::from(a.as_primitive::<Float32Type>().value(i)))
                .map_or(Json::Null, Json::Number)
        }
        DataType::Float64 => serde_json::Number::from_f64(a.as_primitive::<Float64Type>().value(i))
            .map_or(Json::Null, Json::Number),
        DataType::Boolean => a.as_boolean().value(i).into(),
        DataType::Utf8 => a.as_string::<i32>().value(i).into(),
        DataType::LargeUtf8 => a.as_string::<i64>().value(i).into(),
        DataType::Utf8View => a.as_string_view().value(i).into(),
        _ => fmt.value(i).to_string().into(),
    }
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

impl<W: Write> Writer<W> {
    pub fn new(format: Format, out: W) -> Self {
        Self {
            format,
            out,
            schema: None,
            cells: Vec::new(),
            right: Vec::new(),
            rows: 0,
            fields: vec![("format", Json::from(FORMAT))],
        }
    }

    /// Adds a field to the JSON document, after `format` and before `columns` (the CLI adds
    /// `dump` and `stage`).
    #[must_use]
    pub fn with_field(mut self, name: &'static str, value: Json) -> Self {
        self.fields.push((name, value));
        self
    }

    /// Each row as a JSON object, its keys in column order (a `serde_json::Map` would sort
    /// them).
    fn row_objects(batch: &RecordBatch) -> Result<Vec<String>, Error> {
        let opts = FormatOptions::default().with_null("");
        let fmts: Vec<ArrayFormatter<'_>> = batch
            .columns()
            .iter()
            .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts))
            .collect::<Result<_, _>>()
            .map_err(|e| Error::Sql {
                message: e.to_string(),
            })?;
        let names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| Json::String(f.name().clone()).to_string())
            .collect();
        Ok((0..batch.num_rows())
            .map(|i| {
                let mut text = String::from("{");
                for (k, (n, (c, f))) in names
                    .iter()
                    .zip(batch.columns().iter().zip(&fmts))
                    .enumerate()
                {
                    if k > 0 {
                        text.push(',');
                    }
                    text.push_str(n);
                    text.push(':');
                    text.push_str(&json_cell(c, i, f).to_string());
                }
                text.push('}');
                text
            })
            .collect())
    }

    /// Writes the end of the result: the table, or the JSON document's totals. `limit` is the
    /// row limit that was applied, if any.
    pub fn finish(mut self, outcome: &Outcome, limit: Option<u64>) -> Result<W, Error> {
        match self.format {
            Format::Table => {
                let mut width: Vec<usize> = vec![0; self.right.len()];
                for r in &self.cells {
                    for (w, c) in width.iter_mut().zip(r) {
                        *w = (*w).max(c.chars().count());
                    }
                }
                for r in &self.cells {
                    let mut line = String::new();
                    for (i, c) in r.iter().enumerate() {
                        let w = width.get(i).copied().unwrap_or(0);
                        let pad = " ".repeat(w.saturating_sub(c.chars().count()));
                        if i > 0 {
                            line.push_str("  ");
                        }
                        if self.right.get(i).copied().unwrap_or(false) {
                            line.push_str(&pad);
                            line.push_str(c);
                        } else {
                            line.push_str(c);
                            line.push_str(&pad);
                        }
                    }
                    writeln!(self.out, "{}", line.trim_end()).map_err(io)?;
                }
            }
            Format::Json => {
                if self.schema.is_none() {
                    self.schema(&outcome.schema)?;
                }
                let end = serde_json::json!({
                    "row_count": outcome.rows,
                    "truncated": outcome.truncated,
                    "limit": limit,
                });
                let end = end.to_string();
                // `{"row_count":...}` without its braces, after the rows.
                let inner = end.get(1..end.len() - 1).unwrap_or_default();
                write!(self.out, "\n  ],\n  {inner}\n}}\n").map_err(io)?;
            }
            Format::Ndjson | Format::Csv => {}
        }
        self.out.flush().map_err(io)?;
        Ok(self.out)
    }
}

impl<W: Write> Sink for Writer<W> {
    fn schema(&mut self, schema: &SchemaRef) -> Result<(), Error> {
        self.schema = Some(schema.clone());
        let fields = schema.fields();
        match self.format {
            Format::Table => {
                self.cells
                    .push(fields.iter().map(|f| f.name().clone()).collect());
                self.right = fields.iter().map(|f| is_number(f.data_type())).collect();
            }
            Format::Json => {
                let cols: Vec<Json> = fields
                    .iter()
                    .map(
                        |f| serde_json::json!({"name": f.name(), "type": type_name(f.data_type())}),
                    )
                    .collect();
                writeln!(self.out, "{{").map_err(io)?;
                for (name, value) in &self.fields {
                    writeln!(self.out, "  {}: {value},", Json::from(*name)).map_err(io)?;
                }
                write!(
                    self.out,
                    "  \"columns\": {},\n  \"rows\": [",
                    Json::Array(cols)
                )
                .map_err(io)?;
            }
            Format::Csv => {
                let header: Vec<String> = fields.iter().map(|f| csv_field(f.name())).collect();
                writeln!(self.out, "{}", header.join(",")).map_err(io)?;
            }
            Format::Ndjson => {}
        }
        Ok(())
    }

    fn batch(&mut self, batch: &RecordBatch) -> Result<(), Error> {
        match self.format {
            Format::Table | Format::Csv => {
                let null = if self.format == Format::Table {
                    "NULL"
                } else {
                    ""
                };
                let opts = FormatOptions::default().with_null(null);
                let fmts: Vec<ArrayFormatter<'_>> = batch
                    .columns()
                    .iter()
                    .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts))
                    .collect::<Result<_, _>>()
                    .map_err(|e| Error::Sql {
                        message: e.to_string(),
                    })?;
                for i in 0..batch.num_rows() {
                    let row: Vec<String> = fmts.iter().map(|f| f.value(i).to_string()).collect();
                    if self.format == Format::Table {
                        // Multi-line cells (EXPLAIN plans) stay readable in a table: one line
                        // per plan line, the other cells blank.
                        let split: Vec<Vec<&str>> =
                            row.iter().map(|c| c.lines().collect()).collect();
                        let height = split.iter().map(Vec::len).max().unwrap_or(1).max(1);
                        for k in 0..height {
                            self.cells.push(
                                split
                                    .iter()
                                    .map(|l| l.get(k).copied().unwrap_or("").to_owned())
                                    .collect(),
                            );
                        }
                    } else {
                        let line: Vec<String> = row.iter().map(|c| csv_field(c)).collect();
                        writeln!(self.out, "{}", line.join(",")).map_err(io)?;
                    }
                }
            }
            Format::Json | Format::Ndjson => {
                for text in Self::row_objects(batch)? {
                    if self.format == Format::Ndjson {
                        writeln!(self.out, "{text}").map_err(io)?;
                    } else {
                        let sep = if self.rows == 0 { "" } else { "," };
                        write!(self.out, "{sep}\n    {text}").map_err(io)?;
                    }
                    self.rows += 1;
                }
                return Ok(());
            }
        }
        self.rows += batch.num_rows() as u64;
        Ok(())
    }
}

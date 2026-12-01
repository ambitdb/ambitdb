//! Ways to hand an answer on: a table for people, CSV for scripts, and the line protocol that
//! `ambitdb serve` speaks to programs such as the JDBC driver.
//!
//! # The serve protocol
//!
//! `ambitdb serve DB` reads one query per line on standard input and writes JSON lines to
//! standard output. On start it writes a hello line:
//!
//! ```text
//! {"ambitdb":"0.1.0","protocol":1,"things":11,"connections":10}
//! ```
//!
//! Each query is answered with a columns line, one line per row, and an end line:
//!
//! ```text
//! {"columns":[{"name":"id","type":"text"},{"name":"name","type":"text"}]}
//! ["deploy","Deploy role"]
//! {"end":true,"rows":1,"note":"CI deploy key reaches 1 things","ms":0.21}
//! ```
//!
//! Types are `text`, `int` and `date` (written as "YYYY-MM-DD"); a missing value is `null`.
//! A failed query is answered with one line, `{"error":"..."}`; if it fails after the columns
//! line was sent, that error line ends the answer. An empty line or a comment is answered with
//! an end line and no columns.

use std::io::Write;

use crate::query::{Column, Sink, Value};

/// Prints a table for people. Keeps at most `max_rows` rows for display; counts the rest.
pub struct TableSink {
    cols: Vec<Column>,
    rows: Vec<Vec<String>>,
    hidden: u64,
    max_rows: usize,
}

impl TableSink {
    pub fn new(max_rows: usize) -> TableSink {
        TableSink {
            cols: Vec::new(),
            rows: Vec::new(),
            hidden: 0,
            max_rows,
        }
    }

    /// Writes the table, or nothing when no columns were sent.
    pub fn print(&self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.cols.is_empty() {
            return Ok(());
        }
        let mut widths: Vec<usize> = self.cols.iter().map(|c| c.name.chars().count()).collect();
        for r in &self.rows {
            for (w, cell) in widths.iter_mut().zip(r) {
                *w = (*w).max(cell.chars().count());
            }
        }
        let line = |cells: &mut dyn Iterator<Item = &str>| -> String {
            let parts: Vec<String> = cells
                .zip(&widths)
                .map(|(c, w)| format!("{c:<w$}"))
                .collect();
            parts.join("  ").trim_end().to_string()
        };
        writeln!(out, "{}", line(&mut self.cols.iter().map(|c| c.name)))?;
        writeln!(
            out,
            "{}",
            line(
                &mut widths
                    .iter()
                    .map(|w| "─".repeat(*w))
                    .collect::<Vec<_>>()
                    .iter()
                    .map(String::as_str)
            )
        )?;
        for r in &self.rows {
            writeln!(out, "{}", line(&mut r.iter().map(String::as_str)))?;
        }
        if self.hidden > 0 {
            writeln!(out, "... {} more rows not shown", self.hidden)?;
        }
        Ok(())
    }
}

impl Sink for TableSink {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        self.cols = cols.to_vec();
        Ok(())
    }
    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        if self.rows.len() < self.max_rows {
            self.rows.push(row.iter().map(Value::display).collect());
        } else {
            self.hidden += 1;
        }
        Ok(())
    }
}

/// Writes CSV with a header row.
pub struct CsvSink<W: Write> {
    w: csv::Writer<W>,
}

impl<W: Write> CsvSink<W> {
    pub fn new(out: W) -> Self {
        CsvSink {
            w: csv::WriterBuilder::new()
                .has_headers(false)
                .from_writer(out),
        }
    }
    pub fn flush(&mut self) -> Result<(), String> {
        self.w.flush().map_err(|e| e.to_string())
    }
}

impl<W: Write> Sink for CsvSink<W> {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        self.w
            .write_record(cols.iter().map(|c| c.name))
            .map_err(|e| e.to_string())
    }
    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        self.w
            .write_record(row.iter().map(Value::display))
            .map_err(|e| e.to_string())
    }
}

/// Writes the serve protocol's columns line and row lines (see the module comment).
pub struct JsonLinesSink<W: Write> {
    pub out: W,
}

impl<W: Write> JsonLinesSink<W> {
    pub fn line(&mut self, v: &serde_json::Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.out, v).map_err(|e| e.to_string())?;
        self.out.write_all(b"\n").map_err(|e| e.to_string())
    }
}

impl<W: Write> Sink for JsonLinesSink<W> {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        let cols: Vec<serde_json::Value> = cols
            .iter()
            .map(|c| serde_json::json!({"name": c.name, "type": c.ty.name()}))
            .collect();
        self.line(&serde_json::json!({ "columns": cols }))
    }
    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        self.line(&serde_json::Value::Array(
            row.iter().map(Value::to_json).collect(),
        ))
    }
}

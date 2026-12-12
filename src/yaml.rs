//! Reads and writes YAML.
//!
//! document   one YAML value. A stream holds several, divided by `---`.
//! rows       what a document gives: each item if it is a sequence, and itself if it is
//!            a mapping. With `source.rows`, the rows are those that the path leads
//!            to, as for JSON; see `format::Hop`.
//!
//! NOTE: an input is read whole before its first row is pushed, as the parser works on
//! text in memory.

use std::io::{BufWriter, Read, Write};

use anyhow::{bail, Context, Result};
use serde_saphyr::{Budget, Options};

use crate::format::{self, Cursor, Hop, Source};
use crate::json::Line;
use crate::listen;
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;

/// How YAML is parsed. Of the limits, those on the size of a document are lifted, as a data file
/// is far larger than the configuration files the defaults suit. Those on aliases stay,
/// as they are what stops a small document from expanding without end.
fn options() -> Options {
    let mut options = Options::default();
    let mut budget = Budget::default();
    budget.max_reader_input_bytes = None;
    budget.max_events = usize::MAX;
    budget.max_nodes = usize::MAX;
    budget.max_documents = usize::MAX;
    budget.max_total_scalar_bytes = usize::MAX;
    options.budget = Some(budget);
    // YAML 1.2: `yes`, `no`, `on` and `off` are strings, and only `true` and `false` are booleans.
    options.strict_booleans = true;
    options
}

/// Pushes every row of every input of `source` into `stage`.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let path = source.hops()?;
    stage.start(&Layout::in_records())?;
    for input in &source.inputs {
        cursor.enter(input);
        let mut text = String::new();
        source
            .open(input, false)?
            .read_to_string(&mut text)
            .with_context(|| format!("cannot read {input}"))?;
        let documents: Vec<Value<'static>> = serde_saphyr::from_multiple_with_options(&text, options())
            .map_err(|error| anyhow::anyhow!("cannot read {input}: {error}"))?;
        let (count, mut any) = (documents.len(), false);
        for document in documents {
            let mut rows = Vec::new();
            any |= found(document, &path, source.key(), &mut rows)?;
            for row in rows {
                cursor.advance();
                match row {
                    Value::Array(_) | Value::Object(_) => stage.push(&row)?,
                    other => stage.push(&vec![other])?,
                }
                if stage.done() {
                    return stage.finish();
                }
            }
        }
        // As for JSON: a path that no document has is taken for a mistake.
        if !path.is_empty() && count > 0 && !any {
            bail!(
                "cannot read {input}: no document has anything at the \"rows\" path \"{}\"",
                source.rows.as_deref().unwrap_or_default()
            );
        }
    }
    stage.finish()
}

/// Adds to `rows` the rows that `path` leads to from `value`, and gives whether the
/// path led anywhere. `key` is the name of the column for the key of a row found by a
/// `Hop::Values`.
fn found(value: Value<'static>, path: &[Hop], key: &str, rows: &mut Vec<Value<'static>>) -> Result<bool> {
    let Some((hop, rest)) = path.split_first() else {
        match value {
            Value::Array(items) => rows.extend(items.into_owned()),
            Value::Null => {}
            row => rows.push(row),
        }
        return Ok(true);
    };
    let mut any = false;
    match (hop, value) {
        (Hop::Key(name), Value::Object(fields)) => {
            if let Some((_, value)) = fields.into_owned().into_iter().find(|(field, _)| field == name) {
                any = found(value, rest, key, rows)?;
            }
        }
        (Hop::Items, Value::Array(items)) => {
            any = rest.is_empty();
            for item in items.into_owned() {
                match rest.is_empty() {
                    true => rows.push(item),
                    false => any |= found(item, rest, key, rows)?,
                }
            }
        }
        (Hop::Values, Value::Object(fields)) => {
            any = rest.is_empty();
            for (name, value) in fields.into_owned() {
                match rest.is_empty() {
                    true => rows.push(format::keyed(key, name, value)?),
                    false => any |= found(value, rest, key, rows)?,
                }
            }
        }
        _ => {}
    }
    Ok(any)
}

/// Writes the rows pushed into it as one YAML sequence, a row to an item.
pub struct YamlSink {
    writer: BufWriter<Box<dyn Write>>,
    /// The key of each column, when the stream's layout names any.
    names: Option<Vec<String>>,
    written: bool,
}

impl YamlSink {
    pub fn new(writer: Box<dyn Write>) -> Self {
        YamlSink {
            writer: BufWriter::new(writer),
            names: None,
            written: false,
        }
    }
}

impl Stage for YamlSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let item = match crate::format::sort_keys() {
            true => {
                let mut value = row.value();
                crate::json::sort_keys(&mut value);
                serde_saphyr::to_string(&[value])?
            }
            false => serde_saphyr::to_string(&[row])?,
        };
        self.writer.write_all(item.as_bytes())?;
        self.written = true;
        if listen::live() {
            self.writer.flush()?;
        }
        Ok(())
    }

    /// A stream with no rows is written as the empty sequence, so that the output is
    /// still a sequence when read back.
    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if !self.written {
            self.writer.write_all(b"[]\n")?;
        }
        self.writer.flush()?;
        Ok(())
    }
}

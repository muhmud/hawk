//! Reads and writes YAML.
//!
//! document   one YAML value. A stream holds several, divided by `---`.
//! rows       what a document gives: each item if it is a sequence, and itself if it is
//!            a mapping. With `source.rows`, the rows are those of the value found by
//!            following that path of keys, as for JSON.
//!
//! NOTE: an input is read whole before its first row is pushed, as the parser works on
//! text in memory.

use std::io::{BufWriter, Read, Write};

use anyhow::{bail, Context, Result};
use serde_saphyr::{Budget, Options};

use crate::format::{Cursor, Source};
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
    let path: Vec<&str> = source.rows.iter().flat_map(|rows| rows.split('.')).collect();
    if path.iter().any(|key| key.is_empty()) {
        bail!(
            "source: bad \"rows\" path \"{}\"",
            source.rows.as_deref().unwrap_or_default()
        );
    }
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
            let Some(found) = path.iter().try_fold(document, |value, key| match value {
                Value::Object(fields) => fields
                    .into_owned()
                    .into_iter()
                    .find(|(name, _)| name == key)
                    .map(|field| field.1),
                _ => None,
            }) else {
                continue;
            };
            any = true;
            let rows = match found {
                Value::Array(items) => items.into_owned(),
                Value::Null => Vec::new(),
                row => vec![row],
            };
            for row in rows {
                cursor.advance();
                match row {
                    Value::Array(_) | Value::Object(_) => stage.push(&row)?,
                    other => bail!("a row must be a mapping or a sequence, got a {}", other.kind()),
                }
            }
        }
        // As for JSON: a path that no document has is taken for a mistake.
        if !path.is_empty() && count > 0 && !any {
            bail!(
                "cannot read {input}: no document has anything at the \"rows\" path \"{}\"",
                path.join(".")
            );
        }
    }
    stage.finish()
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

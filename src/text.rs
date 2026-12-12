//! Reads and writes text: one row per line, split into fields as awk splits them.
//!
//! Glossary:
//!   line       one row of the input, without its line ending, e.g. `ann  2 5`
//!   field      a part of a line, e.g. `ann`
//!   separator  what divides fields: runs of spaces and tabs, or a given string such
//!              as `:`

use std::borrow::Cow;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::ops::Range;

use anyhow::{bail, Context, Result};

use crate::format::{Cursor, Source};
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::table::{Cells, TableSink};
use crate::value::Value;

/// Pushes every line of every input of `source` into `stage`. The inputs have no header
/// row unless `source.header` says they do, and then it must name the same columns in
/// all of them.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let separator = match source.separator.as_deref() {
        None | Some(" ") => None,
        Some("") => bail!("the separator cannot be empty"),
        separator => separator,
    };
    let has_header = source.header.unwrap_or(false);
    let mut first_header: Option<Vec<String>> = None;
    let mut line = Line::default();
    for (index, input) in source.inputs.iter().enumerate() {
        let mut reader = BufReader::new(source.open(input, has_header)?);
        let mut read = |line: &mut Line| {
            line.read(&mut reader, separator)
                .with_context(|| format!("cannot read {input}"))
        };
        cursor.enter(input);
        let mut header = Vec::new();
        line.width = None;
        if has_header {
            read(&mut line)?;
            header = (0..line.len())
                .map(|position| line.get(position).text().into_owned())
                .collect();
            match &first_header {
                Some(first) if *first != header => {
                    bail!("{input} has a different header row from {}", source.inputs[0])
                }
                Some(_) => {}
                None => first_header = Some(header.clone()),
            }
            line.width = Some(header.len());
        }
        if index == 0 {
            stage.start(&match &source.columns {
                Some(columns) => Layout::named(columns),
                None if has_header => Layout::named(header),
                None => Layout::unknown(),
            })?;
        }
        while read(&mut line)? {
            cursor.advance();
            stage.push(&line)?;
        }
    }
    stage.finish()
}

/// A line and where its fields are in it.
#[derive(Default)]
struct Line {
    text: String,
    fields: Vec<Range<usize>>,
    /// The number of columns in the header row, if the input has one. The last of them
    /// takes the rest of a longer line, so that `COMMAND` in the output of `ps` holds
    /// `sleep 5` whole.
    width: Option<usize>,
}

impl Line {
    /// Replaces the line with the next one from `reader`. Returns false at the end of
    /// the input, which leaves the line empty.
    fn read(&mut self, reader: &mut impl BufRead, separator: Option<&str>) -> Result<bool> {
        self.text.clear();
        self.fields.clear();
        if reader.read_line(&mut self.text)? == 0 {
            return Ok(false);
        }
        let end = self.text.trim_end_matches(['\n', '\r']).len();
        self.text.truncate(end);
        split(&self.text, separator, &mut self.fields);
        if let Some(width) = self.width.filter(|width| (1..self.fields.len()).contains(width)) {
            let end = self.fields[self.fields.len() - 1].end;
            self.fields.truncate(width);
            self.fields[width - 1].end = end;
        }
        Ok(true)
    }
}

/// Adds the range of each field of `text` to `fields`. Without a separator, fields are
/// divided by runs of spaces and tabs, and those at either end of the line are ignored.
/// With one, every occurrence divides two fields, so `a::b` split on `:` has an empty
/// second field. An empty line has no fields either way.
fn split(text: &str, separator: Option<&str>, fields: &mut Vec<Range<usize>>) {
    match separator {
        None => {
            let mut start = None;
            for (index, byte) in text.bytes().enumerate() {
                match (matches!(byte, b' ' | b'\t'), start) {
                    (true, Some(from)) => {
                        fields.push(from..index);
                        start = None;
                    }
                    (false, None) => start = Some(index),
                    _ => {}
                }
            }
            fields.extend(start.map(|from| from..text.len()));
        }
        Some(_) if text.is_empty() => {}
        Some(separator) => {
            let mut from = 0;
            for (index, _) in text.match_indices(separator) {
                fields.push(from..index);
                from = index + separator.len();
            }
            fields.push(from..text.len());
        }
    }
}

/// NOTE: an empty field, which only a given separator can produce, reads as
/// `Value::Null`, as it does for CSV.
impl Record for Line {
    fn len(&self) -> usize {
        self.fields.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        match self.fields.get(position).map(|field| &self.text[field.clone()]) {
            None | Some("") => Value::Null,
            Some(field) => Value::Text(Cow::Borrowed(field)),
        }
    }

    fn line(&self) -> Option<&str> {
        Some(&self.text)
    }
}

/// A sink that writes the rows pushed into it as text, with `separator` between fields.
/// The column names are written as a first line only with `header`.
///
/// NOTE: nothing is quoted, so a field that contains a space reads back as two fields,
/// and an empty field reads back as none.
pub fn sink(writer: Box<dyn Write>, header: bool, separator: &str) -> TableSink<TextCells> {
    let cells = TextCells {
        writer: BufWriter::new(writer),
        separator: separator.to_string(),
        in_row: false,
    };
    TableSink::new(cells, header)
}

pub struct TextCells {
    writer: BufWriter<Box<dyn Write>>,
    separator: String,
    /// Whether the current row already has a field, so the next one needs a separator
    /// before it.
    in_row: bool,
}

impl Cells for TextCells {
    fn cell(&mut self, text: &str) -> Result<()> {
        if self.in_row {
            self.writer.write_all(self.separator.as_bytes())?;
        }
        self.in_row = true;
        self.writer.write_all(text.as_bytes())?;
        Ok(())
    }

    fn end_row(&mut self) -> Result<()> {
        self.in_row = false;
        self.writer.write_all(b"\n")?;
        Ok(())
    }

    /// A row that is still the line it was read as is written with its own spacing.
    fn whole(&mut self, record: &dyn Record) -> Result<bool> {
        let Some(line) = record.line() else {
            return Ok(false);
        };
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        Ok(true)
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(text: &'a str, separator: Option<&str>) -> Vec<&'a str> {
        let mut ranges = Vec::new();
        split(text, separator, &mut ranges);
        ranges.into_iter().map(|range| &text[range]).collect()
    }

    #[test]
    fn whitespace_runs_divide_fields() {
        assert_eq!(fields("  ann \t 2   5 ", None), ["ann", "2", "5"]);
        assert_eq!(fields("ann", None), ["ann"]);
        assert!(fields("", None).is_empty());
        assert!(fields(" \t ", None).is_empty());
    }

    #[test]
    fn a_separator_divides_at_every_occurrence() {
        assert_eq!(fields("root:x::0", Some(":")), ["root", "x", "", "0"]);
        assert_eq!(fields(" a b ", Some(":")), [" a b "]);
        assert_eq!(fields("a, b, ", Some(", ")), ["a", "b", ""]);
        assert!(fields("", Some(":")).is_empty());
    }
}

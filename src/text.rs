//! Reads and writes text: one row per line, split into fields as awk splits them.
//!
//! Glossary:
//!   line       one row of the input, without its line ending, e.g. `ann  2 5`
//!   field      a part of a line, e.g. `ann`
//!   separator  what divides fields: runs of spaces and tabs, or a given string such
//!              as `:`

use std::borrow::Cow;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::ops::Range;

use anyhow::{bail, Context, Result};
use regex::Regex;

use crate::format::{Cursor, Source};
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::table::{Cells, TableSink};
use crate::value::Value;

/// How a record is divided into fields.
enum Divider {
    /// Runs of spaces, tabs and line breaks, ignoring those at either end.
    Whitespace,
    /// Every occurrence of the text, so `a::b` divided at `:` has an empty second field.
    Text(String),
    /// Every match of the pattern.
    Pattern(Regex),
    /// Fields of these widths in characters, one after another, each without the
    /// spaces around it. What is left of the record after them is ignored.
    Widths(Vec<usize>),
}

/// `separator` as `-F` gives it: one character is itself, `\t` is a tab, and anything
/// longer is a regular expression, as in awk.
fn pattern(separator: &str, what: &str) -> Result<Divider> {
    if separator == "\\t" {
        return Ok(Divider::Text("\t".to_string()));
    }
    if separator.chars().count() == 1 {
        return Ok(Divider::Text(separator.to_string()));
    }
    let pattern =
        Regex::new(separator).with_context(|| format!("the {what} \"{separator}\" is not a regular expression"))?;
    if pattern.is_match("") {
        bail!("the {what} \"{separator}\" matches nothing at all; escape its special characters, e.g. \"\\|\\|\"");
    }
    Ok(Divider::Pattern(pattern))
}

impl Divider {
    fn of(source: &Source) -> Result<Divider> {
        match (&source.widths, source.separator.as_deref()) {
            (Some(_), Some(_)) => bail!("a source takes a separator or widths, not both"),
            (Some(widths), None) => Ok(Divider::Widths(widths.clone())),
            (None, None | Some(" ")) => Ok(Divider::Whitespace),
            (None, Some("")) => bail!("the separator cannot be empty"),
            (None, Some(separator)) => pattern(separator, "separator"),
        }
    }
}

/// The separator of `source`, if it is text that can also be written between fields.
pub fn written_separator(source: &Source) -> Option<String> {
    match Divider::of(source) {
        Ok(Divider::Text(separator)) => Some(separator),
        _ => None,
    }
}

/// What ends a record.
enum Ending {
    /// A line break. The input is read a line at a time.
    Line,
    /// One or more empty lines, as in awk's paragraph mode.
    Paragraph,
    Divider(Divider),
}

/// Pushes every record of every input of `source` into `stage`. A record is a line
/// unless `source.record` says otherwise. The inputs have no header row unless
/// `source.header` says they do, and then it must name the same columns in all of them.
///
/// NOTE: with `source.record`, each input is read whole before its first record is
/// pushed.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let divider = Divider::of(source)?;
    let ending = match source.record.as_deref() {
        None | Some("\n") | Some("\\n") => Ending::Line,
        Some("") => Ending::Paragraph,
        Some(record) => Ending::Divider(pattern(record, "record separator")?),
    };
    let has_header = source.header.unwrap_or(false);
    let mut first_header: Option<Vec<String>> = None;
    let mut line = Line::default();
    for (index, input) in source.inputs.iter().enumerate() {
        let mut reader = BufReader::new(source.open(input, has_header)?);
        let mut records = match &ending {
            Ending::Line => None,
            ending => {
                let mut text = String::new();
                reader
                    .read_to_string(&mut text)
                    .with_context(|| format!("cannot read {input}"))?;
                Some(records(text, ending).into_iter())
            }
        };
        let mut read = |line: &mut Line| match &mut records {
            Some(records) => Ok(match records.next() {
                Some(record) => {
                    line.set(record, &divider);
                    true
                }
                None => false,
            }),
            None => line
                .read(&mut reader, &divider)
                .with_context(|| format!("cannot read {input}")),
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
            if stage.done() {
                return stage.finish();
            }
        }
    }
    stage.finish()
}

/// The records of `text`, without what ends them. A last record that is empty, as
/// after a closing line break, is left out.
fn records(text: String, ending: &Ending) -> Vec<String> {
    let mut records: Vec<String> = match ending {
        Ending::Line => text.lines().map(str::to_string).collect(),
        Ending::Paragraph => {
            let mut records = vec![String::new()];
            for line in text.lines() {
                let last = records.last_mut().expect("there is always a record");
                match (line.trim().is_empty(), last.is_empty()) {
                    (true, false) => records.push(String::new()),
                    (true, true) => {}
                    (false, true) => last.push_str(line),
                    (false, false) => {
                        last.push('\n');
                        last.push_str(line);
                    }
                }
            }
            records
        }
        Ending::Divider(divider) => {
            let mut fields = Vec::new();
            split(&text, divider, &mut fields);
            fields.into_iter().map(|field| text[field].to_string()).collect()
        }
    };
    if records.last().is_some_and(|last| last.trim().is_empty()) {
        records.pop();
    }
    records
}

/// A record and where its fields are in it.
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
    fn read(&mut self, reader: &mut impl BufRead, divider: &Divider) -> Result<bool> {
        let mut text = std::mem::take(&mut self.text);
        text.clear();
        if reader.read_line(&mut text)? == 0 {
            self.fields.clear();
            return Ok(false);
        }
        let end = text.trim_end_matches(['\n', '\r']).len();
        text.truncate(end);
        self.set(text, divider);
        Ok(true)
    }

    /// Replaces the line with `text`.
    fn set(&mut self, text: String, divider: &Divider) {
        self.text = text;
        self.fields.clear();
        split(&self.text, divider, &mut self.fields);
        if let Some(width) = self.width.filter(|width| (1..self.fields.len()).contains(width)) {
            let end = self.fields[self.fields.len() - 1].end;
            self.fields.truncate(width);
            self.fields[width - 1].end = end;
        }
    }
}

/// Adds the range of each field of `text` to `fields`. Empty text has no fields.
fn split(text: &str, divider: &Divider, fields: &mut Vec<Range<usize>>) {
    match divider {
        Divider::Whitespace => {
            let mut start = None;
            for (index, byte) in text.bytes().enumerate() {
                match (matches!(byte, b' ' | b'\t' | b'\n' | b'\r'), start) {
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
        _ if text.is_empty() => {}
        Divider::Text(separator) => {
            let mut from = 0;
            for (index, _) in text.match_indices(separator.as_str()) {
                fields.push(from..index);
                from = index + separator.len();
            }
            fields.push(from..text.len());
        }
        Divider::Pattern(pattern) => {
            let mut from = 0;
            for found in pattern.find_iter(text) {
                fields.push(from..found.start());
                from = found.end();
            }
            fields.push(from..text.len());
        }
        Divider::Widths(widths) => {
            let mut from = 0;
            for width in widths {
                if from >= text.len() {
                    break;
                }
                let rest = &text[from..];
                let end = from + rest.char_indices().nth(*width).map_or(rest.len(), |(index, _)| index);
                let field = &text[from..end];
                let start = from + (field.len() - field.trim_start().len());
                fields.push(start..start + field.trim().len());
                from = end;
            }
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
        let divider = match separator {
            None => Divider::Whitespace,
            Some(separator) => pattern(separator, "separator").unwrap(),
        };
        split(text, &divider, &mut ranges);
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

    #[test]
    fn a_longer_separator_is_a_regular_expression() {
        assert_eq!(fields("a1b22c", Some("[0-9]+")), ["a", "b", "c"]);
        assert_eq!(fields("a\tb c", Some("\\t")), ["a", "b c"]);
        assert_eq!(fields("a|b", Some("|")), ["a", "b"]);
        assert!(pattern("||", "separator").is_err());
        assert!(pattern("[a", "separator").is_err());
    }

    #[test]
    fn widths_cut_fields_by_characters() {
        let mut ranges = Vec::new();
        let text = "ann   é12  x";
        split(text, &Divider::Widths(vec![6, 3, 2, 5, 4]), &mut ranges);
        let found: Vec<&str> = ranges.into_iter().map(|range| &text[range]).collect();
        assert_eq!(found, ["ann", "é12", "", "x"]);
    }

    #[test]
    fn records_end_at_empty_lines_or_a_separator() {
        assert_eq!(
            records("a\nb\n\n\n c\n".to_string(), &Ending::Paragraph),
            ["a\nb", " c"]
        );
        let ending = Ending::Divider(pattern(";", "record separator").unwrap());
        assert_eq!(records("a b;c;\n".to_string(), &ending), ["a b", "c"]);
    }
}

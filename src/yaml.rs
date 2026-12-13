//! Reads and writes YAML.
//!
//! document   one YAML value. A stream holds several, divided by `---`.
//! rows       what a document gives: each item if it is a sequence, and itself if it is
//!            a mapping. With `source.rows`, the rows are those that the path leads
//!            to, as for JSON; see `format::Hop`.
//!
//! shape      how the documents of a file lie: a file of mappings gives a row for each,
//!            and is written back as documents and not as one sequence.
//! edit       writing rows back to the YAML file they were read from by changing its
//!            text; see `Editor` and `patch`.
//!
//! NOTE: an input is read whole before its first row is pushed, as the parser works on
//! text in memory.

use std::cell::Cell;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{bail, Context, Result};
use serde_saphyr::{Budget, Options};

use crate::format::{self, Cursor, Hop, Source};
use crate::json::{Line, BOOL, KEY, NULL, NUMBER, RESET, TEXT};
use crate::listen;
use crate::patch;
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

/// The documents of `text`. A number written with a point and no exponent is a decimal
/// with the digits it was written with, e.g. `577.10`, as it is when read from JSON.
fn documents(text: &str) -> Result<Vec<Value<'static>>, serde_saphyr::Error> {
    READING.set(text.to_string());
    let documents = serde_saphyr::from_multiple_with_options::<Written>(text, options());
    READING.take();
    Ok(documents?.into_iter().map(|written| written.0).collect())
}

thread_local! {
    /// The text that `documents()` is reading, from which `Written` takes the digits of
    /// a number.
    static READING: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// A YAML value whose numbers keep the digits they were written with. `serde_saphyr`
/// gives a number as a float, so each item and field is read with its place in the
/// text, and a float's digits are read again from there.
struct Written(Value<'static>);

impl<'de> serde::Deserialize<'de> for Written {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(WrittenVisitor)
    }
}

/// The value of `spanned`, with a float that its text writes as a decimal made one.
fn literal(spanned: serde_saphyr::Spanned<Written>) -> Value<'static> {
    let Value::Float(_) = spanned.value.0 else {
        return spanned.value.0;
    };
    let span = spanned.defined.span();
    let digits = span.byte_offset().zip(span.byte_len()).and_then(|(offset, length)| {
        READING.with_borrow(|text| {
            text.get(offset as usize..(offset + length) as usize)
                .map(str::to_string)
        })
    });
    digits
        .and_then(|digits| crate::value::number(digits.trim()))
        .unwrap_or(spanned.value.0)
}

struct WrittenVisitor;

impl<'de> serde::de::Visitor<'de> for WrittenVisitor {
    type Value = Written;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a YAML value")
    }

    fn visit_unit<E>(self) -> Result<Written, E> {
        Ok(Written(Value::Null))
    }

    fn visit_none<E>(self) -> Result<Written, E> {
        Ok(Written(Value::Null))
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Written, D::Error> {
        serde::Deserialize::deserialize(deserializer)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Written, E> {
        Ok(Written(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Written, E> {
        Ok(Written(Value::Int(value)))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Written, E> {
        Ok(Written(match i64::try_from(value) {
            Ok(value) => Value::Int(value),
            Err(_) => Value::Scalar(crate::scalar::Scalar::Int128(i128::from(value))),
        }))
    }

    fn visit_i128<E>(self, value: i128) -> Result<Written, E> {
        Ok(Written(match i64::try_from(value) {
            Ok(value) => Value::Int(value),
            Err(_) => Value::Scalar(crate::scalar::Scalar::Int128(value)),
        }))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Written, E> {
        Ok(Written(Value::Float(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Written, E> {
        Ok(Written(Value::Str(value.to_string().into())))
    }

    fn visit_string<E>(self, value: String) -> Result<Written, E> {
        Ok(Written(Value::Str(value.into())))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Written, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<serde_saphyr::Spanned<Written>>()? {
            items.push(literal(item));
        }
        Ok(Written(Value::Array(items.into())))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Written, A::Error> {
        let mut fields = Vec::new();
        while let Some(name) = map.next_key::<String>()? {
            fields.push((name, literal(map.next_value::<serde_saphyr::Spanned<Written>>()?)));
        }
        Ok(Written(Value::Object(fields.into())))
    }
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
        let documents = documents(&text).map_err(|error| anyhow::anyhow!("cannot read {input}: {error}"))?;
        let (count, mut any) = (documents.len(), false);
        if std::ptr::eq(input, &source.inputs[0]) {
            let mappings = count > 0 && documents.iter().all(|document| matches!(document, Value::Object(_)));
            source.documents.set(path.is_empty() && mappings);
        }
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

/// `text`, which is YAML as `serde_saphyr` writes it, coloured for a terminal: keys,
/// and each plain value by its kind.
///
/// NOTE: this reads the text a line at a time and knows only the layouts that
/// `serde_saphyr` writes: block mappings and sequences, a scalar on the line of its
/// key, and `|` and `>` blocks. A change of emitter needs this looked at again.
fn paint(text: &str) -> String {
    let mut painted = String::with_capacity(text.len() * 2);
    // The column of the key or item that a `|` or `>` block belongs to. The lines of
    // the block are those indented further.
    let mut block: Option<usize> = None;
    for line in text.split_inclusive('\n') {
        let (line, end) = match line.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (line, ""),
        };
        let mut rest = line.trim_start_matches(' ');
        let mut column = line.len() - rest.len();
        painted.push_str(&line[..column]);
        if block.is_some_and(|parent| rest.is_empty() || column > parent) {
            painted.push_str(&format!("{TEXT}{rest}{RESET}{end}"));
            continue;
        }
        block = None;
        while rest == "-" || rest.starts_with("- ") {
            let dash = rest.len().min(2);
            painted.push_str(&rest[..dash]);
            rest = &rest[dash..];
            column += dash;
        }
        let key = match rest.as_bytes().first() {
            Some(quote @ (b'"' | b'\'')) => rest[1..]
                .char_indices()
                .scan(false, |escaped, (at, letter)| {
                    let closes = letter as u32 == u32::from(*quote) && !*escaped;
                    *escaped = letter == '\\' && *quote == b'"' && !*escaped;
                    Some((at + 2, closes))
                })
                .find(|(_, closes)| *closes)
                .map(|(after, _)| after),
            _ => rest.find(": ").or_else(|| rest.strip_suffix(':').map(str::len)),
        };
        let key = key.filter(|at| *at > 0 && (rest[*at..].starts_with(": ") || &rest[*at..] == ":"));
        if let Some(at) = key {
            painted.push_str(&format!("{KEY}{}{RESET}:", &rest[..at]));
            rest = &rest[at + 1..];
        }
        let value = rest.trim_start_matches(' ');
        painted.push_str(&rest[..rest.len() - value.len()]);
        let colour = match value {
            "" | "[]" | "{}" | "---" => None,
            "null" | "~" => Some(NULL),
            "true" | "false" => Some(BOOL),
            value if value.starts_with(['|', '>']) => {
                block = Some(if key.is_some() {
                    column
                } else {
                    column.saturating_sub(2)
                });
                None
            }
            value if value.parse::<f64>().is_ok() => Some(NUMBER),
            _ => Some(TEXT),
        };
        match colour {
            Some(colour) => painted.push_str(&format!("{colour}{value}{RESET}{end}")),
            None => painted.push_str(&format!("{value}{end}")),
        }
    }
    painted
}

/// Adds to `rows` the rows that `path` leads to from `value`, and gives whether the
/// path led anywhere. `key` is the name of the column for the key of a row found by a
/// `Hop::Values`.
pub fn found(value: Value<'static>, path: &[Hop], key: &str, rows: &mut Vec<Value<'static>>) -> Result<bool> {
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

/// The mark that a decimal is written behind for `serde_saphyr`, which writes text that
/// starts with it plain, as it starts with no character that YAML gives a meaning.
///
/// NOTE: text of a row that holds these two private-use characters loses them.
pub const DECIMAL: &str = "\u{E000}\u{E001}";

/// `value` as YAML, with each decimal written with every digit it has, e.g. `577.10`.
/// Every YAML that hawk writes is made here.
pub fn to_string<T: serde::Serialize>(value: &T) -> Result<String> {
    Ok(serde_saphyr::to_string(value)?.replace(DECIMAL, ""))
}

/// Writes the rows pushed into it as one YAML sequence, a row to an item. If
/// `documents` is set, each row is written as a document, with `---` between them.
pub struct YamlSink {
    writer: BufWriter<Box<dyn Write>>,
    /// The key of each column, when the stream's layout names any.
    names: Option<Vec<String>>,
    written: bool,
    /// Whether the text is coloured for a terminal; see `paint()`.
    colour: bool,
    /// `Source::documents` of the source of the rows, if it is YAML.
    documents: Option<Rc<Cell<bool>>>,
}

impl YamlSink {
    pub fn new(writer: Box<dyn Write>, colour: bool, documents: Option<Rc<Cell<bool>>>) -> Self {
        YamlSink {
            writer: BufWriter::new(writer),
            names: None,
            written: false,
            colour,
            documents,
        }
    }

    fn documents(&self) -> bool {
        self.documents.as_ref().is_some_and(|documents| documents.get())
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
        let mut value = row.value();
        if crate::format::sort_keys() {
            crate::json::sort_keys(&mut value);
        }
        let item = match (self.documents(), self.written) {
            (true, false) => to_string(&value)?,
            (true, true) => format!("---\n{}", to_string(&value)?),
            (false, _) => to_string(&[value])?,
        };
        match self.colour {
            true => self.writer.write_all(paint(&item).as_bytes())?,
            false => self.writer.write_all(item.as_bytes())?,
        }
        self.written = true;
        if listen::live() {
            self.writer.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    /// A stream with no rows is written as the empty sequence, so that the output is
    /// still a sequence when read back. Written as documents, it is no document.
    fn finish(&mut self) -> Result<()> {
        if !self.written && !self.documents() {
            self.writer.write_all(b"[]\n")?;
        }
        self.writer.flush()?;
        Ok(())
    }
}

/// The largest file that is edited, in bytes. An edit takes about 60 times the size of
/// the file in memory.
const EDIT_LIMIT: usize = 16 << 20;

/// Writes the rows pushed into it back to `target`, the YAML file they were read from,
/// by editing its text; see `patch`.
///
/// The file is written again from its values, which drops its comments, when it
/// cannot be edited: it is over `EDIT_LIMIT`, `patch::edited()` gives `None`, or the
/// edited text does not read back as the rows; see `patch::holds()`. A warning says so if
/// the file has comments.
pub struct Editor {
    writer: BufWriter<Box<dyn Write>>,
    target: PathBuf,
    names: Option<Vec<String>>,
    rows: Vec<Value<'static>>,
}

impl Editor {
    pub fn new(writer: Box<dyn Write>, target: PathBuf) -> Self {
        Editor {
            writer: BufWriter::new(writer),
            target,
            names: None,
            rows: Vec::new(),
        }
    }

    /// The documents that `rows` make of a file whose documents are `before`. If there
    /// are as many rows as `before` gave, each takes the place of the one at its
    /// position. If not, a file of mappings takes each row as a document, and any
    /// other file takes the rows as the items of one sequence. E.g. two rows for a
    /// file of three mappings are two documents.
    fn after(before: &[Value<'static>], rows: Vec<Value<'static>>) -> Vec<Value<'static>> {
        let count = |document: &Value| match document {
            Value::Array(items) => items.len(),
            Value::Null => 0,
            _ => 1,
        };
        // `read()` pushes a value that is not a mapping or a sequence as a row of one
        // field, which comes back as a sequence of one item. `row` is the value that
        // takes the place of `was`.
        let plain = |was: &Value, row: Value<'static>| match (was, row) {
            (Value::Array(_) | Value::Object(_), row) => row,
            (_, Value::Array(fields)) if fields.len() == 1 => fields[0].clone(),
            (_, row) => row,
        };
        let sequence = |rows: Vec<Value<'static>>| Value::Array(rows.into());
        if before.iter().map(count).sum::<usize>() == rows.len() {
            let mut rows = rows.into_iter();
            let after = before.iter().map(|document| match document {
                Value::Array(items) => sequence(
                    items
                        .iter()
                        .zip(rows.by_ref())
                        .map(|(was, row)| plain(was, row))
                        .collect(),
                ),
                Value::Null => Value::Null,
                was => plain(was, rows.next().unwrap_or(Value::Null)),
            });
            return after.collect();
        }
        // Rows were added or removed. They are plain values if every item was.
        let first = before.iter().find_map(|document| match document {
            Value::Array(items) => items
                .iter()
                .find(|item| matches!(item, Value::Array(_) | Value::Object(_))),
            other => Some(other),
        });
        let rows: Vec<Value<'static>> = match first {
            Some(_) => rows,
            None => rows.into_iter().map(|row| plain(&Value::Null, row)).collect(),
        };
        match before {
            _ if before.iter().all(|document| matches!(document, Value::Object(_))) => rows,
            _ => vec![sequence(rows)],
        }
    }
}

impl Stage for Editor {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let mut value = row.value();
        if crate::format::sort_keys() {
            crate::json::sort_keys(&mut value);
        }
        self.rows.push(value);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let name = self.target.display();
        let text = std::fs::read_to_string(&self.target).with_context(|| format!("cannot read {name}"))?;
        let before = documents(&text).map_err(|error| anyhow::anyhow!("cannot read {name}: {error}"))?;
        let after = Self::after(&before, std::mem::take(&mut self.rows));
        let aliased = before.len() == after.len() && text.contains('*');
        let reads_back = |edited: &String| {
            documents(edited).is_ok_and(|read| {
                read.len() == after.len()
                    && (0..read.len()).all(|place| match aliased {
                        true => patch::holds(&before[place], &after[place], &read[place], true),
                        false => patch::same(&read[place], &after[place]),
                    })
            })
        };
        let unchanged =
            before.len() == after.len() && before.iter().zip(&after).all(|(was, now)| patch::same(was, now));
        let edited = match unchanged {
            true => Some(text.clone()),
            false => (text.len() <= EDIT_LIMIT)
                .then(|| patch::edited(&text, &before, &after))
                .flatten()
                .filter(reads_back),
        };
        let written = match edited {
            Some(edited) => edited,
            None => {
                if text
                    .lines()
                    .any(|line| line.trim_start().starts_with('#') || line.contains(" #"))
                {
                    eprintln!(
                        "hawk: warning: {name} could not be edited in place and was written again without its comments"
                    );
                }
                let documents: Vec<String> = after.iter().map(to_string).collect::<Result<_>>()?;
                documents.join("---\n")
            }
        };
        self.writer.write_all(written.as_bytes())?;
        self.writer.flush()?;
        Ok(())
    }
}

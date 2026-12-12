//! Reading and writing JSON.
//!
//! Glossary:
//!   document  one top-level value of an input. An input may hold several, one after
//!             another, each on one line or spanning many.
//!   row       an object or an array that is pushed into a stage. A document is a row,
//!             unless it is an array of rows, e.g. `[{"id": 1}, {"id": 2}]` is two rows
//!             and `[1, "ann"]` is one.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::io::{BufReader, BufWriter, Read, Write};
use std::rc::Rc;

use anyhow::{bail, Context, Result};
use bigdecimal::ToPrimitive;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeStruct, Serializer};
use serde::Deserialize;

use crate::format::{self, Cursor, Hop, Source};
use crate::listen;
use crate::record::{Layout, Record};
use crate::scalar::Scalar;
use crate::stage::Stage;
use crate::value::Value;

/// Pushes every row of every input of `source` into `stage`. Only one row is held in
/// memory at a time.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let path = source.hops()?;
    stage.start(&Layout::in_records())?;
    let mut emit = Emit {
        stage,
        cursor,
        key: source.key(),
        failure: None,
        found: false,
        done: false,
    };
    for input in &source.inputs {
        cursor.enter(input);
        let unread = Rc::new(Cell::new(true));
        let reader = Marked {
            reader: BufReader::new(source.open(input, false)?),
            unread: unread.clone(),
        };
        let mut documents = serde_json::Deserializer::from_reader(reader);
        let mut count = 0;
        emit.found = false;
        loop {
            unread.set(true);
            let rows = Rows {
                path: &path,
                emit: &mut emit,
            };
            match rows.deserialize(&mut documents) {
                Ok(()) => count += 1,
                Err(error) => match emit.failure.take() {
                    Some(failure) => return Err(failure),
                    None if emit.done => return emit.stage.finish(),
                    None if error.is_eof() && unread.get() => break,
                    None => return Err(error).with_context(|| format!("cannot read {input}")),
                },
            }
        }
        // A path that no document has is taken for a mistake. One that only some
        // have is not, as the documents of an input need not be alike.
        if !path.is_empty() && count > 0 && !emit.found {
            bail!(
                "cannot read {input}: no document has anything at the \"rows\" path \"{}\"",
                source.rows.as_deref().unwrap_or_default()
            );
        }
    }
    emit.stage.finish()
}

/// Sets `unread` to false once anything but whitespace has been read, which is how
/// `read()` tells the end of the input from a document that is cut short.
struct Marked<R> {
    reader: R,
    unread: Rc<Cell<bool>>,
}

impl<R: Read> Read for Marked<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        if buffer[..count].iter().any(|byte| !byte.is_ascii_whitespace()) {
            self.unread.set(false);
        }
        Ok(count)
    }
}

/// Where the rows found in a document go.
struct Emit<'a> {
    stage: &'a mut dyn Stage,
    cursor: &'a Cursor,
    /// The name of the column for the key of a row found by a `Hop::Values`.
    key: &'a str,
    /// The error from `stage`, kept here as a `serde` error cannot carry it.
    failure: Option<anyhow::Error>,
    /// Whether `stage` wants no more rows. Reading is then ended with an error, as a
    /// `serde` visitor has no other way out of a document.
    done: bool,
    /// Whether any document of the input being read had a value at the `rows` path.
    found: bool,
}

impl Emit<'_> {
    fn row<E: de::Error>(&mut self, row: Value<'static>) -> Result<(), E> {
        self.cursor.advance();
        let pushed = match row {
            Value::Array(_) | Value::Object(_) => self.stage.push(&row),
            // A document that is one plain value, such as `3`, is a row of one field.
            other => self.stage.push(&vec![other]),
        };
        pushed.map_err(|failure| self.fail(failure))?;
        self.done = self.stage.done();
        match self.done {
            true => Err(E::custom("stopped")),
            false => Ok(()),
        }
    }

    fn fail<E: de::Error>(&mut self, failure: anyhow::Error) -> E {
        self.failure = Some(failure);
        E::custom("stopped")
    }
}

/// Reads one value and emits it as a row, whatever it is, with the key it was found
/// under if it is a value of an object.
struct One<'a, 'b> {
    key: Option<String>,
    emit: &'a mut Emit<'b>,
}

impl<'de> DeserializeSeed<'de> for One<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        let value = Value::deserialize(deserializer)?;
        let row = match self.key {
            Some(key) => format::keyed(self.emit.key, key, value).map_err(|failure| self.emit.fail(failure))?,
            None => value,
        };
        self.emit.row(row)
    }
}

/// Reads one document and emits its rows. With a non-empty `path`, the rows are those
/// that `path` leads to, and the rest of the document is skipped.
struct Rows<'a, 'b> {
    path: &'a [Hop],
    emit: &'a mut Emit<'b>,
}

/// What a document must hold where `hop` applies, for an error message.
fn wanted(hop: &Hop) -> String {
    match hop {
        Hop::Key(key) => format!("an object with the key \"{key}\""),
        Hop::Items => "an array".to_string(),
        Hop::Values => "an object".to_string(),
    }
}

impl Rows<'_, '_> {
    /// Emits a document that is one plain value, such as `3`, as a row of one field.
    fn plain<E: de::Error>(self, value: Value<'static>) -> Result<(), E> {
        match self.path.first() {
            Some(hop) => Err(E::custom(format!("expected {}, found a {}", wanted(hop), value.kind()))),
            None => self.emit.row(value),
        }
    }
}

impl<'de> DeserializeSeed<'de> for Rows<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Rows<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.path.first() {
            Some(hop) => write!(f, "{}", wanted(hop)),
            None => write!(f, "an object or an array"),
        }
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (key, rest) = match self.path.split_first() {
            None => {
                let row = Value::deserialize(de::value::MapAccessDeserializer::new(map))?;
                return self.emit.row(row);
            }
            Some((Hop::Key(key), rest)) => (key, rest),
            Some((Hop::Items, _)) => return Err(de::Error::custom("expected an array, found an object")),
            Some((Hop::Values, rest)) => {
                self.emit.found |= rest.is_empty();
                while let Some(name) = map.next_key::<String>()? {
                    match rest.is_empty() {
                        // NOTE: a number is given as a map of this one key; see `DIGITS`.
                        _ if name == DIGITS => return Err(de::Error::custom("expected an object, found a number")),
                        true => map.next_value_seed(One {
                            key: Some(name),
                            emit: &mut *self.emit,
                        })?,
                        false => map.next_value_seed(Rows {
                            path: rest,
                            emit: &mut *self.emit,
                        })?,
                    }
                }
                return Ok(());
            }
        };
        while let Some(name) = map.next_key::<Cow<str>>()? {
            match name == *key {
                true => {
                    self.emit.found |= rest.is_empty();
                    map.next_value_seed(Rows {
                        path: rest,
                        emit: &mut *self.emit,
                    })?
                }
                false => drop(map.next_value::<IgnoredAny>()?),
            }
        }
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::BoolDeserializer::new(value))?)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::I64Deserializer::new(value))?)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::U64Deserializer::new(value))?)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::F64Deserializer::new(value))?)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::StrDeserializer::new(value))?)
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.plain(Value::deserialize(de::value::UnitDeserializer::new())?)
    }

    /// An array whose first item is an object or an array is an array of rows. Any other
    /// array is one row.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        match self.path.split_first() {
            None => {}
            Some((Hop::Items, rest)) => {
                self.emit.found |= rest.is_empty();
                loop {
                    let more = match rest.is_empty() {
                        true => seq.next_element_seed(One {
                            key: None,
                            emit: &mut *self.emit,
                        })?,
                        false => seq.next_element_seed(Rows {
                            path: rest,
                            emit: &mut *self.emit,
                        })?,
                    };
                    if more.is_none() {
                        return Ok(());
                    }
                }
            }
            Some((hop, _)) => return Err(de::Error::custom(format!("expected {}, found an array", wanted(hop)))),
        }
        match seq.next_element::<Value>()? {
            None => Ok(()),
            Some(first @ (Value::Array(_) | Value::Object(_))) => {
                self.emit.row(first)?;
                while let Some(row) = seq.next_element::<Value>()? {
                    self.emit.row(row)?;
                }
                Ok(())
            }
            Some(first) => {
                let mut items = vec![first];
                while let Some(item) = seq.next_element::<Value>()? {
                    items.push(item);
                }
                self.emit.row(Value::Array(Cow::Owned(items)))
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value<'static> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Parsed)
    }
}

struct Parsed;

impl<'de> Visitor<'de> for Parsed {
    type Value = Value<'static>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Int(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(i64::try_from(value).map_or(Value::Scalar(Scalar::Int128(i128::from(value))), Value::Int))
    }

    /// A float from a format that does not give the number as written, such as YAML.
    /// It is the decimal it prints as, unless it prints with an exponent.
    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        let plain = value == 0.0 || (1e-5..1e16).contains(&value.abs());
        Ok(plain
            .then(|| crate::value::number(&value.to_string()))
            .flatten()
            .unwrap_or(Value::Float(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Value::Str(Cow::Owned(value.to_string())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::Str(Cow::Owned(value)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(Cow::Owned(items)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = Vec::new();
        while let Some(field) = map.next_entry()? {
            fields.push(field);
        }
        // A JSON number; see `DIGITS`.
        if let [(name, Value::Str(digits))] = fields.as_slice() {
            if name == DIGITS {
                let float = || digits.parse().map(Value::Float).map_err(de::Error::custom);
                return crate::value::number(digits).map_or_else(float, Ok);
            }
        }
        Ok(Value::Object(Cow::Owned(fields)))
    }
}

/// `Value::Text` is written as the value `Value::infer()` gives, e.g. `007` as `7`. A
/// scalar is written as a string, apart from an `Int128` and a `Decimal`, which are
/// numbers.
impl Serialize for Value<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Int(value) => serializer.serialize_i64(*value),
            Value::Float(value) => serializer.serialize_f64(*value),
            Value::Str(value) => serializer.serialize_str(value),
            Value::Text(_) => self.borrowed().infer().serialize(serializer),
            Value::Array(items) => serializer.collect_seq(items.iter()),
            Value::Object(fields) => serializer.collect_map(fields.iter().map(|(name, value)| (name, value))),
            Value::Scalar(Scalar::Int128(value)) => serializer.serialize_i128(*value),
            // NOTE: only `serde_json` can be given the digits of a number, through a
            // struct of this name, which its `arbitrary_precision` feature reads.
            Value::Scalar(Scalar::Decimal(value)) if std::any::type_name::<S>().contains("serde_json") => {
                let mut number = serializer.serialize_struct(DIGITS, 1)?;
                number.serialize_field(DIGITS, &value.to_plain_string())?;
                number.end()
            }
            Value::Scalar(Scalar::Decimal(value)) => match value.to_f64() {
                Some(float) if float.is_finite() => serializer.serialize_f64(float),
                _ => serializer.collect_str(value),
            },
            Value::Scalar(scalar) => serializer.collect_str(scalar),
        }
    }
}

/// The name by which `serde_json` passes a number as its digits, which is the one key
/// of the map it gives a visitor in place of a number.
const DIGITS: &str = "$serde_json::private::Number";

/// The JSON text of `value` on one line.
pub fn text(value: &Value<'_>) -> String {
    serde_json::to_string(value).expect("a value always has a JSON form")
}

/// Writes each row pushed into it as one line of JSON.
pub struct JsonSink {
    writer: BufWriter<Box<dyn Write>>,
    /// The key of each column, when the stream's layout names any.
    names: Option<Vec<String>>,
    /// Whether a row is indented over several lines.
    pretty: bool,
    /// Whether values are coloured for a terminal; see `paint()`.
    colour: bool,
}

impl JsonSink {
    pub fn new(writer: Box<dyn Write>, pretty: bool, colour: bool) -> Self {
        JsonSink {
            writer: BufWriter::new(writer),
            names: None,
            pretty,
            colour,
        }
    }
}

impl Stage for JsonSink {
    /// Rows are objects if any column has a name, and an unnamed column is then given
    /// its 1-based position as its key. This matches the header row of `TableSink`.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        match (self.colour, format::sort_keys(), self.pretty) {
            (true, sort, pretty) => {
                let mut value = row.value();
                if sort {
                    sort_keys(&mut value);
                }
                let mut text = String::new();
                paint(&value, pretty.then_some(0), &mut text);
                self.writer.write_all(text.as_bytes())?;
            }
            (false, true, pretty) => {
                let mut value = row.value();
                sort_keys(&mut value);
                match pretty {
                    true => serde_json::to_writer_pretty(&mut self.writer, &value)?,
                    false => serde_json::to_writer(&mut self.writer, &value)?,
                }
            }
            (false, false, true) => serde_json::to_writer_pretty(&mut self.writer, &row)?,
            (false, false, false) => serde_json::to_writer(&mut self.writer, &row)?,
        }
        self.writer.write_all(b"\n")?;
        if listen::live() {
            self.writer.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Puts the keys of every object inside `value` in order.
pub fn sort_keys(value: &mut Value<'static>) {
    match value {
        Value::Object(fields) => {
            let fields = fields.to_mut();
            fields.sort_by(|(a, _), (b, _)| a.cmp(b));
            fields.iter_mut().for_each(|(_, value)| sort_keys(value));
        }
        Value::Array(items) => items.to_mut().iter_mut().for_each(sort_keys),
        _ => {}
    }
}

/// The terminal codes that colour JSON and YAML: keys, text, numbers, true and false, and null.
pub const KEY: &str = "\x1b[1;34m";
pub const TEXT: &str = "\x1b[32m";
pub const NUMBER: &str = "\x1b[36m";
pub const BOOL: &str = "\x1b[33m";
pub const NULL: &str = "\x1b[90m";
pub const RESET: &str = "\x1b[0m";

/// Adds the JSON text of `value` to `text`, coloured for a terminal. With `depth`, it
/// is indented as `serde_json` indents, starting that many levels in, and without it
/// is on one line.
fn paint(value: &Value<'_>, depth: Option<usize>, text: &mut String) {
    let coloured = |colour: &str, value: &Value<'_>, text: &mut String| {
        text.push_str(colour);
        text.push_str(&self::text(value));
        text.push_str(RESET);
    };
    let line = |depth: Option<usize>, text: &mut String| {
        if let Some(depth) = depth {
            text.push('\n');
            text.push_str(&"  ".repeat(depth));
        }
    };
    let inner = depth.map(|depth| depth + 1);
    match value {
        Value::Text(_) => paint(&value.borrowed().infer(), depth, text),
        Value::Null => coloured(NULL, value, text),
        Value::Bool(_) => coloured(BOOL, value, text),
        Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Int128(_) | Scalar::Decimal(_)) => {
            coloured(NUMBER, value, text)
        }
        Value::Str(_) | Value::Scalar(_) => coloured(TEXT, value, text),
        Value::Array(items) if items.is_empty() => text.push_str("[]"),
        Value::Object(fields) if fields.is_empty() => text.push_str("{}"),
        Value::Array(items) => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                line(inner, text);
                paint(item, inner, text);
            }
            line(depth, text);
            text.push(']');
        }
        Value::Object(fields) => {
            text.push('{');
            for (index, (name, field)) in fields.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                line(inner, text);
                coloured(KEY, &Value::Str(Cow::Borrowed(name)), text);
                text.push_str(if depth.is_some() { ": " } else { ":" });
                paint(field, inner, text);
            }
            line(depth, text);
            text.push('}');
        }
    }
}

/// A row as `JsonSink` and `YamlSink` write it: an object if the layout or the record names the
/// fields, and otherwise an array.
pub struct Line<'a> {
    pub names: Option<&'a [String]>,
    pub record: &'a dyn Record,
}

impl Line<'_> {
    /// The row as one value that borrows nothing.
    pub fn value(&self) -> Value<'static> {
        let record = self.record;
        let values = (0..record.len()).map(|position| record.get(position).owned());
        match self.names {
            Some(names) => Value::Object(Cow::Owned(
                names
                    .iter()
                    .enumerate()
                    .map(|(position, name)| (name.clone(), record.get(position).owned()))
                    .collect(),
            )),
            None if record.named() => Value::Object(Cow::Owned(
                (0..record.len())
                    .map(|position| record.name(position).unwrap_or_default().to_string())
                    .zip(values)
                    .collect(),
            )),
            None => Value::Array(Cow::Owned(values.collect())),
        }
    }

    /// The key of each column of `layout`, if it names any. An unnamed column is given
    /// its 1-based position as its key.
    pub fn names(layout: &Layout) -> Option<Vec<String>> {
        let key = |(position, name): (usize, &Option<String>)| name.clone().unwrap_or((position + 1).to_string());
        layout
            .columns()
            .filter(|columns| columns.iter().any(Option::is_some))
            .map(|columns| columns.iter().enumerate().map(key).collect())
    }
}

impl Serialize for Line<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let record = self.record;
        let positions = 0..record.len();
        match self.names {
            Some(names) => {
                let mut map = serializer.serialize_map(Some(names.len()))?;
                for (position, name) in names.iter().enumerate() {
                    map.serialize_entry(name, &record.get(position))?;
                }
                map.end()
            }
            None if record.named() => serializer.collect_map(
                positions.map(|position| (record.name(position).unwrap_or_default(), record.get(position))),
            ),
            None => serializer.collect_seq(positions.map(|position| record.get(position))),
        }
    }
}

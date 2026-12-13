//! Reads and writes XML.
//!
//! An element is a value by what it holds:
//!   text only                  the text, e.g. `<n>ann</n>` is `n = "ann"`
//!   nothing                    null
//!   attributes or elements     an object. An attribute `id` is the key `@id`, and
//!                              text beside them is the key `#text`.
//!   the same name more than    a list under that name, e.g. two `<item>`s are
//!   once in its parent         `item = { ..., ... }`
//!
//! A document is one row, an object with the root element as its only key. With
//! `source.rows` the rows are those the path leads to, as for JSON, e.g.
//! `rows = "orders.order"`. One `<order>` and several both give a row for each.
//!
//! Text is a number where it looks like one, as for CSV. Space around text is
//! dropped. Comments, processing instructions and the declaration are not kept.
//!
//! NOTE: an element that may repeat is a list only when it does, so a program that
//! walks `order.item` sees an object for an order of one item. A `rows` path does not
//! have this problem.

use std::borrow::Cow;
use std::io::{BufWriter, Read, Write};

use anyhow::{anyhow, bail, Context, Result};
use quick_xml::escape::{escape, partial_escape, unescape};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::format::{Cursor, Source};
use crate::json::{self, Line};
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;
use crate::yaml;

type Field = (String, Value<'static>);

/// The key of the text of an element that also has attributes or elements.
const TEXT: &str = "#text";

/// An element that is open while its content is read.
struct Open {
    name: String,
    fields: Vec<Field>,
    text: String,
}

impl Open {
    fn new(start: &BytesStart) -> Result<Open> {
        let mut fields = Vec::new();
        for attribute in start.attributes() {
            let attribute = attribute?;
            let key = format!("@{}", attribute.key.as_ref());
            let value = unescape(&attribute.value)?.into_owned();
            fields.push((key, Value::Text(Cow::Owned(value))));
        }
        Ok(Open {
            name: start.name().as_ref().to_string(),
            fields,
            text: String::new(),
        })
    }

    /// Adds a child element. A second child of a name makes a list of the two.
    fn add(&mut self, name: String, value: Value<'static>) {
        match self.fields.iter_mut().find(|(key, _)| *key == name) {
            Some((_, Value::Array(items))) if !name.starts_with('@') => items.to_mut().push(value),
            Some((_, held)) => {
                let first = std::mem::replace(held, Value::Null);
                *held = Value::Array(Cow::Owned(vec![first, value]));
            }
            None => self.fields.push((name, value)),
        }
    }

    fn value(mut self) -> (String, Value<'static>) {
        let text = self.text.trim();
        let value = match (self.fields.is_empty(), text.is_empty()) {
            (true, true) => Value::Null,
            (true, false) => Value::Text(Cow::Owned(text.to_string())),
            (false, true) => Value::Object(Cow::Owned(self.fields)),
            (false, false) => {
                self.fields
                    .push((TEXT.to_string(), Value::Text(Cow::Owned(text.to_string()))));
                Value::Object(Cow::Owned(self.fields))
            }
        };
        (self.name, value)
    }
}

/// The document that `text` holds: an object with the root element as its key.
fn document(text: &str) -> Result<Value<'static>> {
    let mut reader = Reader::from_str(text);
    // The elements that are open, the innermost last. The first stands for the document.
    let mut open = vec![Open {
        name: String::new(),
        fields: Vec::new(),
        text: String::new(),
    }];
    let close = |open: &mut Vec<Open>| {
        let (name, value) = open.pop().expect("an element is open").value();
        open.last_mut().expect("the document is open").add(name, value);
    };
    loop {
        match reader.read_event()? {
            Event::Start(start) => open.push(Open::new(&start)?),
            Event::Empty(start) => {
                open.push(Open::new(&start)?);
                close(&mut open);
            }
            Event::End(_) if open.len() > 1 => close(&mut open),
            Event::Text(text) => open.last_mut().expect("the document is open").text.push_str(&text),
            Event::CData(text) => open.last_mut().expect("the document is open").text.push_str(&text),
            Event::GeneralRef(name) => {
                let entity = format!("&{};", &*name);
                let text = unescape(&entity).map_err(|error| anyhow!("{entity}: {error}"))?;
                open.last_mut().expect("the document is open").text.push_str(&text);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    match open.pop() {
        Some(document) if open.is_empty() && !document.fields.is_empty() => {
            Ok(Value::Object(Cow::Owned(document.fields)))
        }
        Some(_) if open.is_empty() => bail!("there is no element"),
        _ => bail!("an element is not closed"),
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
        let document = document(&text).map_err(|error| anyhow!("cannot read {input}: {error}"))?;
        let mut rows = Vec::new();
        if !yaml::found(document, &path, source.key(), &mut rows)? {
            bail!(
                "cannot read {input}: there is nothing at the \"rows\" path \"{}\"",
                source.rows.as_deref().unwrap_or_default()
            );
        }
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
    stage.finish()
}

/// Whether `name` can be the name of an element or an attribute.
fn nameable(name: &str) -> bool {
    let first = |letter: char| letter.is_alphabetic() || letter == '_' || letter == ':';
    name.starts_with(first)
        && name
            .chars()
            .all(|letter| first(letter) || letter.is_numeric() || letter == '-' || letter == '.')
}

/// Adds the element `name` that holds `value` to `text`, indented by `depth` levels. A
/// list is an element for each item.
fn element(name: &str, value: &Value, depth: usize, text: &mut String) -> Result<()> {
    if !nameable(name) {
        bail!("\"{name}\" cannot be the name of an XML element");
    }
    let indent = "  ".repeat(depth);
    match value {
        Value::Array(items) => {
            for item in items.iter() {
                match item {
                    Value::Array(_) => bail!("XML cannot hold a list directly inside a list, as \"{name}\" has"),
                    item => element(name, item, depth, text)?,
                }
            }
        }
        Value::Object(fields) => {
            text.push_str(&format!("{indent}<{name}"));
            for (key, value) in fields.iter() {
                if let Some(attribute) = key.strip_prefix('@') {
                    if !nameable(attribute) {
                        bail!("\"{attribute}\" cannot be the name of an XML attribute");
                    }
                    text.push_str(&format!(" {attribute}=\"{}\"", escape(scalar(value))));
                }
            }
            let own = fields
                .iter()
                .find(|(key, _)| key == TEXT)
                .map(|(_, value)| scalar(value));
            let children: Vec<&Field> = fields
                .iter()
                .filter(|(key, _)| !key.starts_with('@') && key != TEXT)
                .collect();
            match (own, children.is_empty()) {
                (None, true) => text.push_str("/>\n"),
                (Some(own), true) => text.push_str(&format!(">{}</{name}>\n", partial_escape(own))),
                (own, false) => {
                    text.push_str(">\n");
                    if let Some(own) = own {
                        text.push_str(&format!("{indent}  {}\n", partial_escape(own)));
                    }
                    for (key, value) in children {
                        element(key, value, depth + 1, text)?;
                    }
                    text.push_str(&format!("{indent}</{name}>\n"));
                }
            }
        }
        Value::Null => text.push_str(&format!("{indent}<{name}/>\n")),
        value => text.push_str(&format!("{indent}<{name}>{}</{name}>\n", partial_escape(scalar(value)))),
    }
    Ok(())
}

/// The text of a value that is written as text or as an attribute. A list or an
/// object, which an attribute cannot hold, is its JSON.
fn scalar<'a>(value: &'a Value) -> Cow<'a, str> {
    match value {
        Value::Array(_) | Value::Object(_) => Cow::Owned(json::text(value)),
        value => value.text(),
    }
}

/// The element that holds the rows when there is not one row with one key.
const ROWS: &str = "rows";
/// The element that holds each of those rows.
const ROW: &str = "row";

/// Writes the rows pushed into it as an XML document, indented by two spaces. One row
/// with one key is written as that element, which is how a document is read. Anything
/// else is a `ROWS` element with a `ROW` for each row.
pub struct XmlSink {
    writer: BufWriter<Box<dyn Write>>,
    names: Option<Vec<String>>,
    /// The first row, until a second row or the end says how it is written.
    first: Option<Value<'static>>,
    wrapped: bool,
}

impl XmlSink {
    pub fn new(writer: Box<dyn Write>) -> Self {
        XmlSink {
            writer: BufWriter::new(writer),
            names: None,
            first: None,
            wrapped: false,
        }
    }

    fn row(&mut self, row: &Value) -> Result<()> {
        let mut text = String::new();
        element(ROW, row, 1, &mut text)?;
        Ok(self.writer.write_all(text.as_bytes())?)
    }
}

impl Stage for XmlSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let mut value = match row.value() {
            Value::Array(items) => Value::Object(
                items
                    .iter()
                    .enumerate()
                    .map(|(place, item)| (format!("_{}", place + 1), item.clone()))
                    .collect(),
            ),
            value => value,
        };
        if crate::format::sort_keys() {
            json::sort_keys(&mut value);
        }
        if !self.wrapped && self.first.is_none() {
            self.first = Some(value);
            return Ok(());
        }
        if let Some(first) = self.first.take() {
            self.writer.write_all(format!("<{ROWS}>\n").as_bytes())?;
            self.wrapped = true;
            self.row(&first)?;
        }
        self.row(&value)
    }

    fn finish(&mut self) -> Result<()> {
        match self.first.take() {
            Some(Value::Object(fields)) if fields.len() == 1 && !fields[0].0.starts_with(['@', '#']) => {
                let mut text = String::new();
                match &fields[0].1 {
                    Value::Array(_) => bail!("a list cannot be the root of an XML document"),
                    value => element(&fields[0].0, value, 0, &mut text)?,
                }
                self.writer.write_all(text.as_bytes())?;
            }
            Some(first) => {
                self.writer.write_all(format!("<{ROWS}>\n").as_bytes())?;
                self.row(&first)?;
                self.writer.write_all(format!("</{ROWS}>\n").as_bytes())?;
            }
            None if self.wrapped => self.writer.write_all(format!("</{ROWS}>\n").as_bytes())?,
            None => self.writer.write_all(format!("<{ROWS}/>\n").as_bytes())?,
        }
        Ok(self.writer.flush()?)
    }
}

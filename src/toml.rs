//! Reads and writes TOML.
//!
//! document   a TOML file, which is one table. It gives one row, or with `source.rows`
//!            the rows that the path leads to, as for JSON; see `format::Hop`.
//! edit       writing the row back to the file it was read from by changing its text,
//!            which keeps comments and layout; see `edited()`.
//!
//! NOTE: TOML has no null, so a field that is null is left out when written. The
//! order of keys carries no meaning in TOML, and a change of order alone is not
//! written.

use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike};

use crate::format::{Cursor, Source};
use crate::json::{self, Line};
use crate::patch;
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;
use crate::yaml;

type Field = (String, Value<'static>);

/// The table that `text` holds. A date or time is a string, as in YAML, and a float
/// written with a point and no exponent is a decimal with the digits it was written
/// with, e.g. `577.10`, as it is when read from JSON.
fn document(text: &str) -> Result<Value<'static>, toml_edit::TomlError> {
    fn of_table(table: &dyn TableLike) -> Value<'static> {
        Value::Object(
            table
                .iter()
                .map(|(key, item)| (key.to_string(), of_item(item)))
                .collect(),
        )
    }
    fn of_item(item: &Item) -> Value<'static> {
        match item {
            Item::None => Value::Null,
            Item::Value(value) => of_value(value),
            Item::Table(found) => of_table(found),
            Item::ArrayOfTables(tables) => Value::Array(tables.iter().map(|found| of_table(found)).collect()),
        }
    }
    fn of_value(value: &toml_edit::Value) -> Value<'static> {
        match value {
            toml_edit::Value::String(text) => Value::Str(text.value().clone().into()),
            toml_edit::Value::Integer(number) => Value::Int(*number.value()),
            toml_edit::Value::Float(number) => number
                .as_repr()
                .and_then(|written| written.as_raw().as_str())
                .and_then(|written| crate::value::number(written.trim()))
                .unwrap_or(Value::Float(*number.value())),
            toml_edit::Value::Boolean(truth) => Value::Bool(*truth.value()),
            toml_edit::Value::Datetime(time) => Value::Str(time.value().to_string().into()),
            toml_edit::Value::Array(items) => Value::Array(items.iter().map(of_value).collect()),
            toml_edit::Value::InlineTable(found) => of_table(found),
        }
    }
    Ok(of_table(text.parse::<DocumentMut>()?.as_table()))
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

/// `value` with its keys in order at every level, to compare two tables whatever the
/// order of their keys.
fn ordered(value: &Value<'static>) -> Value<'static> {
    let mut value = value.clone();
    json::sort_keys(&mut value);
    value
}

fn same(a: &Value<'static>, b: &Value<'static>) -> bool {
    patch::same(&ordered(a), &ordered(b))
}

fn find<'a>(fields: &'a [Field], key: &str) -> Option<&'a Field> {
    fields.iter().find(|(name, _)| name == key)
}

/// `value` without the fields that are null, at every level.
fn without_nulls(value: Value<'static>) -> Value<'static> {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_owned()
                .into_iter()
                .filter(|(_, value)| *value != Value::Null)
                .map(|(key, value)| (key, without_nulls(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_owned().into_iter().map(without_nulls).collect()),
        other => other,
    }
}

/// `value` as a TOML value, where a table is an inline table. `None` for a null. A
/// number keeps its digits, so the decimal `1.10` is written as `1.10`.
fn value(value: &Value<'static>) -> Option<toml_edit::Value> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(value) => (*value).into(),
        Value::Int(value) => (*value).into(),
        Value::Float(value) => (*value).into(),
        Value::Str(text) => text.as_ref().into(),
        Value::Text(_) => match value.clone().infer() {
            Value::Text(text) => text.as_ref().into(),
            inferred => return self::value(&inferred),
        },
        Value::Array(items) => toml_edit::Value::Array(items.iter().map(self::value).collect::<Option<Array>>()?),
        Value::Object(fields) => {
            let mut table = InlineTable::new();
            for (key, field) in fields.iter() {
                table.insert(key, self::value(field)?);
            }
            toml_edit::Value::InlineTable(table)
        }
        Value::Scalar(scalar) => {
            let text = scalar.to_string();
            match text.parse::<toml_edit::Value>() {
                Ok(number @ (toml_edit::Value::Integer(_) | toml_edit::Value::Float(_))) => number,
                _ => text.into(),
            }
        }
    })
}

/// `value` as an item of a table that has a header of its own: a table is written
/// under a `[header]`, and a list of tables under `[[header]]`s.
fn item(value: &Value<'static>) -> Option<Item> {
    Some(match value {
        Value::Object(fields) => Item::Table(table(fields)?),
        Value::Array(items) if !items.is_empty() && items.iter().all(|item| matches!(item, Value::Object(_))) => {
            let mut tables = ArrayOfTables::new();
            for item in items.iter() {
                let Value::Object(fields) = item else { return None };
                tables.push(table(fields)?);
            }
            Item::ArrayOfTables(tables)
        }
        other => Item::Value(self::value(other)?),
    })
}

fn table(fields: &[Field]) -> Option<Table> {
    let mut table = Table::new();
    // A table that holds only tables is then written without a header of its own.
    table.set_implicit(true);
    for (key, field) in fields {
        table.insert(key, item(field)?);
    }
    Some(table)
}

/// Edits `table` from the fields `old` to the fields `new`. `inline` says whether it
/// is an inline table, whose values are all on its line.
fn patch_table(table: &mut dyn TableLike, old: &[Field], new: &[Field], inline: bool) -> bool {
    for (key, _) in old.iter().filter(|(key, _)| find(new, key).is_none()) {
        table.remove(key);
    }
    new.iter().all(|(key, now)| match find(old, key) {
        Some((_, was)) if same(was, now) => true,
        Some((_, was)) if table.get_mut(key).is_some_and(|held| patch_item(held, was, now)) => true,
        _ => {
            let fresh = match inline {
                true => value(now).map(Item::Value),
                false => item(now),
            };
            fresh.map(|fresh| table.insert(key, fresh)).is_some()
        }
    })
}

/// Edits `held`, which holds `was`, to hold `now`. `false` if it could not, and the
/// caller then puts a newly written item in its place.
fn patch_item(held: &mut Item, was: &Value<'static>, now: &Value<'static>) -> bool {
    match (held, was, now) {
        (Item::Table(table), Value::Object(old), Value::Object(new)) => patch_table(table, old, new, false),
        (Item::ArrayOfTables(tables), Value::Array(old), Value::Array(new)) => {
            let front = old.iter().zip(new.iter()).take_while(|(a, b)| same(a, b)).count();
            let back = old[front..]
                .iter()
                .rev()
                .zip(new[front..].iter().rev())
                .take_while(|(a, b)| same(a, b))
                .count();
            let (gone, come) = (&old[front..old.len() - back], &new[front..new.len() - back]);
            if gone.len() == come.len() {
                return gone.iter().zip(come).enumerate().all(|(place, pair)| match pair {
                    (Value::Object(old), Value::Object(new)) => tables
                        .get_mut(front + place)
                        .is_some_and(|table| patch_table(table, old, new, false)),
                    _ => false,
                });
            }
            // Tables are only removed, or only added at the end, without the rest
            // being written again.
            if come.is_empty() {
                (0..gone.len()).for_each(|_| drop(tables.remove(front)));
                return true;
            }
            gone.is_empty()
                && back == 0
                && come.iter().all(|new| match new {
                    Value::Object(fields) => self::table(fields).map(|table| tables.push(table)).is_some(),
                    _ => false,
                })
        }
        (Item::Value(held), _, _) => patch_value(held, was, now),
        _ => false,
    }
}

/// Edits the value `held`, which holds `was`, to hold `now`. A value that is replaced
/// keeps the spaces and the comment around it.
fn patch_value(held: &mut toml_edit::Value, was: &Value<'static>, now: &Value<'static>) -> bool {
    if same(was, now) {
        return true;
    }
    match (&mut *held, was, now) {
        (toml_edit::Value::InlineTable(table), Value::Object(old), Value::Object(new)) => {
            patch_table(table, old, new, true)
        }
        (toml_edit::Value::Array(array), Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            (0..old.len()).all(|place| {
                array
                    .get_mut(place)
                    .is_some_and(|held| patch_value(held, &old[place], &new[place]))
            })
        }
        _ => {
            let Some(mut fresh) = value(now) else {
                return false;
            };
            *fresh.decor_mut() = held.decor().clone();
            *held = fresh;
            true
        }
    }
}

/// `text` edited so that the table it holds becomes `after`. `None` if it could not
/// be: it does not parse, or the edited text does not read back as `after`.
fn edited(text: &str, after: &Value<'static>) -> Option<String> {
    let before = document(text).ok()?;
    if same(&before, after) {
        return Some(text.to_string());
    }
    let (Value::Object(old), Value::Object(new)) = (&before, after) else {
        return None;
    };
    let mut parsed = text.parse::<DocumentMut>().ok()?;
    if !patch_table(parsed.as_table_mut(), old, new, false) {
        return None;
    }
    let edited = parsed.to_string();
    document(&edited).is_ok_and(|read| same(&read, after)).then_some(edited)
}

/// Writes the row pushed into it as a TOML document. If `target` is set, it is the
/// file the row was read from, and its text is edited to hold the row; see `edited()`.
/// A file that cannot be edited is written again from the row, with a warning if it
/// has comments.
///
/// NOTE: a TOML file is one table, so more than one row is an error.
pub struct TomlSink {
    writer: BufWriter<Box<dyn Write>>,
    target: Option<PathBuf>,
    names: Option<Vec<String>>,
    rows: Vec<Value<'static>>,
}

impl TomlSink {
    pub fn new(writer: Box<dyn Write>, target: Option<PathBuf>) -> Self {
        TomlSink {
            writer: BufWriter::new(writer),
            target,
            names: None,
            rows: Vec::new(),
        }
    }
}

impl Stage for TomlSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if !self.rows.is_empty() {
            bail!("TOML holds one table, and there is more than one row to write");
        }
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        self.rows.push(without_nulls(row.value()));
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let Some(row) = self.rows.pop() else {
            return Ok(self.writer.flush()?);
        };
        let Value::Object(fields) = &row else {
            bail!("TOML holds a table of named values, and the row to write has no names");
        };
        let text = match &self.target {
            Some(target) => {
                let name = target.display();
                Some(std::fs::read_to_string(target).with_context(|| format!("cannot read {name}"))?)
            }
            None => None,
        };
        let written = match text.as_deref().and_then(|text| edited(text, &row)) {
            Some(edited) => edited,
            None => {
                if let (Some(text), Some(target)) = (&text, &self.target) {
                    if text.lines().any(|line| line.contains('#')) {
                        eprintln!(
                            "hawk: warning: {} could not be edited in place and was written again without its comments",
                            target.display()
                        );
                    }
                }
                let mut document = DocumentMut::new();
                let table = table(fields).ok_or_else(|| anyhow!("TOML cannot hold a list with a null in it"))?;
                *document.as_table_mut() = table;
                match crate::format::sort_keys() {
                    true => {
                        document.as_table_mut().sort_values();
                        document.to_string()
                    }
                    false => document.to_string(),
                }
            }
        };
        self.writer.write_all(written.as_bytes())?;
        self.writer.flush()?;
        Ok(())
    }
}

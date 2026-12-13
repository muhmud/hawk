//! Reads and writes the formats that are lines of a key and a value.
//!
//! logfmt       a row to a line, e.g. `level=info msg="it works" took=3ms`
//! env          a file of `NAME=value` lines, as a shell or Docker reads. One row.
//! properties   a file of `key=value` lines, as Java reads. One row, in which a key
//!              with dots is a path: `db.port=5432` is `{db = {port = 5432}}`.
//! entry        the lines of an env or properties file that give one key its value
//! flat         the keys and values of a row as the lines of a file hold them, e.g.
//!              `[("db.port", "5432")]`
//!
//! A value is text, read as a number where it looks like one, as for CSV.
//!
//! An env or properties file written back to itself is edited: the lines of a key
//! whose value is unchanged stay as written, as do comments and empty lines. A changed
//! value has its line written again, a new key is added at the end, and the lines of
//! a key that is gone are removed.

use std::borrow::Cow;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::ops::Range;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use crate::format::{Cursor, Source};
use crate::json::{self, Line};
use crate::listen;
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;

type Field = (String, Value<'static>);

/// Which of the two file formats a file of entries is in.
#[derive(Clone, Copy, PartialEq)]
pub enum Dialect {
    Env,
    Properties,
}

/// A value read from a line: text that is a number if it looks like one.
fn text(value: String) -> Value<'static> {
    Value::Text(Cow::Owned(value))
}

/// The fields of one logfmt line. A key with no `=` is `true`. A quoted value is a
/// string whatever it holds.
fn logfmt(line: &str) -> Vec<Field> {
    let mut fields = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let end = rest
            .find(|letter: char| letter == '=' || letter.is_whitespace())
            .unwrap_or(rest.len());
        let key = rest[..end].to_string();
        rest = &rest[end..];
        let value = match rest.strip_prefix('=') {
            None => Value::Bool(true),
            Some(after) => match after.strip_prefix('"') {
                Some(quoted) => {
                    let (mut value, mut escaped, mut end) = (String::new(), false, quoted.len());
                    for (at, letter) in quoted.char_indices() {
                        match (escaped, letter) {
                            (true, 'n') => value.push('\n'),
                            (true, 't') => value.push('\t'),
                            (true, letter) => value.push(letter),
                            (false, '\\') => {}
                            (false, '"') => {
                                end = at + 1;
                                break;
                            }
                            (false, letter) => value.push(letter),
                        }
                        escaped = !escaped && letter == '\\';
                    }
                    rest = &quoted[end..];
                    Value::Str(Cow::Owned(value))
                }
                None => {
                    let end = after.find(char::is_whitespace).unwrap_or(after.len());
                    rest = &after[end..];
                    match &after[..end] {
                        "" => Value::Null,
                        value => text(value.to_string()),
                    }
                }
            },
        };
        if !key.is_empty() {
            fields.push((key, value));
        }
        rest = rest.trim_start();
    }
    fields
}

/// Pushes a row for every line of every input of `source` that is not empty.
pub fn read_logfmt(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    stage.start(&Layout::in_records())?;
    for input in &source.inputs {
        cursor.enter(input);
        for line in BufReader::new(source.open(input, false)?).lines() {
            let line = line.with_context(|| format!("cannot read {input}"))?;
            if line.trim().is_empty() {
                continue;
            }
            cursor.advance();
            stage.push(&Value::Object(Cow::Owned(logfmt(&line))))?;
            if stage.done() {
                return stage.finish();
            }
        }
    }
    stage.finish()
}

/// Writes each row pushed into it as a line of logfmt. A null is a key with nothing
/// after its `=`. A value is quoted if it is empty or holds a space, `=` or `"`. A list or an object is written as its JSON.
pub struct LogfmtSink {
    writer: BufWriter<Box<dyn Write>>,
    names: Option<Vec<String>>,
}

impl LogfmtSink {
    pub fn new(writer: Box<dyn Write>) -> Self {
        LogfmtSink {
            writer: BufWriter::new(writer),
            names: None,
        }
    }
}

impl Stage for LogfmtSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let fields = match row.value() {
            Value::Object(fields) => fields.into_owned(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(place, item)| ((place + 1).to_string(), item.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let mut line = String::new();
        for (key, value) in &fields {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(key);
            line.push('=');
            if *value == Value::Null {
                continue;
            }
            let value = value.text();
            match value.is_empty() || value.contains([' ', '=', '"', '\n', '\t']) {
                true => line.push_str(&quoted(&value)),
                false => line.push_str(&value),
            }
        }
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        if listen::live() {
            self.writer.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.writer.flush()?)
    }

    fn finish(&mut self) -> Result<()> {
        Ok(self.writer.flush()?)
    }
}

/// `value` in double quotes, with `\` before a quote or a backslash, and a line break
/// and a tab as `\n` and `\t`.
fn quoted(value: &str) -> String {
    let mut text = String::from("\"");
    for letter in value.chars() {
        match letter {
            '"' | '\\' => text.extend(['\\', letter]),
            '\n' => text.push_str("\\n"),
            '\t' => text.push_str("\\t"),
            letter => text.push(letter),
        }
    }
    text.push('"');
    text
}

/// A key and its value, with the lines of the file that hold them.
struct Entry {
    key: String,
    value: String,
    lines: Range<usize>,
}

/// The entries of `lines`, which are the lines of a file in `dialect`.
fn entries(lines: &[&str], dialect: Dialect) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let start = at;
        let line = lines[at].trim_start();
        at += 1;
        if line.is_empty() || line.starts_with('#') || (dialect == Dialect::Properties && line.starts_with('!')) {
            continue;
        }
        let (key, value) = match dialect {
            Dialect::Env => {
                let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
                let Some((key, value)) = line.split_once('=') else {
                    bail!("line {} is not NAME=value", start + 1);
                };
                let value = value.trim_start();
                let value = match value.chars().next() {
                    Some('\'') => match value[1..].split_once('\'') {
                        Some((value, _)) => value.to_string(),
                        None => bail!("line {} has a quote that is not closed", start + 1),
                    },
                    // A value in double quotes may run over several lines.
                    Some('"') => {
                        let mut rest = value[1..].to_string();
                        loop {
                            if let Some(value) = unquoted(&rest) {
                                break value;
                            }
                            if at == lines.len() {
                                bail!("line {} has a quote that is not closed", start + 1);
                            }
                            rest = format!("{rest}\n{}", lines[at]);
                            at += 1;
                        }
                    }
                    _ => match value.find(" #") {
                        Some(comment) => value[..comment].trim_end().to_string(),
                        None => value.trim_end().to_string(),
                    },
                };
                (key.trim_end().to_string(), value)
            }
            Dialect::Properties => {
                // A line that ends in an odd number of backslashes carries on in the next.
                let mut logical = line.to_string();
                while logical.chars().rev().take_while(|letter| *letter == '\\').count() % 2 == 1 && at < lines.len() {
                    logical.pop();
                    logical.push_str(lines[at].trim_start());
                    at += 1;
                }
                let (mut key, mut escaped, mut end) = (String::new(), false, logical.len());
                for (place, letter) in logical.char_indices() {
                    if !escaped && (letter == '=' || letter == ':' || letter.is_whitespace()) {
                        end = place;
                        break;
                    }
                    if escaped || letter != '\\' {
                        key.push(letter);
                    }
                    escaped = !escaped && letter == '\\';
                }
                let rest = logical[end..].trim_start();
                let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start();
                (key, unescaped(rest))
            }
        };
        entries.push(Entry {
            key,
            value,
            lines: start..at,
        });
    }
    Ok(entries)
}

/// The value of an env line after its opening double quote, with `\n`, `\t`, `\"` and
/// `\\` read as what they stand for. `None` if `rest` has no closing quote.
fn unquoted(rest: &str) -> Option<String> {
    let (mut value, mut escaped) = (String::new(), false);
    for letter in rest.chars() {
        match (escaped, letter) {
            (true, 'n') => value.push('\n'),
            (true, 't') => value.push('\t'),
            (true, '"' | '\\' | '$') => value.push(letter),
            (true, letter) => value.extend(['\\', letter]),
            (false, '"') => return Some(value),
            (false, '\\') => {}
            (false, letter) => value.push(letter),
        }
        escaped = !escaped && letter == '\\';
    }
    None
}

/// A properties value with its escapes read: `\n`, `\t`, `\r`, `\f`, `\uXXXX`, and any
/// other letter after a backslash as itself.
fn unescaped(text: &str) -> String {
    let mut value = String::new();
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        if letter != '\\' {
            value.push(letter);
            continue;
        }
        match letters.next() {
            Some('n') => value.push('\n'),
            Some('t') => value.push('\t'),
            Some('r') => value.push('\r'),
            Some('f') => value.push('\u{c}'),
            Some('u') => {
                let code: String = letters.by_ref().take(4).collect();
                match u32::from_str_radix(&code, 16).ok().and_then(char::from_u32) {
                    Some(letter) => value.push(letter),
                    None => value.push_str(&format!("\\u{code}")),
                }
            }
            Some(letter) => value.push(letter),
            None => {}
        }
    }
    value
}

/// The line that gives `key` the value `value` in `dialect`.
fn entry(key: &str, value: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Env => {
            let plain = !value.is_empty()
                && value
                    .chars()
                    .all(|letter| letter.is_alphanumeric() || "_./:@%+,-".contains(letter));
            match plain || value.is_empty() {
                true => format!("{key}={value}"),
                false => format!("{key}={}", quoted(value)),
            }
        }
        Dialect::Properties => {
            let escape = |text: &str, key: bool| {
                let mut escaped = String::new();
                for (place, letter) in text.chars().enumerate() {
                    match letter {
                        '\\' => escaped.push_str("\\\\"),
                        '\n' => escaped.push_str("\\n"),
                        '\t' => escaped.push_str("\\t"),
                        '\r' => escaped.push_str("\\r"),
                        ' ' | '=' | ':' | '#' | '!' if key => escaped.extend(['\\', letter]),
                        ' ' if place == 0 => escaped.push_str("\\ "),
                        letter => escaped.push(letter),
                    }
                }
                escaped
            };
            format!("{}={}", escape(key, true), escape(value, false))
        }
    }
}

/// The row that the flat keys and values `flat` make. For properties, a key with dots
/// is a path, unless a part of it already holds a value that is not an object: with
/// `a=1`, the key `a.b` stays the one key `a.b`.
fn row(flat: Vec<(String, String)>, dialect: Dialect) -> Value<'static> {
    fn put(fields: &mut Vec<Field>, key: &str, value: String) -> bool {
        let Some((first, rest)) = key.split_once('.') else {
            match fields.iter_mut().find(|(name, _)| name == key) {
                Some((_, Value::Object(_))) => return false,
                Some((_, held)) => *held = text(value),
                None => fields.push((key.to_string(), text(value))),
            }
            return true;
        };
        if first.is_empty() || rest.is_empty() {
            return false;
        }
        match fields.iter_mut().find(|(name, _)| name == first) {
            Some((_, Value::Object(inner))) => put(inner.to_mut(), rest, value),
            Some(_) => false,
            None => {
                let mut inner = Vec::new();
                let done = put(&mut inner, rest, value);
                if done {
                    fields.push((first.to_string(), Value::Object(Cow::Owned(inner))));
                }
                done
            }
        }
    }
    let mut fields: Vec<Field> = Vec::new();
    for (key, value) in flat {
        if dialect == Dialect::Env || !put(&mut fields, &key, value.clone()) {
            match fields.iter_mut().find(|(name, _)| *name == key) {
                Some((_, held)) => *held = text(value),
                None => fields.push((key, text(value))),
            }
        }
    }
    Value::Object(Cow::Owned(fields))
}

/// The keys and values that the lines of a file hold for the row `fields`. For
/// properties, an object gives a key for each of its fields, joined by dots, and a list
/// one for each item, by position from 0. Otherwise they are written as their JSON.
fn flat(fields: &[Field], dialect: Dialect, prefix: &str, into: &mut Vec<(String, String)>) {
    for (key, value) in fields {
        let key = format!("{prefix}{key}");
        match (dialect, value) {
            (Dialect::Properties, Value::Object(inner)) => flat(inner, dialect, &format!("{key}."), into),
            (Dialect::Properties, Value::Array(items)) => {
                let items: Vec<Field> = items
                    .iter()
                    .enumerate()
                    .map(|(place, item)| (place.to_string(), item.clone()))
                    .collect();
                flat(&items, dialect, &format!("{key}."), into)
            }
            (_, value @ (Value::Object(_) | Value::Array(_))) => into.push((key, json::text(value))),
            (_, value) => into.push((key, value.text().into_owned())),
        }
    }
}

/// Pushes one row for every input of `source`, which is a file in `dialect`.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage, dialect: Dialect) -> Result<()> {
    stage.start(&Layout::in_records())?;
    for input in &source.inputs {
        cursor.enter(input);
        let mut content = String::new();
        source
            .open(input, false)?
            .read_to_string(&mut content)
            .with_context(|| format!("cannot read {input}"))?;
        let lines: Vec<&str> = content.lines().collect();
        let entries = entries(&lines, dialect).with_context(|| format!("cannot read {input}"))?;
        cursor.advance();
        let flat = entries.into_iter().map(|entry| (entry.key, entry.value)).collect();
        stage.push(&row(flat, dialect))?;
        if stage.done() {
            break;
        }
    }
    stage.finish()
}

/// `content`, a file in `dialect`, edited to hold the keys and values `wanted`. `None`
/// if it does not parse.
fn edited(content: &str, wanted: &[(String, String)], dialect: Dialect) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    let entries = entries(&lines, dialect).ok()?;
    let mut kept: Vec<String> = Vec::new();
    let mut at = 0;
    for entry in &entries {
        kept.extend(lines[at..entry.lines.start].iter().map(|line| line.to_string()));
        at = entry.lines.end;
        // The last entry for a key is the one that gives it its value.
        let last = !entries
            .iter()
            .any(|other| other.key == entry.key && other.lines.start > entry.lines.start);
        match wanted.iter().find(|(key, _)| *key == entry.key) {
            Some((_, value)) if *value == entry.value || !last => {
                kept.extend(lines[entry.lines.clone()].iter().map(|line| line.to_string()))
            }
            Some((key, value)) => {
                let exported = dialect == Dialect::Env && lines[entry.lines.start].trim_start().starts_with("export ");
                kept.push(format!(
                    "{}{}",
                    if exported { "export " } else { "" },
                    self::entry(key, value, dialect)
                ));
            }
            None => {}
        }
    }
    kept.extend(lines[at..].iter().map(|line| line.to_string()));
    for (key, value) in wanted {
        if !entries.iter().any(|entry| entry.key == *key) {
            kept.push(entry(key, value, dialect));
        }
    }
    Some(kept.iter().map(|line| format!("{line}\n")).collect())
}

/// Writes the row pushed into it as a file in `dialect`. If `target` is set, it is the
/// file the row was read from, and its text is edited to hold the row; see `edited()`.
///
/// NOTE: a file holds one set of keys, so more than one row is an error.
pub struct KeyedSink {
    writer: BufWriter<Box<dyn Write>>,
    dialect: Dialect,
    target: Option<PathBuf>,
    names: Option<Vec<String>>,
    rows: Vec<Value<'static>>,
}

impl KeyedSink {
    pub fn new(writer: Box<dyn Write>, dialect: Dialect, target: Option<PathBuf>) -> Self {
        KeyedSink {
            writer: BufWriter::new(writer),
            dialect,
            target,
            names: None,
            rows: Vec::new(),
        }
    }
}

impl Stage for KeyedSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if !self.rows.is_empty() {
            bail!("a file of keys and values holds one row, and there is more than one row to write");
        }
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let mut value = row.value();
        if crate::format::sort_keys() {
            json::sort_keys(&mut value);
        }
        self.rows.push(value);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let Some(row) = self.rows.pop() else {
            return Ok(self.writer.flush()?);
        };
        let Value::Object(fields) = &row else {
            bail!("a file of keys and values holds named values, and the row to write has no names");
        };
        let mut wanted = Vec::new();
        flat(fields, self.dialect, "", &mut wanted);
        let content = match &self.target {
            Some(target) => {
                Some(std::fs::read_to_string(target).with_context(|| format!("cannot read {}", target.display()))?)
            }
            None => None,
        };
        let written = match content.and_then(|content| edited(&content, &wanted, self.dialect)) {
            Some(edited) => edited,
            None => wanted
                .iter()
                .map(|(key, value)| format!("{}\n", entry(key, value, self.dialect)))
                .collect(),
        };
        self.writer.write_all(written.as_bytes())?;
        Ok(self.writer.flush()?)
    }
}

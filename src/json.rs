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
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeStruct, Serializer};
use serde::Deserialize;

use crate::chunks;
use crate::format::{self, Cursor, Hop, Source};
use crate::listen;
use crate::record::{Layout, Record};
use crate::scalar::Scalar;
use crate::stage::{Compiled, Stage, Writing, Written};
use crate::value::Value;

/// Pushes every row of every input of `source` into `stage`. Only one document is held
/// in memory at a time.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let path = source.hops()?;
    let threads = source.threads();
    stage.start(&Layout::in_records())?;
    for input in &source.inputs {
        cursor.enter(input);
        let reader = source.open(input, false)?;
        let one = |reader: Box<dyn Read>, lines: usize, stage: &mut dyn Stage| {
            let mut emit = Emit {
                stage,
                cursor,
                key: source.key(),
                failure: None,
                found: false,
                done: false,
            };
            documents(reader, lines, &path, &mut emit, source, input)
        };
        let done = match threads {
            threads if threads > 1 && path.is_empty() => {
                let format = lines::Ndjson::new(stage);
                chunks::read(&format, Vec::new(), reader, threads, cursor, stage, one)?
            }
            _ => one(reader, 0, stage)?,
        };
        if done {
            break;
        }
    }
    stage.finish()
}

/// Pushes the rows of the documents of `reader`, the input `input` after its first
/// `lines` lines, and gives whether the stages are done.
fn documents(
    reader: Box<dyn Read>,
    lines: usize,
    path: &[Hop],
    emit: &mut Emit<'_>,
    source: &Source,
    input: &crate::io::Input,
) -> Result<bool> {
    let mut documents = Documents::new(reader);
    documents.line += lines;
    let mut fields = Vec::new();
    let mut count = 0;
    loop {
        // A document that is an object is a row, which is read from its text as its
        // fields are used, when it is valid JSON. It is found and checked in one scan
        // from where it starts.
        let Some(start) = documents.blank().with_context(|| format!("cannot read {input}"))? else {
            break;
        };
        if path.is_empty() && documents.buffer[start] == b'{' {
            match Indexed::scan(&documents.buffer[start..], &mut fields) {
                Scanned::Row(end) => {
                    let row = Indexed::of(&documents.buffer[start..start + end], &fields);
                    if let Some(row) = row {
                        count += 1;
                        emit.cursor.advance();
                        emit.stage.push(&row)?;
                        if emit.stage.done() {
                            return Ok(true);
                        }
                        documents.consumed(start + end);
                        continue;
                    }
                }
                Scanned::Short if !documents.ended && documents.buffer.len() - start <= WHOLE => {
                    documents.fill().with_context(|| format!("cannot read {input}"))?;
                    continue;
                }
                Scanned::Short | Scanned::Other => {}
            }
        }
        let Some(next) = documents.next().with_context(|| format!("cannot read {input}"))? else {
            break;
        };
        let (start, end) = match next {
            Next::Document(start, end) => (start, end),
            Next::Rest(rest) => {
                count += stream(rest, path, emit, input)?;
                break;
            }
        };
        let mut parsed = serde_json::Deserializer::from_slice(&documents.buffer[start..end]);
        let rows = Rows { path, emit: &mut *emit };
        match rows.deserialize(&mut parsed).and_then(|()| parsed.end()) {
            Ok(()) => count += 1,
            Err(error) => match emit.failure.take() {
                Some(failure) => return Err(failure),
                None if emit.done => return Ok(true),
                None => bail!("cannot read {input}: {}", documents.located(&error)),
            },
        }
        if emit.done {
            return Ok(true);
        }
        documents.consumed(end);
    }
    // A path that no document has is taken for a mistake. One that only some have is
    // not, as the documents of an input need not be alike.
    if !path.is_empty() && count > 0 && !emit.found {
        bail!(
            "cannot read {input}: no document has anything at the \"rows\" path \"{}\"",
            source.rows.as_deref().unwrap_or_default()
        );
    }
    Ok(false)
}

/// NDJSON as `chunks` reads it on several threads.
///
/// Glossary:
///   names    the fields that the stages' tally or tests read, which a batch gives as
///            columns in that order
///
/// A chunk is cut where a line ends, and each line that is not blank must be one object
/// that `Indexed::scan()` takes whole.
///
/// NOTE: a chunk with any other line, such as part of a document written over several
/// lines, is `Outcome::Again`, and the input is read by `documents()` from there. A
/// chunk with a row that lacks one of the names is `Outcome::All`, as Lua may read a
/// global of that name.
mod lines {
    use anyhow::Result;

    use super::{Field, Indexed, Scanned};
    use crate::chunks::{self, Outcome};
    use crate::native;
    use crate::partial::{self, Partial};
    use crate::record::{Layout, Record};
    use crate::stage::{Batch, Compiled, Slice, Stage};
    use crate::value::Value;

    pub struct Ndjson {
        partial: Option<Partial>,
        tests: Vec<native::Expr>,
        compiled: Option<Compiled>,
        names: Vec<String>,
    }

    impl Ndjson {
        pub fn new(stage: &dyn Stage) -> Ndjson {
            let partial = stage.partial().filter(|partial| partial.by_name);
            let compiled = stage.compiled();
            let tests = match &compiled {
                Some(compiled) => compiled.tests.clone(),
                None => stage.tests(),
            };
            let names = match &partial {
                Some(partial) => partial.names.clone(),
                None => {
                    let mut names = Vec::new();
                    for name in tests.iter().flat_map(native::columns) {
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                    names
                }
            };
            Ndjson {
                partial,
                tests,
                compiled,
                names,
            }
        }
    }

    /// The rows of a chunk.
    #[derive(Default)]
    pub struct Lines {
        text: String,
        fields: Vec<Field>,
        /// Where each row's text starts and ends in `text`, and where its fields start
        /// in `fields`.
        rows: Vec<(u32, u32, u32)>,
        lines: usize,
    }

    impl Lines {
        /// The rows of `bytes`, if each line that is not blank is one object.
        fn of(bytes: &[u8]) -> Option<Lines> {
            let text = std::str::from_utf8(bytes).ok()?;
            u32::try_from(bytes.len()).ok()?;
            let mut lines = Lines::default();
            let mut scratch = Vec::new();
            let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r');
            let mut at = 0;
            while at < bytes.len() {
                let end = memchr::memchr(b'\n', &bytes[at..]).map_or(bytes.len(), |end| at + end);
                let line = &bytes[at..end];
                let next = end + 1;
                lines.lines += usize::from(end < bytes.len());
                let Some(start) = line.iter().position(|byte| !blank(byte)) else {
                    at = next;
                    continue;
                };
                let start = at + start;
                let Scanned::Row(length) = Indexed::scan(&bytes[start..end], &mut scratch) else {
                    return None;
                };
                if bytes[start..end][0] != b'{' || !bytes[start + length..end].iter().all(blank) {
                    return None;
                }
                lines
                    .rows
                    .push((start as u32, (start + length) as u32, lines.fields.len() as u32));
                lines.fields.extend_from_slice(&scratch);
                at = next;
            }
            lines.text = text.to_string();
            Some(lines)
        }

        fn len(&self) -> usize {
            self.rows.len()
        }

        fn row(&self, row: usize) -> Indexed<'_> {
            let (start, end, first) = self.rows[row];
            let last = self.rows.get(row + 1).map_or(self.fields.len(), |next| next.2 as usize);
            Indexed {
                text: &self.text[start as usize..end as usize],
                fields: &self.fields[first as usize..last],
            }
        }
    }

    impl chunks::Rows for Lines {
        fn len(&self) -> usize {
            Lines::len(self)
        }

        fn push(&self, row: usize, passed: usize, stage: &mut dyn Stage) -> Result<()> {
            stage.push_passed(&self.row(row), passed)
        }

        fn lines(&self) -> usize {
            self.lines
        }

        /// Keeps `rows`, which `len()` counts.
        fn release(&mut self) {
            self.text = String::new();
            self.fields = Vec::new();
        }
    }

    /// The rows of a chunk as a batch, whose column at a position is the field of each
    /// row called by the name at that position of `names`.
    struct Chunk<'a> {
        lines: &'a Lines,
        names: &'a [String],
    }

    impl Chunk<'_> {
        /// Whether every row has a field of every name.
        fn whole(&self) -> bool {
            (0..self.lines.len()).all(|row| {
                let row = self.lines.row(row);
                self.names.iter().all(|name| row.position(name).is_some())
            })
        }
    }

    impl Batch for Chunk<'_> {
        fn rows(&self) -> usize {
            self.lines.len()
        }

        fn column(&self, position: usize) -> Result<Slice<'_>> {
            Ok(chunks::column(self.lines.len(), move |row| self.value(position, row)))
        }

        fn value(&self, position: usize, row: usize) -> Value<'_> {
            let row = self.lines.row(row);
            match self.names.get(position).and_then(|name| row.position(name)) {
                Some(field) => row.value(field),
                None => Value::Null,
            }
        }

        fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
            stage.push(&self.lines.row(row))
        }

        fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
            f(&self.lines.row(row))
        }
    }

    impl chunks::Format for Ndjson {
        type Rows = Lines;

        fn ends(&self, bytes: &[u8]) -> Option<usize> {
            memchr::memrchr(b'\n', bytes).map(|end| end + 1)
        }

        fn parse(&self, bytes: &[u8]) -> (Lines, Outcome) {
            let Some(lines) = Lines::of(bytes) else {
                return (Lines::default(), Outcome::Again);
            };
            let chunk = Chunk {
                lines: &lines,
                names: &self.names,
            };
            let asked = self.partial.is_some() || self.compiled.is_some() || !self.tests.is_empty();
            if !asked || !chunk.whole() {
                return (lines, Outcome::All);
            }
            let tally = self
                .partial
                .as_ref()
                .and_then(|partial| partial::tally(partial, &chunk));
            let tests = Layout::named(self.names.clone());
            let outcome = match (tally, &self.compiled) {
                (Some(tally), _) => Outcome::Tally(tally),
                (None, Some(compiled)) => chunks::written(&chunk, compiled, &tests, &Layout::in_records()),
                (None, None) => chunks::chosen(&chunk, &self.tests, &tests),
            };
            (lines, outcome)
        }
    }
}

/// The size of a read into `Documents::buffer`.
const READ: usize = 1 << 20;

/// How large a document `Documents` holds whole. One that is larger, such as a top-level
/// array of many rows, is read by `stream()` from where it starts.
const WHOLE: usize = 64 << 20;

/// The documents of an input, found in a buffer so that `serde_json` parses each from a
/// slice.
struct Documents {
    reader: Box<dyn Read>,
    buffer: Vec<u8>,
    /// Where the next document, or the whitespace before it, starts in `buffer`.
    start: usize,
    ended: bool,
    /// The line and column at `start`, counted from 1, for error messages.
    line: usize,
    column: usize,
}

/// What `Documents::next()` found.
enum Next {
    /// A whole document, as its start and end in `Documents::buffer`.
    Document(usize, usize),
    /// A document larger than `WHOLE`, and the rest of the input, from its start.
    Rest(Box<dyn Read>),
}

impl Documents {
    fn new(reader: Box<dyn Read>) -> Self {
        Documents {
            reader,
            buffer: Vec::new(),
            start: 0,
            ended: false,
            line: 1,
            column: 1,
        }
    }

    /// The next document, if there is one. A document that the input ends in the middle
    /// of is given as it is, for `serde_json` to report.
    fn next(&mut self) -> std::io::Result<Option<Next>> {
        loop {
            let blank = self.buffer[self.start..]
                .iter()
                .position(|byte| !byte.is_ascii_whitespace())
                .unwrap_or(self.buffer.len() - self.start);
            self.moved(self.start + blank);
            if self.start == self.buffer.len() {
                if self.ended {
                    return Ok(None);
                }
                self.fill()?;
                continue;
            }
            match document_end(&self.buffer[self.start..], self.ended) {
                Some(end) => return Ok(Some(Next::Document(self.start, self.start + end))),
                None if self.ended => return Ok(Some(Next::Document(self.start, self.buffer.len()))),
                None if self.buffer.len() - self.start > WHOLE => {
                    let held = std::io::Cursor::new(self.buffer.split_off(self.start));
                    let reader = std::mem::replace(&mut self.reader, Box::new(std::io::empty()));
                    return Ok(Some(Next::Rest(Box::new(held.chain(reader)))));
                }
                None => self.fill()?,
            }
        }
    }

    /// Where the next document starts in `buffer`, past any whitespace, reading more of the
    /// input until one does. `None` at the end of the input.
    fn blank(&mut self) -> std::io::Result<Option<usize>> {
        loop {
            let blank = self.buffer[self.start..]
                .iter()
                .position(|byte| !byte.is_ascii_whitespace())
                .unwrap_or(self.buffer.len() - self.start);
            self.moved(self.start + blank);
            if self.start < self.buffer.len() {
                return Ok(Some(self.start));
            }
            if self.ended {
                return Ok(None);
            }
            self.fill()?;
        }
    }

    /// Notes that the document that ends at `end` has been read.
    fn consumed(&mut self, end: usize) {
        self.moved(end);
    }

    /// Moves `start` to `to`, counting the lines and columns passed.
    fn moved(&mut self, to: usize) {
        let passed = &self.buffer[self.start..to];
        match memchr::memrchr(b'\n', passed) {
            Some(last) => {
                self.line += memchr::memchr_iter(b'\n', passed).count();
                self.column = passed.len() - last;
            }
            None => self.column += passed.len(),
        }
        self.start = to;
    }

    /// Reads more of the input, keeping what is not yet read.
    fn fill(&mut self) -> std::io::Result<()> {
        self.buffer.drain(..self.start);
        self.start = 0;
        let count = (&mut self.reader).take(READ as u64).read_to_end(&mut self.buffer)?;
        self.ended = count == 0;
        Ok(())
    }

    /// `error`, which `serde_json` gave for the document at `start`, with its line and
    /// column counted from the start of the input.
    fn located(&self, error: &serde_json::Error) -> String {
        let message = error.to_string();
        let message = message.split(" at line ").next().unwrap_or(&message);
        let column = match error.line() {
            1 => self.column + error.column() - 1,
            _ => error.column(),
        };
        format!("{message} at line {} column {column}", self.line + error.line() - 1)
    }
}

/// The length of the document at the start of `bytes`, which starts with something
/// other than whitespace, or `None` if `bytes` ends before it does. A plain value such
/// as `3` ends at whitespace, or at the end of the input if it has `ended`.
fn document_end(bytes: &[u8], ended: bool) -> Option<usize> {
    /// The place after the quote that ends the string whose text starts at `at`.
    fn string_end(bytes: &[u8], mut at: usize) -> Option<usize> {
        loop {
            at += memchr::memchr2(b'"', b'\\', bytes.get(at..)?)?;
            match bytes[at] {
                b'\\' => at += 2,
                _ => return Some(at + 1),
            }
        }
    }
    match bytes[0] {
        b'{' | b'[' => {}
        b'"' => return string_end(bytes, 1),
        _ => {
            let end = bytes
                .iter()
                .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'{' | b'[' | b'"' | b']' | b'}' | b','));
            return end.map(|end| end.max(1)).or(ended.then_some(bytes.len()));
        }
    }
    let (mut depth, mut at) = (0usize, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'"' => at = string_end(bytes, at + 1)?,
            b'{' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                at += 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// What `Indexed::scan()` found.
enum Scanned {
    /// A whole object, as where it ends.
    Row(usize),
    /// The start of an object that the bytes end in the middle of.
    Short,
    /// Anything else, which `serde_json` reads.
    Other,
}

/// Where one field of an `Indexed` row is in its text.
#[derive(Clone, Copy)]
struct Field {
    /// The text of the name, between its quotes.
    name: (u32, u32),
    /// The text of the value, with the quotes of a string.
    value: (u32, u32),
    /// Whether the value has an escape, and so must be unescaped to read.
    escaped: bool,
}

/// A document that is an object, as a row read from its text: a field's value is
/// parsed when it is used, as `Parsed` would have parsed it, and a nested object or
/// array is parsed by `serde_json` then.
struct Indexed<'a> {
    text: &'a str,
    fields: &'a [Field],
}

impl<'a> Indexed<'a> {
    /// Finds the fields of the object that `bytes` starts with, and where it ends. It
    /// is `Scanned::Other` for an object that is not valid JSON, or that has an escape in
    /// a name, which `Record::name()` could not lend unescaped. `fields` is kept between
    /// rows so that it is allocated once.
    fn scan(bytes: &[u8], fields: &mut Vec<Field>) -> Scanned {
        fields.clear();
        let mut scan = Scan { bytes, at: 1 };
        let found = (|| {
            scan.blank();
            if scan.peek()? == b'}' {
                scan.at += 1;
                return Some(());
            }
            loop {
                scan.blank();
                let (name, false) = scan.string()? else {
                    return None;
                };
                scan.blank();
                scan.expect(b':')?;
                scan.blank();
                let start = scan.at;
                let escaped = scan.value(0)?;
                fields.push(Field {
                    name,
                    value: (start as u32, scan.at as u32),
                    escaped,
                });
                scan.blank();
                match scan.next()? {
                    b',' => continue,
                    b'}' => return Some(()),
                    _ => return None,
                }
            }
        })();
        match found {
            Some(()) if scan.at <= u32::MAX as usize => Scanned::Row(scan.at),
            None if scan.at >= bytes.len() => Scanned::Short,
            _ => Scanned::Other,
        }
    }

    /// The row of `bytes`, a whole object whose fields `scan()` found.
    fn of(bytes: &'a [u8], fields: &'a [Field]) -> Option<Indexed<'a>> {
        Some(Indexed {
            text: std::str::from_utf8(bytes).ok()?,
            fields,
        })
    }

    fn slice(&self, (start, end): (u32, u32)) -> &'a str {
        &self.text[start as usize..end as usize]
    }

    /// The position of the first field called `name`.
    fn position(&self, name: &str) -> Option<usize> {
        self.fields.iter().position(|field| self.slice(field.name) == name)
    }

    fn value(&self, position: usize) -> Value<'a> {
        let Some(field) = self.fields.get(position) else {
            return Value::Null;
        };
        let text = self.slice(field.value);
        match text.as_bytes()[0] {
            b'"' => {
                let inner = &text[1..text.len() - 1];
                match field.escaped && inner.contains('\\') {
                    true => Value::Str(Cow::Owned(serde_json::from_str::<String>(text).unwrap_or_default())),
                    false => Value::Str(Cow::Borrowed(inner)),
                }
            }
            b't' => Value::Bool(true),
            b'f' => Value::Bool(false),
            b'n' => Value::Null,
            b'{' | b'[' => serde_json::from_str::<Value>(text).expect("the scan took it as JSON"),
            _ => crate::value::number(text).unwrap_or_else(|| text.parse().map_or(Value::Null, Value::Float)),
        }
    }
}

impl Record for Indexed<'_> {
    fn len(&self) -> usize {
        self.fields.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.value(position)
    }

    fn named(&self) -> bool {
        true
    }

    fn name(&self, position: usize) -> Option<&str> {
        Some(self.slice(self.fields.get(position)?.name))
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        Some(self.value(self.position(name)?))
    }
}

/// A scan over the bytes of a document that checks that they are JSON, as RFC 8259 has
/// it, without making values.
struct Scan<'a> {
    bytes: &'a [u8],
    at: usize,
}

/// How many bytes at the start of `bytes` are plain text of a string: neither a quote,
/// a backslash nor a control character. Eight bytes are tested at once, as a word of
/// whose bytes the high bit marks those that are not plain.
fn plain(bytes: &[u8]) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    // The high bit of each byte that is zero, and maybe of bytes after the first such.
    let zero = |word: u64| word.wrapping_sub(ONES) & !word & HIGH;
    let mut at = 0;
    while let Some(eight) = bytes.get(at..at + 8) {
        let word = u64::from_le_bytes(eight.try_into().expect("eight bytes"));
        let control = word.wrapping_sub(ONES * 0x20) & !word & HIGH;
        let marked = zero(word ^ (ONES * u64::from(b'"'))) | zero(word ^ (ONES * u64::from(b'\\'))) | control;
        if marked != 0 {
            return at + marked.trailing_zeros() as usize / 8;
        }
        at += 8;
    }
    at
}

/// How deep `Scan::value()` follows nested arrays and objects. It is below the limit of
/// `serde_json`, which parses a nested value when it is used, so that whatever the scan
/// takes `serde_json` takes too. A deeper document is left to `serde_json` whole.
const DEPTH: usize = 100;

impl Scan<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        (self.next()? == byte).then_some(())
    }

    fn blank(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    /// A string, as the place of its text between the quotes, and whether it has an
    /// escape.
    fn string(&mut self) -> Option<((u32, u32), bool)> {
        self.expect(b'"')?;
        let start = self.at;
        let mut escaped = false;
        loop {
            self.at += plain(&self.bytes[self.at..]);
            match self.next()? {
                b'"' => break,
                byte if byte < 0x20 => return None,
                b'\\' => {
                    escaped = true;
                    match self.next()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let digits = self.bytes.get(self.at..self.at + 4)?;
                            if !digits.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.at += 4;
                        }
                        _ => return None,
                    }
                }
                _ => {}
            }
        }
        Some(((start as u32, (self.at - 1) as u32), escaped))
    }

    /// Any value, and whether it holds an escape.
    fn value(&mut self, depth: usize) -> Option<bool> {
        match self.peek()? {
            b'"' => Some(self.string()?.1),
            b'{' | b'[' if depth >= DEPTH => None,
            b'{' => {
                self.at += 1;
                self.blank();
                if self.peek() == Some(b'}') {
                    self.at += 1;
                    return Some(false);
                }
                let mut escaped = false;
                loop {
                    self.blank();
                    escaped |= self.string()?.1;
                    self.blank();
                    self.expect(b':')?;
                    self.blank();
                    escaped |= self.value(depth + 1)?;
                    self.blank();
                    match self.next()? {
                        b',' => {}
                        b'}' => return Some(escaped),
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.at += 1;
                self.blank();
                if self.peek() == Some(b']') {
                    self.at += 1;
                    return Some(false);
                }
                let mut escaped = false;
                loop {
                    self.blank();
                    escaped |= self.value(depth + 1)?;
                    self.blank();
                    match self.next()? {
                        b',' => {}
                        b']' => return Some(escaped),
                        _ => return None,
                    }
                }
            }
            b't' => self.word(b"true"),
            b'f' => self.word(b"false"),
            b'n' => self.word(b"null"),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &[u8]) -> Option<bool> {
        let found = self.bytes.get(self.at..self.at + word.len())? == word;
        self.at += word.len();
        found.then_some(false)
    }

    /// A number: `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`.
    fn number(&mut self) -> Option<bool> {
        let digits = |scan: &mut Scan<'_>| {
            let start = scan.at;
            while scan.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                scan.at += 1;
            }
            scan.at > start
        };
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek()? {
            b'0' => self.at += 1,
            b'1'..=b'9' => {
                digits(self);
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !digits(self) {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !digits(self) {
                return None;
            }
        }
        Some(false)
    }
}

/// Reads the rest of an input from `reader`, as `serde_json` streams it, for a document
/// too large to hold whole. Returns how many documents it read.
fn stream(reader: Box<dyn Read>, path: &[Hop], emit: &mut Emit<'_>, input: &crate::io::Input) -> Result<usize> {
    let unread = Rc::new(Cell::new(true));
    let reader = Marked {
        reader: BufReader::new(reader),
        unread: unread.clone(),
    };
    let mut documents = serde_json::Deserializer::from_reader(reader);
    let mut count = 0;
    loop {
        unread.set(true);
        let rows = Rows { path, emit: &mut *emit };
        match rows.deserialize(&mut documents) {
            Ok(()) => count += 1,
            Err(error) => match emit.failure.take() {
                Some(failure) => return Err(failure),
                None if emit.done => return Ok(count),
                None if error.is_eof() && unread.get() => return Ok(count),
                None => return Err(error).with_context(|| format!("cannot read {input}")),
            },
        }
    }
}

/// Sets `unread` to false once anything but whitespace has been read, which is how
/// `stream()` tells the end of the input from a document that is cut short.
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
                number.serialize_field(DIGITS, &value.to_string())?;
                number.end()
            }
            // NOTE: `serde_saphyr` writes a float as its shortest text, which drops the
            // zeros that end a decimal's fraction, so it is given the digits behind a
            // mark that `yaml::to_string()` takes out.
            Value::Scalar(Scalar::Decimal(value)) if std::any::type_name::<S>().contains("serde_saphyr") => {
                serializer.serialize_str(&format!("{}{value}", crate::yaml::DECIMAL))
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

/// Writes each row pushed into it as one line of JSON, or as an element of one array;
/// see `into_array()`.
pub struct JsonSink {
    writer: BufWriter<Box<dyn Write>>,
    /// The key of each column, when the stream's layout names any.
    names: Option<Vec<String>>,
    /// Whether a row is indented over several lines.
    pretty: bool,
    /// Whether values are coloured for a terminal; see `paint()`.
    colour: bool,
    /// How many rows are written, when they are written as one array.
    array: Option<usize>,
}

impl JsonSink {
    pub fn new(writer: Box<dyn Write>, pretty: bool, colour: bool) -> Self {
        JsonSink {
            writer: BufWriter::new(writer),
            names: None,
            pretty,
            colour,
            array: None,
        }
    }

    /// The sink, writing its rows as one array.
    pub fn into_array(self) -> Self {
        JsonSink { array: Some(0), ..self }
    }
}

impl Stage for JsonSink {
    /// Rows are objects if any column has a name, and an unnamed column is then given
    /// its 1-based position as its key. This matches the header row of `TableSink`.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        if self.array.is_some() {
            self.writer.write_all(b"[")?;
        }
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        if let Some(written) = &mut self.array {
            if *written > 0 {
                self.writer.write_all(b",\n")?;
            }
            *written += 1;
        }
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
        if self.array.is_none() {
            self.writer.write_all(b"\n")?;
        }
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
        if self.array.is_some() {
            self.writer.write_all(b"]\n")?;
        }
        self.writer.flush()?;
        Ok(())
    }

    fn compiled(&self) -> Option<Compiled> {
        if self.colour || self.pretty || self.array.is_some() || format::sort_keys() {
            return None;
        }
        Some(Compiled {
            tests: Vec::new(),
            columns: None,
            keys: None,
            writing: Writing::Json(self.names.clone()),
        })
    }

    fn write(&mut self, written: Written) -> Result<()> {
        self.writer.write_all(&written.bytes)?;
        if listen::live() {
            self.writer.flush()?;
        }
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

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn plain_text_ends_where_a_byte_by_byte_scan_ends() {
        let ends = |byte: &u8| matches!(byte, b'"' | b'\\') || *byte < 0x20;
        let mut bytes: Vec<u8> = "caf\u{e9} na\u{ef}ve text of a string ".bytes().collect();
        bytes.extend([0x7f, 0x80, 0xff, b'!', b'#', b'[', b']']);
        for special in [b'"', b'\\', 0x00, 0x1f, b'\n'] {
            for at in 0..bytes.len() {
                let mut text = bytes.clone();
                text[at] = special;
                // A later special byte must not hide an earlier one.
                text.push(b'"');
                for start in 0..text.len() {
                    let expected = text[start..].iter().position(ends).unwrap();
                    let found = plain(&text[start..]);
                    // Fewer than eight bytes left are left to the caller.
                    assert!(found == expected || (found < expected && text.len() - start - found < 8));
                }
            }
        }
    }
}

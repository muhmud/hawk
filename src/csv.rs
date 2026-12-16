use std::borrow::Cow;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use csv::StringRecord;

use crate::chunks;
use crate::format::{Cursor, Ragged, Source};
use crate::io::Input;
use crate::record::{Layout, Record};
use crate::stage::{Stage, Writing};
use crate::table::{Cells, TableSink};
use crate::value::Value;

/// Pushes every row of every input of `source` into `stage`. The inputs have a header
/// row unless `source.header` says otherwise, and it must be the same in all of them.
/// `delimiter` is what divides fields: a comma, or a tab for TSV.
///
/// With more than one thread, an input is cut into chunks that threads parse at once;
/// see `parallel`.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage, delimiter: u8) -> Result<()> {
    let mut first_header: Option<StringRecord> = None;
    let has_header = source.header.unwrap_or(true);
    let threads = source.threads();
    for (index, input) in source.inputs.iter().enumerate() {
        let mut reader = source.open(input, has_header)?;
        cursor.enter(input);
        // The input is read from the start of its first row, after the header row.
        let mut held = Vec::new();
        let start =
            parallel::first_row(&mut reader, &mut held, has_header).with_context(|| format!("cannot read {input}"))?;
        let mut header = StringRecord::new();
        if has_header {
            csv::ReaderBuilder::new()
                .has_headers(false)
                .delimiter(delimiter)
                .flexible(true)
                .from_reader(&held[..start])
                .read_record(&mut header)
                .with_context(|| format!("cannot read {input}"))?;
            match &first_header {
                Some(first) if *first != header => {
                    bail!("{input} has a different header row from {}", source.inputs[0])
                }
                Some(_) => {}
                None => first_header = Some(header.clone()),
            }
        }
        let layout = match &source.columns {
            Some(columns) => Layout::named(columns),
            None if has_header => Layout::named(&header),
            None => Layout::unknown(),
        };
        if index == 0 {
            stage.start(&layout)?;
        }
        let ragged = source.ragged.unwrap_or(Ragged::Warn);
        let shape = Shape {
            columns: match (&source.columns, ragged) {
                (_, Ragged::Ignore) => None,
                (Some(columns), _) => Some(columns.len()),
                (None, _) => has_header.then(|| header.len()),
            },
            ragged,
            seen: Arc::new(AtomicUsize::new(0)),
        };
        let header_lines = memchr::memchr_iter(b'\n', &held[..start]).count();
        held.drain(..start);
        let quotes = Rc::new(RefCell::new(Quotes::new(delimiter)));
        quotes.borrow_mut().read(&held);
        let reader: Box<dyn Read> = Box::new(Followed {
            reader,
            quotes: quotes.clone(),
        });
        let done = match threads {
            1 => rows(
                std::io::Cursor::new(held).chain(reader),
                delimiter,
                &shape,
                input,
                cursor,
                stage,
            )?,
            threads => {
                let format = parallel::Csv {
                    delimiter,
                    layout: layout.clone(),
                    shape: shape.clone(),
                    partial: stage.partial(),
                    tests: stage.tests(),
                    compiled: stage.compiled(),
                };
                let again = |rest, _, stage: &mut dyn Stage| rows(rest, delimiter, &shape, input, cursor, stage);
                chunks::read(&format, held, reader, threads, cursor, stage, again)?
            }
        };
        shape.warn(input, done);
        if done {
            break;
        }
        let open = quotes.borrow().open();
        if let Some(line) = open {
            bail!(
                "{input}: the quoted field that opens on line {} is never closed, so it would take in the rest of the input",
                header_lines + line
            );
        }
    }
    stage.finish()
}

/// Where a CSV input is in its quoting, as `csv_core` reads it; see `Quotes`.
#[derive(Clone, Copy, PartialEq)]
enum Quoting {
    /// Not in a quoted field. A quote here opens one if it starts a field, and is text
    /// otherwise, as in `ab"c`.
    Outside,
    Quoted,
    /// After a quote in a quoted field, which closes it unless another quote follows.
    Closing,
}

/// Follows the quoting of a CSV input as it is read, to tell whether it ends inside a
/// quoted field. `csv_core` ends such a field at the end of the input, so one stray quote
/// would make the rest of the input a single field.
struct Quotes {
    delimiter: u8,
    quoting: Quoting,
    /// The byte before those `read()` is given next, a line break at the start.
    last: u8,
    /// The line breaks read so far.
    lines: usize,
    /// The line the last quoted field opened on, counted from 1.
    opened: usize,
}

impl Quotes {
    fn new(delimiter: u8) -> Quotes {
        Quotes {
            delimiter,
            quoting: Quoting::Outside,
            last: b'\n',
            lines: 0,
            opened: 0,
        }
    }

    fn read(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while at < bytes.len() {
            if self.quoting == Quoting::Closing {
                self.quoting = match bytes[at] {
                    b'"' => Quoting::Quoted,
                    _ => Quoting::Outside,
                };
                at += usize::from(self.quoting == Quoting::Quoted);
                continue;
            }
            let Some(found) = memchr::memchr(b'"', &bytes[at..]) else {
                self.lines += memchr::memchr_iter(b'\n', &bytes[at..]).count();
                break;
            };
            let quote = at + found;
            self.lines += memchr::memchr_iter(b'\n', &bytes[at..quote]).count();
            if self.quoting == Quoting::Quoted {
                self.quoting = Quoting::Closing;
            } else {
                let before = if quote == 0 { self.last } else { bytes[quote - 1] };
                if matches!(before, b'\n' | b'\r') || before == self.delimiter {
                    self.quoting = Quoting::Quoted;
                    self.opened = self.lines + 1;
                }
            }
            at = quote + 1;
        }
        if let Some(last) = bytes.last() {
            self.last = *last;
        }
    }

    /// The line of the quoted field the input ends in, if it ends in one.
    fn open(&self) -> Option<usize> {
        (self.quoting == Quoting::Quoted).then_some(self.opened)
    }
}

/// A reader that tells `quotes` what it reads.
struct Followed {
    reader: Box<dyn Read>,
    quotes: Rc<RefCell<Quotes>>,
}

impl Read for Followed {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buffer)?;
        self.quotes.borrow_mut().read(&buffer[..read]);
        Ok(read)
    }
}

/// How many fields a row of an input should have, and what is done with one that has
/// more or fewer; see `Ragged`.
#[derive(Clone)]
pub struct Shape {
    /// The number of columns, or `None` when any number of fields is taken.
    columns: Option<usize>,
    ragged: Ragged,
    /// The rows taken so far with more or fewer fields, for `Ragged::Warn`.
    seen: Arc<AtomicUsize>,
}

impl Shape {
    /// Whether a row of `fields` fields has more or fewer than the columns.
    fn ragged(&self, fields: usize) -> bool {
        self.columns.is_some_and(|columns| columns != fields)
    }

    /// Checks a row of `fields` fields, the current row of `cursor`.
    fn check(&self, fields: usize, input: &Input, cursor: &Cursor) -> Result<()> {
        if !self.ragged(fields) {
            return Ok(());
        }
        if self.ragged == Ragged::Error {
            bail!(
                "{input}: row {} has {fields} fields, and there are {} columns; give --ragged warn or ignore to read it",
                cursor.input_row(),
                self.columns.unwrap_or_default()
            );
        }
        self.seen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Says on standard error how many rows of `input` had more or fewer fields. When
    /// the stages were `done` before the input ended, it does not say how many, as
    /// threads may have read rows past the last one taken.
    fn warn(&self, input: &Input, done: bool) {
        let seen = self.seen.swap(0, Ordering::Relaxed);
        if seen == 0 || self.ragged != Ragged::Warn {
            return;
        }
        let rows = match (done, seen) {
            (true, _) => "some rows have".to_string(),
            (false, 1) => "1 row has".to_string(),
            (false, seen) => format!("{seen} rows have"),
        };
        eprintln!(
            "hawk: warning: {input}: {rows} more or fewer fields than the {} columns (see --ragged)",
            self.columns.unwrap_or_default()
        );
    }
}

/// Pushes every row that `reader` holds into `stage`, a row at a time, and gives whether
/// `stage` is done.
fn rows(
    reader: impl Read,
    delimiter: u8,
    shape: &Shape,
    input: &Input,
    cursor: &Cursor,
    stage: &mut dyn Stage,
) -> Result<bool> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(reader);
    let mut record = StringRecord::new();
    while reader
        .read_record(&mut record)
        .with_context(|| format!("cannot read {input}"))?
    {
        cursor.advance();
        shape.check(record.len(), input, cursor)?;
        stage.push(&record)?;
        if stage.done() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// CSV as `chunks` reads it on several threads.
///
/// Glossary:
///   anomaly  a quote inside a field that does not start with one, as in `ab"c`, which
///            the `csv` crate reads as text and the counting of quotes does not
///
/// A chunk is cut where a line break ends a row, which counting quotes tells.
///
/// NOTE: a chunk with an anomaly may have been cut inside a row, so it is
/// `Outcome::Again`, and the input is read a row at a time from there.
mod parallel {
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use anyhow::Result;

    use super::Shape;
    use crate::format::Ragged;

    use crate::chunks::{self, Outcome};
    use crate::native;
    use crate::partial::{self, Partial};
    use crate::record::{Layout, Record};
    use crate::stage::{Batch, Compiled, Slice, Stage};
    use crate::value::Value;

    /// Where the row after `bytes[..]`'s first row starts, if `bytes` holds a line
    /// break that ends a row; see `ends()`.
    fn first_end(bytes: &[u8]) -> Option<usize> {
        let mut quoted = false;
        let mut at = 0;
        while let Some(found) = memchr::memchr2(b'"', b'\n', &bytes[at..]) {
            at += found;
            match bytes[at] {
                b'"' => quoted = !quoted,
                _ if !quoted => return Some(at + 1),
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// Where the last row that `bytes` holds whole ends, as the place after its line
    /// break, counting quotes from the start of `bytes`, which is the start of a row.
    fn ends(bytes: &[u8]) -> Option<usize> {
        let mut quoted = false;
        let mut last = None;
        for at in memchr::memchr2_iter(b'"', b'\n', bytes) {
            match bytes[at] {
                b'"' => quoted = !quoted,
                _ if !quoted => last = Some(at + 1),
                _ => {}
            }
        }
        last
    }

    /// Reads `reader` into `held` until it holds the first row whole, and gives where the
    /// rows after it start: after the header row if there is one, and otherwise at 0.
    pub fn first_row(reader: &mut impl Read, held: &mut Vec<u8>, header: bool) -> std::io::Result<usize> {
        if !header {
            return Ok(0);
        }
        loop {
            if let Some(end) = first_end(held) {
                return Ok(end);
            }
            let read = reader.by_ref().take(1 << 16).read_to_end(held)?;
            if read == 0 {
                return Ok(held.len());
            }
        }
    }

    /// Whether `bytes`, a chunk, has an anomaly: a quote that is neither the first byte
    /// of a field nor in a quoted field, or a closing quote followed by anything but a
    /// delimiter or a line end.
    fn anomalous(bytes: &[u8], delimiter: u8) -> bool {
        let starts_field = |at: usize| at == 0 || matches!(bytes[at - 1], b'\n' | b'\r') || bytes[at - 1] == delimiter;
        let mut quoted = false;
        let mut at = 0;
        while let Some(found) = memchr::memchr(b'"', &bytes[at..]) {
            at += found;
            if quoted {
                // A quote in a quoted field ends it, unless it is doubled.
                if bytes.get(at + 1) == Some(&b'"') {
                    at += 2;
                    continue;
                }
                quoted = false;
                if !matches!(bytes.get(at + 1), None | Some(b'\n' | b'\r')) && bytes.get(at + 1) != Some(&delimiter) {
                    return true;
                }
            } else if starts_field(at) {
                quoted = true;
            } else {
                return true;
            }
            at += 1;
        }
        false
    }

    /// The rows of a chunk: the text of every field, one after another, and where each
    /// ends.
    ///
    /// NOTE: a chunk's rows are held in a few buffers, as threads that allocate for
    /// every row contend for the allocator.
    #[derive(Default)]
    pub struct Fields {
        text: String,
        /// The end of each field in `text`.
        ends: Vec<u32>,
        /// Where each row's fields start in `ends`, and one more for where they end.
        rows: Vec<u32>,
        /// How many rows have more or fewer fields than the columns, and the count of
        /// `Shape` to add them to once the chunk is taken.
        ragged: usize,
        seen: Option<Arc<AtomicUsize>>,
    }

    impl Fields {
        /// The rows of `bytes`, which is valid UTF-8, as the `csv` crate reads them.
        ///
        /// NOTE: `csv_core` gives the end of a field from the start of its row, over as
        /// many calls as the row takes, as `csv::Reader` reads it, so a row's text and
        /// ends are added to until it is whole.
        fn of(bytes: &[u8], delimiter: u8) -> Option<Fields> {
            let mut reader = csv_core::ReaderBuilder::new().delimiter(delimiter).build();
            // Unquoting only shortens a field, so the text fits in as many bytes.
            let mut text = vec![0u8; bytes.len() + 1];
            let mut ends = vec![0usize; 64];
            let mut fields = Fields {
                rows: vec![0],
                ..Fields::default()
            };
            // Where the row being read starts in `text`, and how much of its text and
            // how many of its ends have been written.
            let (mut input, mut start, mut wrote, mut ended) = (bytes, 0, 0, 0);
            loop {
                let (result, read, more, ends_more) =
                    reader.read_record(input, &mut text[start + wrote..], &mut ends[ended..]);
                input = &input[read..];
                wrote += more;
                ended += ends_more;
                match result {
                    csv_core::ReadRecordResult::Record => {
                        fields.ends.extend(ends[..ended].iter().map(|end| (start + end) as u32));
                        fields.rows.push(fields.ends.len() as u32);
                        start += wrote;
                        (wrote, ended) = (0, 0);
                    }
                    csv_core::ReadRecordResult::OutputEndsFull => ends.resize(ends.len() * 2, 0),
                    csv_core::ReadRecordResult::InputEmpty => {}
                    csv_core::ReadRecordResult::End => break,
                    csv_core::ReadRecordResult::OutputFull => return None,
                }
            }
            text.truncate(start);
            fields.text = String::from_utf8(text).ok()?;
            Some(fields)
        }

        /// The rows, which are none for a chunk that is to be read again, whose `rows`
        /// is empty.
        fn len(&self) -> usize {
            self.rows.len().saturating_sub(1)
        }

        fn row(&self, row: usize) -> Row<'_> {
            let (first, last) = (self.rows[row] as usize, self.rows[row + 1] as usize);
            Row {
                text: &self.text,
                start: match first {
                    0 => 0,
                    first => self.ends[first - 1],
                },
                ends: &self.ends[first..last],
            }
        }
    }

    /// One row of `Fields`.
    struct Row<'a> {
        text: &'a str,
        /// Where its first field starts in `text`.
        start: u32,
        ends: &'a [u32],
    }

    impl Record for Row<'_> {
        fn len(&self) -> usize {
            self.ends.len()
        }

        /// As a `StringRecord` reads: an empty field is null.
        fn get(&self, position: usize) -> Value<'_> {
            let Some(end) = self.ends.get(position) else {
                return Value::Null;
            };
            let start = match position {
                0 => self.start,
                position => self.ends[position - 1],
            };
            match &self.text[start as usize..*end as usize] {
                "" => Value::Null,
                field => Value::Text(std::borrow::Cow::Borrowed(field)),
            }
        }
    }

    /// The rows of a chunk as a batch, whose columns are worked out from the text of
    /// their fields as a row would read them.
    struct Chunk<'a> {
        fields: &'a Fields,
    }

    impl Batch for Chunk<'_> {
        fn rows(&self) -> usize {
            self.fields.len()
        }

        fn column(&self, position: usize) -> Result<Slice<'_>> {
            Ok(chunks::column(self.fields.len(), move |row| self.value(position, row)))
        }

        fn value(&self, position: usize, row: usize) -> Value<'_> {
            let row = self.fields.row(row);
            let start = match position {
                0 => row.start,
                position => match row.ends.get(position - 1) {
                    Some(start) => *start,
                    None => return Value::Null,
                },
            };
            match row
                .ends
                .get(position)
                .map(|end| &row.text[start as usize..*end as usize])
            {
                None | Some("") => Value::Null,
                Some(field) => Value::Text(std::borrow::Cow::Borrowed(field)),
            }
        }

        fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
            stage.push(&self.fields.row(row))
        }

        fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
            f(&self.fields.row(row))
        }
    }

    /// What the threads work out of each chunk.
    pub struct Csv {
        pub delimiter: u8,
        pub layout: Layout,
        pub shape: Shape,
        pub partial: Option<Partial>,
        pub tests: Vec<native::Expr>,
        pub compiled: Option<Compiled>,
    }

    impl chunks::Rows for Fields {
        fn len(&self) -> usize {
            Fields::len(self)
        }

        fn push(&self, row: usize, passed: usize, stage: &mut dyn Stage) -> Result<()> {
            stage.push_passed(&self.row(row), passed)
        }

        fn taken(&self) {
            if let Some(seen) = &self.seen {
                seen.fetch_add(self.ragged, Ordering::Relaxed);
            }
        }

        /// Keeps `rows`, which `len()` counts.
        fn release(&mut self) {
            self.text = String::new();
            self.ends = Vec::new();
        }
    }

    impl chunks::Format for Csv {
        type Rows = Fields;

        fn ends(&self, bytes: &[u8]) -> Option<usize> {
            ends(bytes)
        }

        fn parse(&self, bytes: &[u8]) -> (Fields, Outcome) {
            parse(bytes, self)
        }
    }

    /// The rows of `bytes`, a chunk, and what `plan` asks of them. A chunk with an
    /// anomaly, or that cannot be parsed, is to be read again a row at a time.
    fn parse(bytes: &[u8], plan: &Csv) -> (Fields, Outcome) {
        if anomalous(bytes, plan.delimiter) {
            return (Fields::default(), Outcome::Again);
        }
        let Some(mut fields) = Fields::of(bytes, plan.delimiter) else {
            return (Fields::default(), Outcome::Again);
        };
        if plan.shape.columns.is_some() {
            fields.ragged = fields
                .rows
                .windows(2)
                .filter(|row| plan.shape.ragged((row[1] - row[0]) as usize))
                .count();
            // A row that stops the input is found a row at a time, which knows its number.
            if fields.ragged > 0 && plan.shape.ragged == Ragged::Error {
                return (Fields::default(), Outcome::Again);
            }
            fields.seen = Some(plan.shape.seen.clone());
        }
        let chunk = Chunk { fields: &fields };
        let outcome = match plan
            .partial
            .as_ref()
            .and_then(|partial| partial::tally(partial, &chunk))
        {
            Some(tally) => Outcome::Tally(tally),
            None => match &plan.compiled {
                Some(compiled) => chunks::written(&chunk, compiled, &plan.layout, &plan.layout),
                None => chunks::chosen(&chunk, &plan.tests, &plan.layout),
            },
        };
        (fields, outcome)
    }
}

/// NOTE: CSV cannot tell an empty field from a missing one, so both read as `Value::Null`.
impl Record for StringRecord {
    fn len(&self) -> usize {
        self.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        match self.get(position) {
            None | Some("") => Value::Null,
            Some(field) => Value::Text(Cow::Borrowed(field)),
        }
    }
}

/// A sink that writes the rows pushed into it as CSV, with `delimiter` between fields,
/// after a header row if `header` is set.
pub fn sink(writer: Box<dyn Write>, delimiter: u8, header: bool) -> TableSink<CsvCells> {
    TableSink::new(
        CsvCells {
            writer: cells(writer, delimiter),
            delimiter,
        },
        header,
    )
}

fn cells(writer: Box<dyn Write>, delimiter: u8) -> csv::Writer<Box<dyn Write>> {
    csv::WriterBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .from_writer(writer)
}

pub struct CsvCells {
    writer: csv::Writer<Box<dyn Write>>,
    delimiter: u8,
}

impl Cells for CsvCells {
    fn cell(&mut self, text: &str) -> Result<()> {
        self.writer.write_field(text)?;
        Ok(())
    }

    fn end_row(&mut self) -> Result<()> {
        self.writer.write_record(None::<&[u8]>)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    fn writing(&self) -> Option<Writing> {
        Some(Writing::Csv(self.delimiter))
    }

    /// The bytes go to the writer under the `csv::Writer`, which is made again after.
    fn written(&mut self, bytes: &[u8]) -> Result<()> {
        let writer = std::mem::replace(&mut self.writer, cells(Box::new(std::io::sink()), self.delimiter));
        let mut inner = writer.into_inner().map_err(|error| error.into_error())?;
        inner.write_all(bytes)?;
        self.writer = cells(inner, self.delimiter);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Quotes` gives the same whether it is given the input whole or a byte at a time.
    #[test]
    fn quotes_are_followed_across_reads() {
        let inputs: [(&str, Option<usize>); 7] = [
            ("1,x\n2,\"open\n3,y\n", Some(2)),
            ("1,\"x\"\"\"\n2,y\n", None),
            ("1,\"two\nlines\"\n", None),
            ("1,ab\"c\n", None),
            ("1,\"a\"x\"\n", None),
            ("\"", Some(1)),
            ("1,\"\r\n\"\"", Some(1)),
        ];
        for (input, open) in inputs {
            let mut whole = Quotes::new(b',');
            whole.read(input.as_bytes());
            let mut bytes = Quotes::new(b',');
            for byte in input.as_bytes() {
                bytes.read(std::slice::from_ref(byte));
            }
            assert_eq!((whole.open(), bytes.open()), (open, open), "{input:?}");
        }
    }
}

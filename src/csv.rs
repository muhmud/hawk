use std::borrow::Cow;
use std::io::{Read, Write};

use anyhow::{bail, Context, Result};
use csv::StringRecord;

use crate::format::{Cursor, Source};
use crate::io::Input;
use crate::record::{Layout, Record};
use crate::stage::Stage;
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
        held.drain(..start);
        let done = match threads {
            1 => rows(
                std::io::Cursor::new(held).chain(reader),
                delimiter,
                input,
                cursor,
                stage,
            )?,
            threads => parallel::read(held, reader, delimiter, threads, &layout, input, cursor, stage)?,
        };
        if done {
            break;
        }
    }
    stage.finish()
}

/// Pushes every row that `reader` holds into `stage`, a row at a time, and gives whether
/// `stage` is done.
fn rows(reader: impl Read, delimiter: u8, input: &Input, cursor: &Cursor, stage: &mut dyn Stage) -> Result<bool> {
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
        stage.push(&record)?;
        if stage.done() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reading an input on several threads.
///
/// Glossary:
///   chunk    about `CHUNK` bytes of an input that end where a row ends, which one thread
///            parses
///   anomaly  a quote inside a field that does not start with one, as in `ab"c`, which
///            the `csv` crate reads as text and the counting of quotes does not
///
/// The reading thread cuts the input into chunks by counting quotes, which tells
/// whether a line break ends a row. Each thread parses a chunk into records and works
/// out what the stages ask of it: the tally of a grouping that `Stage::partial()`
/// describes, or else the rows that pass the tests of `Stage::tests()`. The reading
/// thread takes the chunks in order, and merges a tally or pushes the rows.
///
/// NOTE: a chunk with an anomaly may have been cut inside a row, so from that chunk on
/// the input is read a row at a time, as with one thread.
mod parallel {
    use std::collections::HashMap;
    use std::io::Read;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use anyhow::{Context, Result};

    use crate::format::Cursor;
    use crate::io::Input;
    use crate::native;
    use crate::partial::{self, Partial, Tally};
    use crate::record::{Layout, Record};
    use crate::stage::{picked, Batch, Slice, Stage};
    use crate::value::Value;

    /// The size of a chunk, before it is cut where a row ends.
    pub const CHUNK: usize = 2 << 20;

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
    struct Fields {
        text: String,
        /// The end of each field in `text`.
        ends: Vec<u32>,
        /// Where each row's fields start in `ends`, and one more for where they end.
        rows: Vec<u32>,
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

        fn len(&self) -> usize {
            self.rows.len() - 1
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

        /// A column whose every value that is not null is a whole number, a small
        /// decimal of one scale or a float is that, and any other is its values.
        fn column(&self, position: usize) -> Result<Slice<'_>> {
            #[derive(PartialEq)]
            enum Kind {
                Nothing,
                Whole,
                Decimal(u8),
                Float,
                Other,
            }
            let (mut kind, mut wholes, mut floats) = (Kind::Nothing, Vec::new(), Vec::new());
            for row in 0..self.fields.len() {
                match self.fields.row(row).get(position).infer() {
                    Value::Null => {}
                    Value::Int(value) if matches!(kind, Kind::Nothing | Kind::Whole) => {
                        kind = Kind::Whole;
                        wholes.push(value);
                    }
                    Value::Scalar(crate::scalar::Scalar::Decimal(crate::decimal::Decimal::Small(mantissa, scale)))
                        if kind == Kind::Nothing || kind == Kind::Decimal(scale) =>
                    {
                        kind = Kind::Decimal(scale);
                        wholes.push(mantissa);
                    }
                    Value::Float(value) if matches!(kind, Kind::Nothing | Kind::Float) => {
                        kind = Kind::Float;
                        floats.push(value);
                    }
                    _ => {
                        kind = Kind::Other;
                        break;
                    }
                }
            }
            Ok(match kind {
                Kind::Nothing | Kind::Whole => Slice::Int64(wholes.into()),
                Kind::Decimal(scale) => Slice::Decimal64(wholes.into(), i64::from(scale)),
                Kind::Float => Slice::Double(floats.into()),
                Kind::Other => Slice::Other(Box::new(move |row| self.value(position, row).infer())),
            })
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

    /// What a thread worked out of a chunk.
    enum Outcome {
        Tally(Tally),
        /// The places of the rows that may pass the tests, in order.
        Chosen(Vec<u32>),
        All,
        /// The chunk may have been cut inside a row, or could not be parsed, so it is
        /// read again a row at a time.
        Again,
    }

    struct Parsed {
        number: usize,
        bytes: Vec<u8>,
        fields: Fields,
        outcome: Outcome,
    }

    /// What every thread is given to work out of its chunks.
    struct Plan {
        delimiter: u8,
        layout: Layout,
        partial: Option<Partial>,
        tests: Vec<native::Expr>,
    }

    /// The rows of `bytes`, a chunk, and what `plan` asks of them. A chunk with an
    /// anomaly, or that cannot be parsed, is to be read again a row at a time.
    fn parse(bytes: &[u8], plan: &Plan) -> (Fields, Outcome) {
        if anomalous(bytes, plan.delimiter) {
            return (Fields::default(), Outcome::Again);
        }
        let Some(fields) = Fields::of(bytes, plan.delimiter) else {
            return (Fields::default(), Outcome::Again);
        };
        let chunk = Chunk { fields: &fields };
        let outcome = match plan
            .partial
            .as_ref()
            .and_then(|partial| partial::tally(partial, &chunk))
        {
            Some(tally) => Outcome::Tally(tally),
            None => chosen(&chunk, plan),
        };
        (fields, outcome)
    }

    /// The rows of `chunk` that may pass every test of `plan`. A row a test is unsure of
    /// is kept, and the tests after it are not applied, as Lua may fail on it.
    fn chosen(chunk: &Chunk<'_>, plan: &Plan) -> Outcome {
        let mut rows: Option<Vec<u32>> = None;
        for test in &plan.tests {
            let choice = match &rows {
                None => native::choose(test, chunk, &plan.layout),
                Some(rows) => native::choose(test, &*picked(chunk, rows), &plan.layout),
            };
            let Ok(Some(choice)) = choice else {
                break;
            };
            let mut kept: Vec<u32> = choice.chosen.iter().chain(&choice.unsure).copied().collect();
            kept.sort_unstable();
            let unsure = !choice.unsure.is_empty();
            rows = Some(match &rows {
                None => kept,
                Some(rows) => kept.into_iter().map(|row| rows[row as usize]).collect(),
            });
            if unsure {
                break;
            }
        }
        rows.map_or(Outcome::All, Outcome::Chosen)
    }

    /// Pushes the rows of `held`, the start of an input after any header row, and of
    /// the rest of `reader`, into `stage`, and gives whether `stage` is done.
    #[allow(clippy::too_many_arguments)]
    pub fn read(
        mut held: Vec<u8>,
        mut reader: Box<dyn Read>,
        delimiter: u8,
        threads: usize,
        layout: &Layout,
        input: &Input,
        cursor: &Cursor,
        stage: &mut dyn Stage,
    ) -> Result<bool> {
        // An input of no more than one chunk is read a row at a time.
        reader.by_ref().take(CHUNK as u64).read_to_end(&mut held)?;
        let mut probe = [0u8; 1];
        match reader.read(&mut probe)? {
            0 => return super::rows(std::io::Cursor::new(held), delimiter, input, cursor, stage),
            _ => held.push(probe[0]),
        }
        let plan = Arc::new(Plan {
            delimiter,
            layout: layout.clone(),
            partial: stage.partial(),
            tests: stage.tests(),
        });
        let mut ended = false;
        std::thread::scope(|scope| -> Result<bool> {
            let (jobs, taken) = mpsc::sync_channel::<(usize, Vec<u8>)>(threads);
            let taken = Arc::new(Mutex::new(taken));
            let (results, finished) = mpsc::channel::<Parsed>();
            for _ in 0..threads {
                let (taken, results, plan) = (taken.clone(), results.clone(), plan.clone());
                scope.spawn(move || loop {
                    let job = taken.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).recv();
                    let Ok((number, bytes)) = job else {
                        return;
                    };
                    // NOTE: a thread that panicked would leave the reading thread
                    // waiting for its chunk, so a panic reads the chunk again.
                    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(&bytes, &plan)));
                    let (fields, outcome) = parsed.unwrap_or_else(|_| (Fields::default(), Outcome::Again));
                    let parsed = Parsed {
                        number,
                        bytes,
                        fields,
                        outcome,
                    };
                    if results.send(parsed).is_err() {
                        return;
                    }
                });
            }
            drop(results);
            let (mut sent, mut next) = (0, 0);
            let mut early: HashMap<usize, Parsed> = HashMap::new();
            loop {
                // One chunk more than there are threads is kept out, so that a thread has
                // the next as soon as it is done.
                while !ended && sent - next < threads + 1 {
                    let read = reader.by_ref().take(CHUNK as u64).read_to_end(&mut held)?;
                    ended = read == 0;
                    let end = match ended {
                        true => held.len(),
                        false => match ends(&held) {
                            Some(end) => end,
                            None => continue,
                        },
                    };
                    if end == 0 {
                        continue;
                    }
                    let rest = held.split_off(end);
                    let chunk = std::mem::replace(&mut held, rest);
                    jobs.send((sent, chunk)).context("a thread that parses CSV stopped")?;
                    sent += 1;
                }
                if next == sent {
                    return Ok(false);
                }
                let parsed = match early.remove(&next) {
                    Some(parsed) => parsed,
                    None => {
                        let parsed = finished.recv().context("a thread that parses CSV stopped")?;
                        early.insert(parsed.number, parsed);
                        continue;
                    }
                };
                next += 1;
                let rows = parsed.fields.len();
                let chosen: Vec<u32> = match parsed.outcome {
                    Outcome::Tally(tally) if stage.merge(&tally)? => {
                        cursor.skip(rows as i64);
                        if stage.done() {
                            return Ok(true);
                        }
                        continue;
                    }
                    Outcome::Tally(_) | Outcome::All => (0..rows as u32).collect(),
                    Outcome::Chosen(chosen) => chosen,
                    Outcome::Again => {
                        // The rest of the input is read a row at a time, from this
                        // chunk on, with the chunks sent after it in order. The threads
                        // are given no more.
                        drop(jobs);
                        let mut rest = parsed.bytes;
                        for number in next..sent {
                            let later = match early.remove(&number) {
                                Some(later) => later,
                                None => loop {
                                    let later = finished.recv().context("a thread that parses CSV stopped")?;
                                    if later.number == number {
                                        break later;
                                    }
                                    early.insert(later.number, later);
                                },
                            };
                            rest.extend_from_slice(&later.bytes);
                        }
                        rest.extend_from_slice(&held);
                        let reader = std::mem::replace(&mut reader, Box::new(std::io::empty()));
                        return super::rows(
                            std::io::Cursor::new(rest).chain(reader),
                            delimiter,
                            input,
                            cursor,
                            stage,
                        );
                    }
                };
                let mut at = 0;
                for row in chosen {
                    cursor.skip(i64::from(row) - at);
                    cursor.advance();
                    stage.push(&parsed.fields.row(row as usize))?;
                    if stage.done() {
                        return Ok(true);
                    }
                    at = i64::from(row) + 1;
                }
                // The cursor ends on the chunk's last row, pushed or not.
                cursor.skip(rows as i64 - at);
            }
        })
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
        CsvCells(
            csv::WriterBuilder::new()
                .delimiter(delimiter)
                .flexible(true)
                .from_writer(writer),
        ),
        header,
    )
}

pub struct CsvCells(csv::Writer<Box<dyn Write>>);

impl Cells for CsvCells {
    fn cell(&mut self, text: &str) -> Result<()> {
        self.0.write_field(text)?;
        Ok(())
    }

    fn end_row(&mut self) -> Result<()> {
        self.0.write_record(None::<&[u8]>)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.0.flush()?;
        Ok(())
    }
}

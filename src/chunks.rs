//! Reading an input on several threads, for formats whose rows can be told apart by
//! their bytes alone: CSV and NDJSON.
//!
//! Glossary:
//!   chunk    about `CHUNK` bytes of an input that end where a row ends, which one thread
//!            parses
//!   outcome  what a thread worked out of a chunk for the stages: the tally of a grouping
//!            that `Stage::partial()` describes, the rows written as
//!            `Stage::compiled()` says, or the rows that pass the tests of
//!            `Stage::tests()`
//!
//! The reading thread cuts the input into chunks as `Format::ends()` says, and threads
//! parse them as `Format::parse()` says. The reading thread takes the chunks in order,
//! and merges a tally or pushes the rows, keeping the cursor on the row being pushed.
//!
//! NOTE: a chunk that a thread cannot read for certain, such as one that may have been
//! cut inside a row, is `Outcome::Again`, and the input is read from that chunk on as
//! one thread reads it.

use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use crate::blocks::Blocks;
use crate::decimal::Decimal;
use crate::format::Cursor;
use crate::json::Line;
use crate::native;
use crate::partial::Tally;
use crate::record::{Layout, Record, Row};
use crate::scalar::Scalar;
use crate::stage::{picked, Batch, Compiled, Projection, Slice, Stage, Writing, Written};
use crate::value::Value;

/// The size of a chunk, before it is cut where a row ends. The reader keeps one more
/// chunk than there are threads out, each held with its rows' places and anything
/// written from it, so memory grows with it. A smaller chunk makes more tallies for the
/// program's thread to merge, which slows a group of many keys.
pub const CHUNK: usize = 1 << 20;

/// What a thread worked out of a chunk.
pub enum Outcome {
    Tally(Tally),
    /// The places of the rows that may pass the tests, in order, each with how many of
    /// the tests it is known to pass.
    Chosen(Vec<(u32, usize)>),
    All,
    Again,
    /// The rows that pass the tests, worked out and written as `Stage::compiled()` gave.
    Written(Written),
    /// Every row, held in blocks for a stage that `Stage::holds()`.
    Held(Blocks),
}

/// The rows of a chunk, as a thread parsed them.
pub trait Rows: Send + Default {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pushes the row at `row`, which passes the first `passed` tests; see
    /// `Stage::push_passed()`.
    fn push(&self, row: usize, passed: usize, stage: &mut dyn Stage) -> Result<()>;

    /// Called once the reader takes the chunk's rows, which it does unless they are to
    /// be read again.
    fn taken(&self) {}

    /// Frees what the rows hold once a thread has made blocks of them. `len()`,
    /// `lines()` and `taken()` still give what they gave.
    fn release(&mut self) {}

    /// How many lines the chunk holds, for a format whose errors give the line they are
    /// on.
    fn lines(&self) -> usize {
        0
    }
}

/// How a format is cut into chunks and parsed.
pub trait Format: Sync {
    type Rows: Rows;

    /// Where the last row that `bytes` holds whole ends, as the place after it.
    /// `bytes` starts where a row starts.
    fn ends(&self, bytes: &[u8]) -> Option<usize>;

    /// The rows of `bytes`, a chunk, and what the stages ask of them.
    fn parse(&self, bytes: &[u8]) -> (Self::Rows, Outcome);
}

/// The column of a chunk whose value at each of `rows` rows `value` gives, as a row
/// would read it: whole numbers, decimals of one scale or floats, if every value that is
/// not null is one of them, and otherwise the values.
pub fn column<'a>(rows: usize, value: impl Fn(usize) -> Value<'a> + 'a) -> Slice<'a> {
    #[derive(PartialEq)]
    enum Kind {
        Nothing,
        Whole,
        Decimal(u8),
        Float,
        Other,
    }
    let (mut kind, mut wholes, mut floats) = (Kind::Nothing, Vec::new(), Vec::new());
    for row in 0..rows {
        match value(row).infer() {
            Value::Null => {}
            Value::Int(value) if matches!(kind, Kind::Nothing | Kind::Whole) => {
                kind = Kind::Whole;
                wholes.push(value);
            }
            Value::Scalar(Scalar::Decimal(Decimal::Small(small)))
                if kind == Kind::Nothing || kind == Kind::Decimal(small.scale()) =>
            {
                kind = Kind::Decimal(small.scale());
                wholes.push(small.mantissa());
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
    match kind {
        Kind::Nothing | Kind::Whole => Slice::Int64(wholes.into()),
        Kind::Decimal(scale) => Slice::Decimal64(wholes.into(), i64::from(scale)),
        Kind::Float => Slice::Double(floats.into()),
        Kind::Other => Slice::Other(Box::new(move |row| value(row).infer())),
    }
}

/// The rows of `batch` that may pass every test of `tests`, each with how many of the
/// tests it is known to pass. A row a test is unsure of is kept, and the tests after
/// it are not applied, as Lua may fail on it.
pub fn chosen(batch: &dyn Batch, tests: &[native::Expr], layout: &Layout) -> Outcome {
    // The rows that have passed every test so far, as places in the chunk.
    let mut rows: Option<Vec<u32>> = None;
    for (passed, test) in tests.iter().enumerate() {
        let choice = match &rows {
            None => native::choose(test, batch, layout),
            Some(rows) => native::choose(test, &*picked(batch, rows), layout),
        };
        let place = |row: &u32| rows.as_ref().map_or(*row, |rows| rows[*row as usize]);
        let Ok(Some(choice)) = choice else {
            return Outcome::Chosen(match &rows {
                None => return Outcome::All,
                Some(rows) => rows.iter().map(|row| (*row, passed)).collect(),
            });
        };
        if !choice.unsure.is_empty() {
            let mut kept: Vec<(u32, usize)> = choice.chosen.iter().map(|row| (place(row), passed + 1)).collect();
            kept.extend(choice.unsure.iter().map(|row| (place(row), passed)));
            kept.sort_unstable();
            return Outcome::Chosen(kept);
        }
        rows = Some(choice.chosen.iter().map(place).collect());
    }
    match rows {
        None => Outcome::All,
        Some(rows) => Outcome::Chosen(rows.into_iter().map(|row| (row, tests.len())).collect()),
    }
}

/// The rows of `batch` that pass the tests of `compiled`, worked out and written as it
/// says. `tests` is the layout the tests read the batch by, and `layout` that of the
/// input's rows. A chunk with a row that a test or a column is unsure of is left to the
/// stages, as `chosen()` leaves it.
pub fn written(batch: &dyn Batch, compiled: &Compiled, tests: &Layout, layout: &Layout) -> Outcome {
    let passed = compiled.tests.len();
    let rows: Vec<u32> = match passed {
        0 => (0..batch.rows() as u32).collect(),
        _ => match chosen(batch, &compiled.tests, tests) {
            Outcome::Chosen(rows) if rows.iter().all(|(_, known)| *known == passed) => {
                rows.into_iter().map(|(row, _)| row).collect()
            }
            outcome => return outcome,
        },
    };
    match write(batch, &rows, compiled, layout) {
        Ok(written) => Outcome::Written(written),
        Err(_) => Outcome::Chosen(rows.into_iter().map(|row| (row, passed)).collect()),
    }
}

/// The rows `rows` of `batch`, worked out and written as `compiled` says.
fn write(batch: &dyn Batch, rows: &[u32], compiled: &Compiled, layout: &Layout) -> Result<Written> {
    let mut written = Written {
        bytes: Vec::new(),
        ends: Vec::with_capacity(rows.len()),
        empty: Vec::with_capacity(rows.len()),
        keys: Default::default(),
    };
    let mut csv = match compiled.writing {
        Writing::Csv(delimiter) => Some(
            csv::WriterBuilder::new()
                .delimiter(delimiter)
                .flexible(true)
                .from_writer(Vec::new()),
        ),
        Writing::Json(_) => None,
    };
    for row in rows {
        batch.visit(*row as usize, &mut |record| {
            if let Some(keys) = &compiled.keys {
                for value in project(keys, record, layout)? {
                    written.keys.push(&value.infer())?;
                }
            }
            let values: Vec<Value<'_>>;
            let record: &dyn Record = match &compiled.columns {
                None => record,
                Some(columns) => {
                    values = project(columns, record, layout)?;
                    &values
                }
            };
            let end = match (&mut csv, &compiled.writing) {
                (Some(csv), _) => {
                    for position in 0..record.len() {
                        csv.write_field(record.get(position).text().as_bytes())?;
                    }
                    csv.write_record(None::<&[u8]>)?;
                    csv.flush()?;
                    csv.get_ref().len()
                }
                (None, Writing::Json(names)) => {
                    let line = Line {
                        names: names.as_deref(),
                        record,
                    };
                    serde_json::to_writer(&mut written.bytes, &line)?;
                    written.bytes.push(b'\n');
                    written.bytes.len()
                }
                (None, Writing::Csv(_)) => unreachable!("a CSV writer is made for CSV"),
            };
            written.ends.push(u32::try_from(end)?);
            let empty = record.len() == 1 && matches!(record.get(0).infer(), Value::Null | Value::Bool(false));
            written.empty.push(empty);
            Ok(())
        })?;
    }
    if let Some(csv) = csv {
        written.bytes = csv.into_inner().map_err(|error| error.into_error())?;
    }
    Ok(written)
}

/// The values of `columns` for `record`, or an error for a column that is unsure of it.
fn project<'a>(columns: &'a [Projection], record: &'a dyn Record, layout: &'a Layout) -> Result<Vec<Value<'a>>> {
    columns
        .iter()
        .map(|column| match column {
            Projection::Position(position) => Ok(record.get(*position)),
            Projection::Field(name) => Ok(record.field(name).unwrap_or(Value::Null)),
            Projection::Native(expr) => {
                native::value(expr, Row { layout, record }).ok_or_else(|| anyhow::anyhow!("unsure"))
            }
        })
        .collect()
}

/// The size of a chunk whose rows a thread holds in blocks: about the bytes of
/// `blocks::BLOCK` rows, as the rows of `start`, the start of an input, have them, so
/// that a chunk makes one block. A block of fewer rows makes a grouping slower.
fn held_chunk(start: &[u8]) -> usize {
    let rows = memchr::memchr_iter(b'\n', start).count().max(1);
    let bytes = start.len() / rows * crate::blocks::BLOCK;
    (bytes - bytes / 16).clamp(CHUNK, 64 * CHUNK)
}

/// How many chunks of `size` bytes are out on threads at once. One more than there
/// are threads keeps each thread busy. A chunk whose rows a thread `holds` takes
/// about twice its size with its blocks, and those out are kept to a quarter of the
/// `--memory` budget, but at least one.
fn in_flight(holds: bool, size: usize, threads: usize) -> usize {
    let most = threads + 1;
    match holds {
        true => (crate::blocks::held().1 / 4 / (2 * size)).clamp(1, most),
        false => most,
    }
}

struct Parsed<R> {
    number: usize,
    bytes: Vec<u8>,
    rows: R,
    outcome: Outcome,
}

/// Pushes the rows of `held`, the start of an input at the start of a row, and of the
/// rest of `reader`, into `stage`, and gives whether `stage` is done. `again` reads an
/// input as one thread does. It is given the rest of the input where threads stop, and
/// all of it when it is no more than one chunk, with the `Rows::lines()` of the chunks
/// before.
pub fn read<F: Format>(
    format: &F,
    mut held: Vec<u8>,
    mut reader: Box<dyn Read>,
    threads: usize,
    cursor: &Cursor,
    stage: &mut dyn Stage,
    again: impl FnOnce(Box<dyn Read>, usize, &mut dyn Stage) -> Result<bool>,
) -> Result<bool> {
    // An input of no more than one chunk is read by one thread.
    reader.by_ref().take(CHUNK as u64).read_to_end(&mut held)?;
    let mut probe = [0u8; 1];
    match reader.read(&mut probe)? {
        0 => return again(Box::new(std::io::Cursor::new(held)), 0, stage),
        _ => held.push(probe[0]),
    }
    let stopped = || "a thread that reads the input stopped";
    let holds = stage.holds();
    let size = match holds {
        true => held_chunk(&held),
        false => CHUNK,
    };
    let (mut ended, mut lines) = (false, 0);
    std::thread::scope(|scope| -> Result<bool> {
        let (jobs, taken) = mpsc::sync_channel::<(usize, Vec<u8>)>(threads);
        let taken = Arc::new(Mutex::new(taken));
        let (results, finished) = mpsc::channel::<Parsed<F::Rows>>();
        for _ in 0..threads {
            let (taken, results) = (taken.clone(), results.clone());
            let stopper = crate::io::Stopper::obeyed();
            scope.spawn(move || {
                stopper.obey();
                loop {
                    let job = taken.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).recv();
                    let Ok((number, bytes)) = job else {
                        return;
                    };
                    // NOTE: a thread that panicked would leave the reading thread waiting for
                    // its chunk, so a panic reads the chunk again.
                    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| format.parse(&bytes)));
                    let (mut rows, mut outcome) = parsed.unwrap_or_else(|_| (F::Rows::default(), Outcome::Again));
                    if holds && matches!(outcome, Outcome::All) {
                        if let Ok(blocks) = Blocks::of(&rows) {
                            outcome = Outcome::Held(blocks);
                            rows.release();
                        }
                    }
                    if results
                        .send(Parsed {
                            number,
                            bytes,
                            rows,
                            outcome,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
        drop(results);
        let (mut sent, mut next) = (0, 0);
        let out = in_flight(holds, size, threads);
        let mut early: HashMap<usize, Parsed<F::Rows>> = HashMap::new();
        loop {
            while !ended && sent - next < out {
                let read = reader.by_ref().take(size as u64).read_to_end(&mut held)?;
                ended = read == 0;
                let end = match ended {
                    true => held.len(),
                    false => match format.ends(&held) {
                        Some(end) => end,
                        None => continue,
                    },
                };
                if end == 0 {
                    continue;
                }
                let rest = held.split_off(end);
                let chunk = std::mem::replace(&mut held, rest);
                jobs.send((sent, chunk)).context(stopped())?;
                sent += 1;
            }
            if next == sent {
                return Ok(false);
            }
            crate::io::check()?;
            let parsed = match early.remove(&next) {
                Some(parsed) => parsed,
                None => {
                    let parsed = finished.recv().context(stopped())?;
                    early.insert(parsed.number, parsed);
                    continue;
                }
            };
            next += 1;
            let rows = parsed.rows.len();
            lines += parsed.rows.lines();
            if !matches!(parsed.outcome, Outcome::Again) {
                parsed.rows.taken();
            }
            let chosen: Vec<(u32, usize)> = match parsed.outcome {
                Outcome::Tally(tally) if stage.merge(&tally)? => {
                    cursor.skip(rows as i64);
                    if stage.done() {
                        return Ok(true);
                    }
                    continue;
                }
                Outcome::Written(written) => {
                    cursor.skip(rows as i64);
                    stage.write(written)?;
                    if stage.done() {
                        return Ok(true);
                    }
                    continue;
                }
                Outcome::Held(blocks) => {
                    cursor.skip(rows as i64);
                    stage.hold(blocks)?;
                    if stage.done() {
                        return Ok(true);
                    }
                    continue;
                }
                Outcome::Tally(_) | Outcome::All => (0..rows as u32).map(|row| (row, 0)).collect(),
                Outcome::Chosen(chosen) => chosen,
                Outcome::Again => {
                    lines -= parsed.rows.lines();
                    // The rest of the input is read by one thread, from this chunk on,
                    // with the chunks sent after it in order. The threads are given no
                    // more.
                    drop(jobs);
                    let mut rest = parsed.bytes;
                    for number in next..sent {
                        let later = match early.remove(&number) {
                            Some(later) => later,
                            None => loop {
                                let later = finished.recv().context(stopped())?;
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
                    return again(Box::new(std::io::Cursor::new(rest).chain(reader)), lines, stage);
                }
            };
            let mut at = 0;
            for (row, passed) in chosen {
                cursor.skip(i64::from(row) - at);
                cursor.advance();
                parsed.rows.push(row as usize, passed, stage)?;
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

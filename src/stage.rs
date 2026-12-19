use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{bail, ensure, Context, Result};

use crate::bits::Bits;
use crate::blocks::Blocks;
use crate::format::Cursor;
use crate::matching::{expand, Expanding, Matcher};
use crate::native;
use crate::partial::{Partial, Tally};
use crate::path::{self, Step};
use crate::record::{Layout, Record, Row};
use crate::sort::Keys;
use crate::value::Value;

/// A step in a pipeline. Rows are pushed into it, and it pushes its results into the
/// stages after it.
///
/// The caller must call `start()` once, then `push()` for each row, then `finish()` once.
pub trait Stage {
    /// Receives the layout of the rows that will be pushed. Column references are
    /// checked here, so that a bad one fails before any row is processed.
    fn start(&mut self, layout: &Layout) -> Result<()>;

    fn push(&mut self, record: &dyn Record) -> Result<()>;

    fn finish(&mut self) -> Result<()>;

    /// Writes out what an output is holding back. Only a sink has anything to do.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Whether no further row can change what this stage puts out, as after a `Head`
    /// has passed its rows on. A reader checks this after each row and reads no more
    /// once it is true. `finish()` is still called.
    ///
    /// NOTE: a stage that passes rows on one at a time gives what its next stage
    /// gives. One that leaves this out reads its whole input, which is right for a
    /// stage that holds rows or runs a function for its effects, such as `Act`.
    fn done(&self) -> bool {
        false
    }

    /// Takes in every row of `batch` at once, and gives whether it did. A reader that
    /// holds its rows by column offers each run of rows here first, and pushes them one
    /// by one if the answer is `false`. `Group` and `Filter` take a batch when they can
    /// work on the columns alone.
    ///
    /// NOTE: a stage that gives `false` must not have changed anything, as it is then
    /// pushed the same rows.
    fn batch(&mut self, _batch: &dyn Batch) -> Result<bool> {
        Ok(false)
    }

    /// Whether `batch()` may take a batch, so that a stage before it makes one only for a
    /// stage that could.
    fn batches(&self) -> bool {
        false
    }

    /// `batch()` for rows that a reader found pass the first `passed` of `tests()`.
    fn batch_passed(&mut self, batch: &dyn Batch, _passed: usize) -> Result<bool> {
        self.batch(batch)
    }

    /// What this stage and those after it do to each row, if a thread can do all of it
    /// and write the rows as the sink would; see `Compiled`. A stage that gives it takes
    /// such rows in `write()`.
    fn compiled(&self) -> Option<Compiled> {
        None
    }

    /// Takes rows that a thread worked out and wrote as `compiled()` gave.
    fn write(&mut self, _written: Written) -> Result<()> {
        bail!("rows written by a thread were given to a stage that cannot take them")
    }

    /// Whether this stage holds every row it is given in blocks, so that a thread that
    /// reads a chunk may build them and give them to `hold()`. `Snapshot` does.
    fn holds(&self) -> bool {
        false
    }

    /// Takes rows that a thread held in blocks, as `holds()` asked.
    fn hold(&mut self, _blocks: Blocks) -> Result<()> {
        bail!("rows held by a thread were given to a stage that cannot take them")
    }

    /// Whether no row of a run of rows that `summary` describes can change what this
    /// stage puts out, nor fail, so that a reader may pass over the run unread. `Filter`
    /// says so when its test is false for every row the bounds allow.
    fn skips(&self, _summary: &dyn Summary) -> bool {
        false
    }

    /// The keys that a row must have one of to change what this stage puts out, if they are
    /// known and few, so that a reader may look the rows up. A join says so of its side that
    /// is still to come.
    fn wanted(&self) -> Option<Wanted> {
        None
    }

    /// What of a batch another thread may work out for this stage and the stages after
    /// it, to be given to `merge()`. A `where` and a grouping say what they can.
    fn partial(&self) -> Option<Partial> {
        None
    }

    /// The native tests that every row must pass to reach anything after this stage, as
    /// the `where`s a stream starts with, so that a reader may leave out a row that fails
    /// one. A test has no effects, so a row left out changes nothing else.
    fn tests(&self) -> Vec<native::Expr> {
        Vec::new()
    }

    /// Pushes `record`, which a reader found passes the first `passed` of `tests()`, so
    /// that a `where` it passes does not test it again.
    fn push_passed(&mut self, record: &dyn Record, _passed: usize) -> Result<()> {
        self.push(record)
    }

    /// Takes in what another thread worked out of a batch for `partial()`, as if the
    /// batch had been offered to `batch()`, and gives whether it did.
    ///
    /// NOTE: as for `batch()`, a stage that gives `false` must not have changed
    /// anything, as the reader then offers it the batch.
    fn merge(&mut self, _tally: &Tally) -> Result<bool> {
        Ok(false)
    }
}

/// Keys of whole numbers; see `Stage::wanted()`.
#[derive(Debug)]
pub struct Wanted {
    /// The position of each column of a key.
    pub places: Vec<usize>,
    /// The keys, one after the other, each once.
    pub keys: Vec<i64>,
}

/// What a source knows of the values of a run of rows before reading them, such as
/// the statistics of a row group of a Parquet file.
pub trait Summary {
    /// What is known of the column at `position`, if anything.
    fn column(&self, position: usize) -> Option<Known>;
}

/// What a `Summary` knows of a column.
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    /// The bounds of the values that are not null, or `None` if every one is null.
    pub bounds: Option<Bounds>,
    /// Whether any row is null.
    pub nulls: bool,
}

/// The least and greatest values of a column. They need not be values of it, only
/// no greater and no less than every value.
#[derive(Clone, Debug, PartialEq)]
pub enum Bounds {
    Int(i64, i64),
    /// NOTE: a value that is not a number is outside these, as Parquet leaves it out.
    Float(f64, f64),
    /// Decimals as their mantissas, with the scale they share.
    Decimal(i128, i128, i64),
    Text(Vec<u8>, Vec<u8>),
}

/// A run of rows from a source that holds them by column, such as a row group of a
/// Parquet file.
pub trait Batch {
    fn rows(&self) -> usize;

    /// The column at `position`.
    fn column(&self, position: usize) -> Result<Slice<'_>>;

    /// The value of one row in the column at `position`.
    fn value(&self, position: usize, row: usize) -> Value<'_>;

    /// Whether one row is null in the column at `position`.
    fn is_null(&self, position: usize, row: usize) -> bool {
        self.value(position, row) == Value::Null
    }

    /// The rows that are null in the column at `position`, if the batch has them at
    /// hand. `None` leaves the caller to ask `is_null()` of each row.
    fn nulls(&self, _position: usize) -> Option<Bits> {
        None
    }

    /// Pushes one row into `stage`, as the reader would have.
    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()>;

    /// Calls `f` with one row as a record, for Lua to work out something of it.
    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()>;

    /// The column at `position` as codes, if it is text that a source can code more
    /// cheaply than it can give the text of each row.
    fn codes(&self, _position: usize) -> Option<Coded<'_>> {
        None
    }

    /// Some of the rows, in order, as a batch that reads a column it has not read for
    /// those rows alone. `None` gives `Chosen`, which reads the whole column.
    fn pick<'s>(&'s self, _rows: &'s [u32]) -> Option<Box<dyn Batch + 's>> {
        None
    }
}

/// What the stages from a reader on do to each row, when a thread can do all of it: the
/// tests of `where`s, then the columns of a `select`, then the writing of the row by a
/// sink. A thread that is unsure of a row leaves its chunk to the stages.
pub struct Compiled {
    /// The tests of the `where`s, in order.
    pub tests: Vec<native::Expr>,
    /// The columns of a `select`, or `None` for the rows as they are read.
    pub columns: Option<Vec<Projection>>,
    /// The keys of a `sort`, worked out from each row as it is read; see
    /// `Written::keys`.
    pub keys: Option<Vec<Projection>>,
    pub writing: Writing,
}

/// How a thread works out one column of a `select`.
pub enum Projection {
    Position(usize),
    Field(String),
    Native(native::Expr),
}

/// How a thread writes a row.
pub enum Writing {
    /// As `csv::sink()` writes it with this delimiter.
    Csv(u8),
    /// As `JsonSink` writes it on one line, with these names; see `json::Line`.
    Json(Option<Vec<String>>),
}

/// Rows that a thread wrote as the sink would have.
#[derive(Default)]
pub struct Written {
    pub bytes: Vec<u8>,
    /// Where each row ends in `bytes`.
    pub ends: Vec<u32>,
    /// Whether each row is empty as `io::Echo` has it.
    pub empty: Vec<bool>,
    /// The values of `Compiled::keys` for each row, one row after another, e.g.
    /// `[3, "b", 1, "a"]` for two rows and two keys. Empty without keys.
    pub keys: Keys,
}

impl Written {
    pub fn rows(&self) -> usize {
        self.ends.len()
    }

    /// The rows from `start` up to `end`.
    pub fn part(&self, start: usize, end: usize) -> Written {
        let at = |row: usize| if row == 0 { 0 } else { self.ends[row - 1] };
        let offset = at(start);
        let width = self.keys.len() / self.rows().max(1);
        Written {
            bytes: self.bytes[offset as usize..at(end) as usize].to_vec(),
            ends: self.ends[start..end].iter().map(|row| row - offset).collect(),
            empty: self.empty[start..end].to_vec(),
            keys: {
                let mut keys = Keys::default();
                keys.extend(&self.keys, start * width, (end - start) * width);
                keys
            },
        }
    }

    /// Adds row `row` of `from`, without its keys.
    pub fn append(&mut self, from: &Written, row: usize) {
        let start = if row == 0 { 0 } else { from.ends[row - 1] } as usize;
        self.bytes
            .extend_from_slice(&from.bytes[start..from.ends[row] as usize]);
        self.ends.push(self.bytes.len() as u32);
        self.empty.push(from.empty[row]);
    }
}

/// `batch.pick(rows)`, or else `Chosen`.
pub fn picked<'s>(batch: &'s dyn Batch, rows: &'s [u32]) -> Box<dyn Batch + 's> {
    batch.pick(rows).unwrap_or_else(|| Box::new(Chosen { batch, rows }))
}

/// A column of text as a code for each row, or `NULL_CODE` for a null, and the text of
/// each code. Rows with one code have one text, but rows with one text may have
/// different codes, so a code may only stand in for its text.
pub struct Coded<'a> {
    pub codes: Cow<'a, [u32]>,
    pub words: Vec<&'a str>,
    /// Whether the words are untyped text, so that a word stands for `Value::Text` and
    /// not `Value::Str`; see `Coded::word()`.
    pub untyped: bool,
}

impl<'a> Coded<'a> {
    /// The value that `word` stands for.
    pub fn word(&self, word: &'a str) -> Value<'a> {
        match self.untyped {
            true => Value::Text(Cow::Borrowed(word)),
            false => Value::Str(Cow::Borrowed(word)),
        }
    }
}

pub const NULL_CODE: u32 = u32::MAX;

/// The values of one column of a `Batch`.
///
/// NOTE: the values of all but `Other` are those of the rows that have one, in order.
/// The rows that are null have no entry, so the column has a value for every row only
/// if it has as many values as the batch has rows.
pub enum Slice<'a> {
    Int64(Cow<'a, [i64]>),
    Int32(Cow<'a, [i32]>),
    Double(Cow<'a, [f64]>),
    /// Decimals as their mantissas, which all have the scale given; see `decimal.rs`.
    Decimal64(Cow<'a, [i64]>, i64),
    Decimal32(Cow<'a, [i32]>, i64),
    Decimal128(Cow<'a, [i128]>, i64),
    /// Any other column, as what gives the value of a row by its place in the batch.
    Other(Box<dyn Fn(usize) -> Value<'a> + 'a>),
}

/// Some of the rows of a batch, in order.
pub struct Chosen<'a> {
    pub batch: &'a dyn Batch,
    /// The places in `batch` of the rows.
    pub rows: &'a [u32],
}

impl Batch for Chosen<'_> {
    fn rows(&self) -> usize {
        self.rows.len()
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        fn taken<T: Copy>(values: &[T], rows: &[u32]) -> Cow<'static, [T]> {
            rows.iter().map(|row| values[*row as usize]).collect()
        }
        let all = self.batch.rows();
        let column = self.batch.column(position)?;
        let held = match &column {
            Slice::Int64(values) | Slice::Decimal64(values, _) => values.len(),
            Slice::Int32(values) | Slice::Decimal32(values, _) => values.len(),
            Slice::Double(values) => values.len(),
            Slice::Decimal128(values, _) => values.len(),
            Slice::Other(_) => return Ok(Slice::Other(Box::new(move |row| self.value(position, row)))),
        };
        // Where the column has nulls, the place of each row's value among its values,
        // so that the chosen rows keep theirs and leave out the nulls.
        let places: Option<Vec<u32>> = (held < all).then(|| {
            let mut next = 0;
            (0..all)
                .map(|row| match self.batch.is_null(position, row) {
                    true => u32::MAX,
                    false => {
                        next += 1;
                        next - 1
                    }
                })
                .collect()
        });
        let rows: Cow<'_, [u32]> = match &places {
            None => Cow::Borrowed(self.rows),
            Some(places) => self
                .rows
                .iter()
                .map(|row| places[*row as usize])
                .filter(|place| *place != u32::MAX)
                .collect(),
        };
        Ok(match column {
            Slice::Int64(values) => Slice::Int64(taken(&values, &rows)),
            Slice::Int32(values) => Slice::Int32(taken(&values, &rows)),
            Slice::Double(values) => Slice::Double(taken(&values, &rows)),
            Slice::Decimal64(values, scale) => Slice::Decimal64(taken(&values, &rows), scale),
            Slice::Decimal32(values, scale) => Slice::Decimal32(taken(&values, &rows), scale),
            Slice::Decimal128(values, scale) => Slice::Decimal128(taken(&values, &rows), scale),
            Slice::Other(_) => unreachable!("returned above"),
        })
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        self.batch.value(position, self.rows[row] as usize)
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        self.batch.is_null(position, self.rows[row] as usize)
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        let Coded { codes, words, untyped } = self.batch.codes(position)?;
        Some(Coded {
            codes: self.rows.iter().map(|row| codes[*row as usize]).collect(),
            words,
            untyped,
        })
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        self.batch.push(self.rows[row] as usize, stage)
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        self.batch.visit(self.rows[row] as usize, f)
    }
}

pub type Test = Box<dyn FnMut(Row<'_>) -> Result<bool>>;
pub type Compute = Box<dyn FnMut(Row<'_>) -> Result<Value<'static>>>;

/// Passes on the rows for which `test` returns true.
pub struct Filter {
    test: Test,
    /// What `test` works out, where hawk can work it out itself; see `native.rs`.
    native: Option<native::Expr>,
    /// Set when `batch()` gave up on a batch, whose rows then come to `push()`, where
    /// `native` would give up again, as their columns are of the same kinds.
    given_up: bool,
    layout: Layout,
    next: Box<dyn Stage>,
}

impl Filter {
    pub fn new(test: Test, native: Option<native::Expr>, next: Box<dyn Stage>) -> Self {
        Filter {
            test,
            native,
            given_up: false,
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Filter {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let native = self.native.as_ref().filter(|_| !self.given_up);
        let passed = match native.and_then(|native| native::value(native, row)) {
            Some(value) => !matches!(value, Value::Bool(false) | Value::Null),
            None => (self.test)(row)?,
        };
        if passed {
            self.next.push(record)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }

    fn skips(&self, summary: &dyn Summary) -> bool {
        let excluded = self
            .native
            .as_ref()
            .is_some_and(|native| native::excludes(native, summary, &self.layout));
        excluded || self.next.skips(summary)
    }

    fn partial(&self) -> Option<Partial> {
        let mut partial = self.next.partial()?;
        let native = self.native.clone()?;
        if partial.by_name {
            for name in native::columns(&native) {
                if !partial.names.contains(&name) {
                    partial.names.push(name);
                }
            }
        }
        partial.tests.insert(0, native);
        Some(partial)
    }

    fn push_passed(&mut self, record: &dyn Record, passed: usize) -> Result<()> {
        match passed {
            0 => self.push(record),
            passed => self.next.push_passed(record, passed - 1),
        }
    }

    fn batches(&self) -> bool {
        self.native.is_some()
    }

    fn batch_passed(&mut self, batch: &dyn Batch, passed: usize) -> Result<bool> {
        match passed {
            0 => self.batch(batch),
            passed => self.next.batch_passed(batch, passed - 1),
        }
    }

    fn compiled(&self) -> Option<Compiled> {
        let mut compiled = self.next.compiled()?;
        compiled.tests.insert(0, self.native.clone()?);
        Some(compiled)
    }

    fn write(&mut self, written: Written) -> Result<()> {
        self.next.write(written)
    }

    fn tests(&self) -> Vec<native::Expr> {
        let Some(native) = &self.native else {
            return Vec::new();
        };
        let mut tests = vec![native.clone()];
        tests.extend(self.next.tests());
        tests
    }

    fn merge(&mut self, tally: &Tally) -> Result<bool> {
        self.next.merge(tally)
    }

    fn wanted(&self) -> Option<Wanted> {
        self.next.wanted()
    }

    /// Takes a batch when the test is native, and has Lua test the rows it is unsure
    /// of, in order. The rows that pass go on as a batch, or one by one if the next
    /// stage does not take it.
    ///
    /// NOTE: when Lua fails on a row, the rows before it that pass are pushed one by
    /// one, and the failure is given only if the next stage is not done by then, as
    /// on the row path.
    fn batch(&mut self, batch: &dyn Batch) -> Result<bool> {
        let Some(native) = &self.native else {
            return Ok(false);
        };
        let Some(choice) = native::choose(native, batch, &self.layout)? else {
            self.given_up = true;
            return Ok(false);
        };
        self.given_up = false;
        let mut rows = choice.chosen;
        if !choice.unsure.is_empty() {
            let (test, layout) = (&mut self.test, &self.layout);
            let mut failure = None;
            for row in choice.unsure {
                let mut passed = false;
                let tested = batch.visit(row as usize, &mut |record| {
                    passed = test(Row { layout, record })?;
                    Ok(())
                });
                match tested {
                    Ok(()) if passed => rows.push(row),
                    Ok(()) => {}
                    Err(error) => {
                        failure = Some((row, error));
                        break;
                    }
                }
            }
            rows.sort_unstable();
            if let Some((failed, error)) = failure {
                for row in rows.iter().filter(|row| **row < failed) {
                    if self.next.done() {
                        return Ok(true);
                    }
                    batch.push(*row as usize, &mut *self.next)?;
                }
                return match self.next.done() {
                    true => Ok(true),
                    false => Err(error),
                };
            }
        }
        let chosen = picked(batch, &rows);
        if !self.next.batch(&*chosen)? {
            for row in 0..rows.len() {
                if self.next.done() {
                    break;
                }
                chosen.push(row, &mut *self.next)?;
            }
        }
        Ok(true)
    }
}

/// Where an output column of a `Select` gets its value.
pub enum Expr {
    /// A column name, or a path into a column, e.g. `customer.country`.
    Name(String),
    /// A 0-based input position.
    Position(usize),
    /// A position counted from the end of the row, where 1 is the last field.
    FromEnd(usize),
    /// The whole row; see `Row::whole()`.
    Whole,
    /// The row as one value; see `Row::fields()`.
    Fields,
    Compute(Compute),
    /// A `Compute` with what it works out, where that is native; see `native.rs`.
    Native(native::Expr, Compute),
    /// The value of the `Expr` for a row that passes the test, and null for any other
    /// row. Without an `Expr` the value is true. An aggregate skips nulls, so this is
    /// how one takes in only some rows.
    Filtered(Test, Option<Box<Expr>>),
    /// The input columns a pattern chooses, which a stage that takes them replaces with
    /// plain columns when it starts; see `matching::expand()`.
    Matching(Rc<Matcher>),
}

impl Expanding for Column {
    fn pattern(&self) -> Option<(&Matcher, bool)> {
        match &self.expr {
            Expr::Matching(matcher) => Some((matcher, false)),
            _ => None,
        }
    }

    fn plain(&self) -> Option<&Expr> {
        Some(&self.expr)
    }

    fn chosen(&self, position: usize, name: String) -> Self {
        Column {
            name: Some(name),
            expr: Expr::Position(position),
        }
    }
}

pub struct Column {
    /// The output name. When `None`, the column keeps the name it has in the input.
    pub name: Option<String>,
    pub expr: Expr,
}

/// Builds each output row from the listed columns of the input row.
pub struct Select {
    columns: Vec<Column>,
    readers: Vec<Reader>,
    layout: Layout,
    /// The columns of each row in order, when they are worked out for each row, as for
    /// a pattern on records that name their own fields. A row is then passed on as an
    /// object.
    shape: Option<RowShape>,
    next: Box<dyn Stage>,
}

/// The columns of a `Select` that are worked out for each row.
struct RowShape {
    parts: Vec<Part>,
    /// The fields the select reads by name, which no pattern chooses.
    named: HashSet<String>,
}

enum Part {
    /// The reader at this place in `readers`, with the name of its column.
    Read(usize, String),
    Pattern(Rc<Matcher>),
}

/// Reads the value of an `Expr` from each row of a stream.
pub struct Reader(Source);

/// An `Expr` with its name resolved against the input layout.
enum Source {
    Position(usize),
    FromEnd(usize),
    Whole,
    Fields,
    Path(Path),
    Compute(Compute),
    Native(native::Expr, Compute),
    Filtered(Test, Option<Box<Reader>>),
}

/// A value inside a record: the field at `head`, then `rest` followed into it.
struct Path {
    /// The text of the whole path, for a stream whose records name their own fields.
    /// A field with exactly this name wins, e.g. the key `"a.b"` over `b` inside `a`.
    whole: Option<String>,
    head: Head,
    rest: Vec<Step>,
}

enum Head {
    Position(usize),
    Field(String),
}

impl Path {
    fn read<'a>(&self, record: &'a dyn Record) -> Value<'a> {
        if let Some(value) = self.whole.as_ref().and_then(|whole| record.field(whole)) {
            return value;
        }
        let head = match &self.head {
            Head::Position(position) => record.get(*position),
            Head::Field(name) => record.field(name).unwrap_or(Value::Null),
        };
        path::walk(head, &self.rest)
    }
}

impl Select {
    pub fn new(columns: Vec<Column>, next: Box<dyn Stage>) -> Self {
        Select {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            shape: None,
            next,
        }
    }
}

/// Resolves the column reference `name` against `layout`. Returns where its value comes
/// from and the name the output column takes from it, which for a path is its last key,
/// e.g. `country` for `customer.country`.
///
/// A name that matches a column exactly is that column, and is only read as a path
/// if there is no such column.
fn resolve(name: String, layout: &Layout) -> Result<(Source, Option<String>)> {
    if let Some(position) = layout.position(&name) {
        return Ok((Source::Position(position), Some(name)));
    }
    let position = name.strip_prefix("r[").and_then(|rest| rest.strip_suffix(']'));
    if let Some(position) = position.filter(|position| position.parse::<u32>().is_ok()) {
        if !layout.names_in_records() && layout.position("r").is_none() {
            bail!("select: a field is chosen by its position as a number, {position} and not \"{name}\"");
        }
    }
    let mut steps = path::parse(&name).with_context(|| format!("select: bad column \"{name}\""))?;
    let last_key = steps.iter().rev().find_map(|step| match step {
        Step::Key(key) => Some(key.clone()),
        Step::Index(_) => None,
    });
    let head = match steps.remove(0) {
        Step::Key(key) if layout.names_in_records() => Head::Field(key),
        Step::Key(key) => match layout.position(&key) {
            Some(position) => Head::Position(position),
            None => bail!("select: no column named \"{key}\"; {}", describe(layout)),
        },
        Step::Index(index) if index >= 0 => Head::Position(index as usize),
        Step::Index(_) => bail!("select: \"{name}\" must start with a column"),
    };
    let whole = (layout.names_in_records() && !steps.is_empty()).then_some(name);
    Ok((
        Source::Path(Path {
            whole,
            head,
            rest: steps,
        }),
        last_key,
    ))
}

impl Reader {
    /// What this reads, where hawk can work it out from columns; see `native.rs`.
    pub fn native(&self) -> Option<&native::Expr> {
        match &self.0 {
            Source::Native(native, _) => Some(native),
            _ => None,
        }
    }

    /// The field this reads as it is, if it reads one field of a record that names its
    /// own fields.
    pub fn field(&self) -> Option<&str> {
        match &self.0 {
            Source::Path(Path {
                whole: None,
                head: Head::Field(name),
                rest,
            }) if rest.is_empty() => Some(name),
            _ => None,
        }
    }

    /// How a thread works out this column, if it can.
    pub fn projection(&self) -> Option<Projection> {
        match (&self.0, self.field()) {
            (Source::Position(position), _) => Some(Projection::Position(*position)),
            (_, Some(field)) => Some(Projection::Field(field.to_string())),
            (Source::Native(native, _), _) => Some(Projection::Native(native.clone())),
            _ => None,
        }
    }

    /// The position of the column this reads, if it reads one column as it is.
    pub fn position(&self) -> Option<usize> {
        match &self.0 {
            Source::Position(position) => Some(*position),
            _ => None,
        }
    }

    /// Resolves `expr` against `layout`, so that a bad column reference fails before any
    /// row is read. Also returns the name the column has in the input, if it has one.
    pub fn new(expr: Expr, layout: &Layout) -> Result<(Reader, Option<String>)> {
        let (source, name) = match expr {
            Expr::Name(name) => resolve(name, layout)?,
            Expr::Position(position) => {
                // Without known columns the width is not known, and a row that is
                // too short gives a null.
                if layout.columns().is_some_and(|columns| position >= columns.len()) {
                    bail!("select: no column {}; {}", position + 1, describe(layout));
                }
                (Source::Position(position), layout.name(position).map(str::to_string))
            }
            // With known columns the position is fixed, and the column keeps its name.
            Expr::FromEnd(back) => match layout.columns().map(<[_]>::len) {
                Some(width) if back > width => bail!("select: no column -{back}; {}", describe(layout)),
                Some(width) => (
                    Source::Position(width - back),
                    layout.name(width - back).map(str::to_string),
                ),
                None => (Source::FromEnd(back), None),
            },
            Expr::Whole => (Source::Whole, None),
            Expr::Fields => (Source::Fields, None),
            Expr::Filtered(test, None) => (Source::Filtered(test, None), None),
            Expr::Filtered(test, Some(expr)) => {
                let (reader, name) = Reader::new(*expr, layout)?;
                (Source::Filtered(test, Some(Box::new(reader))), name)
            }
            Expr::Compute(compute) => (Source::Compute(compute), None),
            Expr::Native(native, compute) => (Source::Native(native, compute), None),
            Expr::Matching(_) => bail!("matching() chooses columns for select, drop, unpivot, sort and the aggregates of a select, and is not allowed here"),
        };
        Ok((Reader(source), name))
    }

    pub fn read<'a>(&mut self, row: Row<'a>) -> Result<Value<'a>> {
        Ok(match &mut self.0 {
            Source::Position(position) => row.record.get(*position),
            Source::FromEnd(back) => match row.record.len().checked_sub(*back) {
                Some(position) => row.record.get(position),
                None => Value::Null,
            },
            Source::Whole => row.whole(),
            Source::Fields => row.fields(),
            Source::Filtered(test, reader) => match (test(row)?, reader) {
                (false, _) => Value::Null,
                (true, None) => Value::Bool(true),
                (true, Some(reader)) => reader.read(row)?,
            },
            Source::Path(path) => path.read(row.record),
            Source::Native(native, compute) => match native::value(native, row) {
                Some(value) => value,
                None => compute(row)?,
            },
            Source::Compute(compute) => compute(row)?,
        })
    }
}

impl Stage for Select {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        let columns = std::mem::take(&mut self.columns);
        let patterned = columns.iter().any(|column| column.pattern().is_some());
        if patterned && layout.names_in_records() {
            let mut shape = RowShape {
                parts: Vec::new(),
                named: HashSet::new(),
            };
            for column in columns {
                if let Expr::Matching(matcher) = column.expr {
                    shape.parts.push(Part::Pattern(matcher));
                    continue;
                }
                let (reader, inherited) = Reader::new(column.expr, layout)?;
                if let Some(field) = reader.field() {
                    shape.named.insert(field.to_string());
                }
                let name = column.name.or(inherited).unwrap_or_default();
                shape.parts.push(Part::Read(self.readers.len(), name));
                self.readers.push(reader);
            }
            self.shape = Some(shape);
            return self.next.start(&Layout::in_records());
        }
        let mut names = Vec::new();
        for column in expand(columns, layout, "select")? {
            let (reader, inherited) = Reader::new(column.expr, layout)?;
            names.push(column.name.or(inherited));
            self.readers.push(reader);
        }
        self.next.start(&Layout::new(names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        if let Some(shape) = &self.shape {
            let mut fields = Vec::new();
            // The places of the fields that a pattern chose, which a later one passes over.
            let mut chosen = HashSet::new();
            for part in &shape.parts {
                match part {
                    Part::Read(reader, name) => fields.push((name.clone(), self.readers[*reader].read(row)?.owned())),
                    Part::Pattern(matcher) => {
                        for position in 0..record.len() {
                            let Some(name) = record.name(position) else {
                                continue;
                            };
                            if shape.named.contains(name) || chosen.contains(&position) {
                                continue;
                            }
                            if let Some(renamed) = matcher.renamed(name)? {
                                chosen.insert(position);
                                fields.push((renamed, record.get(position).owned()));
                            }
                        }
                    }
                }
            }
            return self.next.push(&Value::Object(Cow::Owned(fields)));
        }
        let mut values = Vec::with_capacity(self.readers.len());
        for reader in &mut self.readers {
            values.push(reader.read(row)?);
        }
        self.next.push(&values)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }

    /// Passes over a run by what the next stage says of it, if every column is one of the
    /// input as it is. Working out any other could fail.
    fn skips(&self, summary: &dyn Summary) -> bool {
        let places = self.readers.iter().map(Reader::position).collect::<Option<Vec<_>>>();
        match places.filter(|_| self.shape.is_none()) {
            Some(places) => self.next.skips(&Moved { summary, places }),
            None => false,
        }
    }

    fn wanted(&self) -> Option<Wanted> {
        let Wanted { places, keys } = self.next.wanted().filter(|_| self.shape.is_none())?;
        let place = |place: &usize| self.readers.get(*place)?.position();
        Some(Wanted {
            places: places.iter().map(place).collect::<Option<_>>()?,
            keys,
        })
    }

    fn batches(&self) -> bool {
        let known = |reader: &Reader| reader.position().is_some() || reader.native().is_some();
        self.shape.is_none() && self.next.batches() && self.readers.iter().all(known)
    }

    /// Takes a batch that the next stage takes, when every column is one of the input or a
    /// native expression that is sure of every row.
    fn batch(&mut self, batch: &dyn Batch) -> Result<bool> {
        if !self.batches() {
            return Ok(false);
        }
        let mut columns = Vec::with_capacity(self.readers.len());
        for reader in &self.readers {
            columns.push(match (reader.position(), reader.native()) {
                (Some(position), _) => Selected::Column(position),
                (None, Some(native)) => match native::evaluate(native, batch, &self.layout)? {
                    Some(evaluated) if evaluated.unsure.is_none() => Selected::Worked(evaluated),
                    _ => return Ok(false),
                },
                (None, None) => return Ok(false),
            });
        }
        self.next.batch(&Projected { batch, columns })
    }

    /// NOTE: only the `where`s before a `select` are worked out on threads, and a
    /// `sort` after it, whose keys are of the columns it makes, is not.
    fn compiled(&self) -> Option<Compiled> {
        let mut compiled = self.next.compiled()?;
        if compiled.columns.is_some() || !compiled.tests.is_empty() || compiled.keys.is_some() || self.shape.is_some() {
            return None;
        }
        compiled.columns = Some(self.readers.iter().map(Reader::projection).collect::<Option<_>>()?);
        Some(compiled)
    }

    fn write(&mut self, written: Written) -> Result<()> {
        self.next.write(written)
    }
}

/// A summary of the rows that a `Select` makes, from that of its input.
struct Moved<'a> {
    summary: &'a dyn Summary,
    /// The position in the input of each column.
    places: Vec<usize>,
}

impl Summary for Moved<'_> {
    fn column(&self, position: usize) -> Option<Known> {
        self.summary.column(*self.places.get(position)?)
    }
}

/// A column of a `Projected`.
enum Selected<'a> {
    /// The column of the input at this position.
    Column(usize),
    /// The values of an expression, none of them unsure.
    Worked(native::Evaluated<'a>),
}

/// The rows that a `Select` makes of a batch.
struct Projected<'a> {
    batch: &'a dyn Batch,
    columns: Vec<Selected<'a>>,
}

impl Batch for Projected<'_> {
    fn rows(&self) -> usize {
        self.batch.rows()
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        match &self.columns[position] {
            Selected::Column(position) => self.batch.column(*position),
            Selected::Worked(evaluated) if evaluated.nulls.is_none() => Ok(evaluated.vector.slice()),
            Selected::Worked(evaluated) => Ok(Slice::Other(Box::new(|row| evaluated.value(row)))),
        }
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        match self.columns.get(position) {
            Some(Selected::Column(position)) => self.batch.value(*position, row),
            Some(Selected::Worked(evaluated)) => evaluated.value(row),
            None => Value::Null,
        }
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        match &self.columns[position] {
            Selected::Column(position) => self.batch.is_null(*position, row),
            Selected::Worked(_) => self.value(position, row) == Value::Null,
        }
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        match &self.columns[position] {
            Selected::Column(position) => self.batch.nulls(*position),
            Selected::Worked(evaluated) => evaluated.nulls.clone(),
        }
    }

    /// NOTE: the row of the input is visited, as that is what a batch moves the number of the
    /// current row by.
    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        self.visit(row, &mut |record| stage.push(record))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        self.batch.visit(row, &mut |_| f(&ProjectedRow { of: self, row }))
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        match &self.columns[position] {
            Selected::Column(position) => self.batch.codes(*position),
            Selected::Worked(_) => None,
        }
    }
}

struct ProjectedRow<'a> {
    of: &'a Projected<'a>,
    row: usize,
}

impl Record for ProjectedRow<'_> {
    fn len(&self) -> usize {
        self.of.columns.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.of.value(position, self.row)
    }
}

/// Makes text of the values read from a row.
pub type Render = Box<dyn FnMut(&[Value<'_>]) -> Result<String>>;

/// Turns each row into one value of text, for `format()`. With `render`, the text is
/// made of the values of `columns`. Without, it is the row as text output writes it:
/// the line it was read as, or its values with a space between them.
pub struct Format {
    columns: Vec<Expr>,
    readers: Vec<Reader>,
    render: Option<Render>,
    layout: Layout,
    next: Box<dyn Stage>,
}

impl Format {
    pub fn new(columns: Vec<Expr>, render: Option<Render>, next: Box<dyn Stage>) -> Self {
        Format {
            columns,
            readers: Vec::new(),
            render,
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Format {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for column in std::mem::take(&mut self.columns) {
            self.readers.push(Reader::new(column, layout)?.0);
        }
        self.layout = layout.clone();
        self.next.start(&Layout::new(vec![None]))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let text = match (&mut self.render, record.line()) {
            (Some(render), _) => {
                let mut values = Vec::with_capacity(self.readers.len());
                for reader in &mut self.readers {
                    values.push(reader.read(row)?);
                }
                render(&values)?
            }
            (None, Some(line)) => line.to_string(),
            (None, None) => {
                let values: Vec<Value> = (0..record.len()).map(|position| record.get(position)).collect();
                values.iter().map(Value::text).collect::<Vec<_>>().join(" ")
            }
        };
        self.next.push(&vec![Value::Str(Cow::Owned(text))])
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

/// Notes the layout of the stream passing through it for a `Spread` further on.
pub struct Mark {
    layout: Rc<RefCell<Layout>>,
    next: Box<dyn Stage>,
}

impl Mark {
    pub fn new(layout: Rc<RefCell<Layout>>, next: Box<dyn Stage>) -> Self {
        Mark { layout, next }
    }
}

impl Stage for Mark {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        *self.layout.borrow_mut() = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

const UNNAMED: &str = "where: the rows have no column names, so a condition on them takes no columns of its own";

fn taken(name: &str) -> String {
    format!("where: the rows already have a column \"{name}\"; give the condition's column another name")
}

/// Gives each row of a stream more columns, for `update { total = ... }`. A record it
/// is pushed holds a row of the stream as `Row::fields()` gives it, and then the value
/// of each added column. A column whose name the row already has replaces that one in
/// place, and any other is added after the last.
///
/// NOTE: the stream it adds to has to pass through a `Mark` that shares `original`
/// before it reaches the stage that builds these records.
pub struct Spread {
    original: Rc<RefCell<Layout>>,
    added: Vec<String>,
    /// Where each added column goes in the output row, when the columns are the same
    /// for every row, and the number of columns of the output.
    places: Option<(Vec<usize>, usize)>,
    /// Whether the added columns must be new to the rows, so that a `Drop` of their
    /// names gives back the rows as they were.
    fresh: bool,
    next: Box<dyn Stage>,
}

impl Spread {
    pub fn new(original: Rc<RefCell<Layout>>, fresh: bool, next: Box<dyn Stage>) -> Self {
        Spread {
            original,
            fresh,
            added: Vec::new(),
            places: None,
            next,
        }
    }
}

impl Stage for Spread {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let added = layout.columns().unwrap_or_default().iter().skip(1);
        self.added = added.map(|name| name.clone().unwrap_or_default()).collect();
        let original = self.original.borrow().clone();
        let Some(columns) = original.columns() else {
            ensure!(!self.fresh || original.names_in_records(), UNNAMED);
            return self.next.start(&original);
        };
        let mut columns = columns.to_vec();
        let mut places = Vec::new();
        for name in &self.added {
            ensure!(!self.fresh || original.position(name).is_none(), taken(name));
            places.push(original.position(name).unwrap_or(columns.len()));
            if original.position(name).is_none() {
                columns.push(Some(name.clone()));
            }
        }
        self.places = Some((places, columns.len()));
        self.next.start(&Layout::new(columns))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = record.get(0);
        let added = (0..self.added.len()).map(|position| record.get(position + 1));
        match (&self.places, row) {
            (Some((places, width)), row) => {
                let mut values: Vec<Value> = (0..*width).map(|position| row.get(position)).collect();
                for (place, value) in places.iter().zip(added) {
                    values[*place] = value;
                }
                self.next.push(&values)
            }
            (None, Value::Object(fields)) => {
                let mut fields = fields.into_owned();
                for (name, value) in self.added.iter().zip(added) {
                    match fields.iter_mut().find(|(field, _)| field == name) {
                        Some(_) if self.fresh => bail!(taken(name)),
                        Some((_, field)) => *field = value.owned(),
                        None => fields.push((name.clone(), value.owned())),
                    }
                }
                self.next.push(&Value::Object(Cow::Owned(fields)))
            }
            (None, row) => {
                ensure!(!self.fresh, UNNAMED);
                let mut values: Vec<Value> = (0..row.len()).map(|position| row.get(position)).collect();
                values.extend(added);
                self.next.push(&values)
            }
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

/// A column for `Drop` to leave out: a name, a 0-based position, or the columns a
/// pattern chooses.
pub enum Dropped {
    Name(String),
    Position(usize),
    Matching(Rc<Matcher>),
}

/// Passes on each row without some of its columns.
pub struct Drop {
    columns: Vec<Dropped>,
    /// The positions left out, when the names are not in the records.
    positions: Vec<usize>,
    layout: Layout,
    next: Box<dyn Stage>,
}

impl Drop {
    pub fn new(columns: Vec<Dropped>, next: Box<dyn Stage>) -> Self {
        Drop {
            columns,
            positions: Vec::new(),
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Drop {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        if layout.names_in_records() {
            return self.next.start(layout);
        }
        for column in &self.columns {
            match column {
                Dropped::Position(position) => self.positions.push(*position),
                Dropped::Name(name) => self.positions.push(
                    layout
                        .position(name)
                        .with_context(|| format!("drop: no column named \"{name}\"; {}", describe(layout)))?,
                ),
                Dropped::Matching(matcher) => {
                    for (position, name) in layout.columns().unwrap_or_default().iter().enumerate() {
                        if let Some(name) = name {
                            if matcher.renamed(name)?.is_some() {
                                self.positions.push(position);
                            }
                        }
                    }
                }
            }
        }
        match layout.columns() {
            None => self.next.start(layout),
            Some(columns) => {
                let kept = columns
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| !self.positions.contains(position));
                self.next
                    .start(&Layout::new(kept.map(|(_, name)| name.clone()).collect()))
            }
        }
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let dropped = |position: usize| -> Result<bool> {
            if !self.layout.names_in_records() {
                return Ok(self.positions.contains(&position));
            }
            for column in &self.columns {
                let dropped = match (column, row.name(position)) {
                    (Dropped::Position(dropped), _) => *dropped == position,
                    (Dropped::Name(dropped), name) => name == Some(dropped),
                    (Dropped::Matching(matcher), Some(name)) => matcher.renamed(name)?.is_some(),
                    (Dropped::Matching(_), None) => false,
                };
                if dropped {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let mut kept = Vec::with_capacity(record.len());
        for position in 0..record.len() {
            if !dropped(position)? {
                kept.push(position);
            }
        }
        let kept = kept.into_iter();
        match record.named() {
            false => self
                .next
                .push(&kept.map(|position| record.get(position)).collect::<Vec<_>>()),
            true => {
                let field = |position: usize| {
                    let name = record.name(position).unwrap_or_default().to_string();
                    (name, record.get(position).owned())
                };
                self.next.push(&Value::Object(Cow::Owned(kept.map(field).collect())))
            }
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

fn describe(layout: &Layout) -> String {
    match layout.columns() {
        None => "the input has no header".to_string(),
        Some(columns) => {
            let names: Vec<&str> = columns.iter().map(|name| name.as_deref().unwrap_or("?")).collect();
            format!("the input has {} columns: {}", names.len(), names.join(", "))
        }
    }
}

/// One rule of a `Match`.
pub struct Rule {
    /// The rows the rule takes. When `None`, it takes every row.
    pub test: Option<Test>,
    pub output: Output,
}

/// What a `Rule` does with a row it takes.
pub enum Output {
    /// Passes the row on unchanged.
    Same,
    /// Builds a row from these columns, as a `Select` does.
    Columns(Vec<Column>),
    Action(Action),
}

/// Decides what happens to a row. Rows added to the list it is given are passed on
/// before the row itself.
pub type Action = Box<dyn FnMut(Row<'_>, &mut Vec<Value<'static>>) -> Result<Acted>>;

/// What an `Action` decided for one row.
pub enum Acted {
    Drop,
    /// Pass the row on unchanged.
    Same,
    /// Pass on this object or array in place of the row.
    Row(Value<'static>),
}

/// Gives each row to the first rule whose test it passes, or with `all` to every rule
/// whose test it passes, and passes on what the rules produce as one stream in input
/// order. A rule without a test takes the rows that no other rule took, and a row that
/// no rule takes is dropped.
pub struct Match {
    all: bool,
    /// Whether a rule runs an action, which is run for every row for its effects, so
    /// that the input is read to its end.
    acts: bool,
    /// Each rule's test, with the stage that produces its output and ends in a `Relay`.
    rules: Vec<(Option<Test>, Box<dyn Stage>)>,
    layout: Layout,
    merge: Rc<Merge>,
}

/// What the rules of a `Match` share: the stage after it, and what `Match::start()`
/// learns about their outputs.
struct Merge {
    next: RefCell<Box<dyn Stage>>,
    /// The output layout of each rule, in rule order.
    layouts: RefCell<Vec<Layout>>,
    /// How the rules' rows become rows of the stream after the `Match`.
    shape: RefCell<Shape>,
}

/// For each column of a `Shape::Union` output, its position in one rule's output.
type Positions = Vec<Option<usize>>;

enum Shape {
    /// Every rule has the same output layout, and rows are passed on as they are.
    Same,
    /// The rules name all their columns but differ. The output has every column of every
    /// rule, e.g. `id, qty` and `id, price` give `id, qty, price`. For each rule, in rule
    /// order, this holds the rule's position for each output column, if it has one.
    Union(Vec<Positions>),
    /// Any other case. The output is a stream whose records name their own fields.
    Mixed,
}

/// The last stage of a rule, which pushes the rule's rows into the stage after the
/// `Match`.
struct Relay {
    merge: Rc<Merge>,
    /// The rule's place in `Merge::layouts`.
    rule: usize,
    /// The names of the columns of the rule's output; see `names()`.
    names: Option<Vec<String>>,
}

impl Match {
    pub fn new(rules: Vec<Rule>, all: bool, next: Box<dyn Stage>) -> Self {
        let merge = Rc::new(Merge {
            next: RefCell::new(next),
            layouts: RefCell::new(Vec::new()),
            shape: RefCell::new(Shape::Same),
        });
        let relay = || -> Box<dyn Stage> {
            Box::new(Relay {
                merge: merge.clone(),
                rule: 0,
                names: None,
            })
        };
        let acts = rules.iter().any(|rule| matches!(rule.output, Output::Action(_)));
        let rules = rules
            .into_iter()
            .map(|rule| {
                let stage: Box<dyn Stage> = match rule.output {
                    Output::Same => relay(),
                    Output::Columns(columns) => Box::new(Select::new(columns, relay())),
                    Output::Action(action) => Box::new(Act::new(action, relay())),
                };
                (rule.test, stage)
            })
            .collect();
        Match {
            all,
            acts,
            rules,
            layout: Layout::unknown(),
            merge,
        }
    }
}

impl Stage for Match {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        for (_, stage) in &mut self.rules {
            stage.start(layout)?;
        }
        let layouts = self.merge.layouts.borrow();
        let shapes = || layouts.iter().filter_map(names).collect();
        let (shape, layout) = match layouts.first() {
            Some(first) if layouts.iter().all(|layout| layout == first) => (Shape::Same, first.clone()),
            _ => match union(&layouts) {
                Some((names, positions)) => (Shape::Union(positions), Layout::named(names).with_shapes(shapes())),
                None => (Shape::Mixed, Layout::in_records().with_shapes(shapes())),
            },
        };
        *self.merge.shape.borrow_mut() = shape;
        self.merge.next.borrow_mut().start(&layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut taken = false;
        for (test, stage) in &mut self.rules {
            let takes = match test {
                Some(test) => test(row)?,
                None => !taken,
            };
            if takes {
                stage.push(record)?;
                taken = true;
                if !self.all {
                    break;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.merge.next.borrow_mut().finish()
    }

    fn done(&self) -> bool {
        !self.acts && self.merge.next.borrow().done()
    }
}

/// The distinct column names of `layouts` in the order they first appear, with the
/// position of each in every layout. `None` if any layout has no columns or an unnamed
/// one.
fn union(layouts: &[Layout]) -> Option<(Vec<String>, Vec<Positions>)> {
    let mut names: Vec<String> = Vec::new();
    for layout in layouts {
        for name in layout.columns()? {
            let name = name.as_ref()?;
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    let positions = |layout: &Layout| names.iter().map(|name| layout.position(name)).collect();
    let positions = layouts.iter().map(positions).collect();
    Some((names, positions))
}

impl Stage for Relay {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = names(layout);
        let mut layouts = self.merge.layouts.borrow_mut();
        self.rule = layouts.len();
        layouts.push(layout.clone());
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let mut next = self.merge.next.borrow_mut();
        match (&*self.merge.shape.borrow(), &self.names) {
            (Shape::Union(positions), _) => {
                let field = |position: &Option<usize>| position.map_or(Value::Null, |position| record.get(position));
                next.push(&positions[self.rule].iter().map(field).collect::<Vec<_>>())
            }
            (Shape::Mixed, Some(names)) => next.push(&Named { names, record }),
            _ => next.push(record),
        }
    }

    /// The `Match` finishes the stage after it, once for all its rules.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// The name of each column of `layout`, if any of them is named. An unnamed column has
/// its 1-based position as its name.
pub fn names(layout: &Layout) -> Option<Vec<String>> {
    let name = |(position, name): (usize, &Option<String>)| name.clone().unwrap_or((position + 1).to_string());
    let columns = layout.columns().filter(|columns| columns.iter().any(Option::is_some))?;
    Some(columns.iter().enumerate().map(name).collect())
}

/// Runs an action on each row, and passes on what it gives. Its output is a stream whose
/// records name their own fields.
pub struct Act {
    action: Action,
    layout: Layout,
    /// The names that a row passed on unchanged is given; see `names()`.
    names: Option<Vec<String>>,
    next: Box<dyn Stage>,
}

impl Act {
    pub fn new(action: Action, next: Box<dyn Stage>) -> Self {
        Act {
            action,
            layout: Layout::unknown(),
            names: None,
            next,
        }
    }
}

impl Stage for Act {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.names = names(layout);
        self.next.start(&Layout::in_records())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut emitted = Vec::new();
        let acted = (self.action)(row, &mut emitted)?;
        for row in &emitted {
            self.next.push(row)?;
        }
        match (acted, &self.names) {
            (Acted::Drop, _) => Ok(()),
            (Acted::Same, Some(names)) => self.next.push(&Named { names, record }),
            (Acted::Same, None) => self.next.push(record),
            (Acted::Row(row), _) => self.next.push(&row),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// A positional record with the names of its fields attached.
pub struct Named<'a> {
    pub names: &'a [String],
    pub record: &'a dyn Record,
}

impl Record for Named<'_> {
    fn len(&self) -> usize {
        self.names.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.record.get(position)
    }

    fn named(&self) -> bool {
        true
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.names.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self.names.iter().position(|field| field == name)?;
        Some(self.record.get(position))
    }
}

/// Called with the layout of a stream before its first row.
pub type Start = Box<dyn FnMut(&Layout) -> Result<()>>;

/// Runs `begin` once, before the first row, and passes every row on unchanged.
pub struct Begin {
    begin: Start,
    next: Box<dyn Stage>,
}

impl Begin {
    pub fn new(begin: Start, next: Box<dyn Stage>) -> Self {
        Begin { begin, next }
    }
}

impl Stage for Begin {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        (self.begin)(layout)?;
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

/// Fills a list with rows to add at the end of a stream.
pub type End = Box<dyn FnMut(&mut Vec<Value<'static>>) -> Result<()>>;

/// Passes every row on, then the rows that `end` gives once the input is over. Its
/// output is a stream whose records name their own fields.
pub struct Finish {
    end: End,
    /// The names that a row passed on is given; see `names()`.
    names: Option<Vec<String>>,
    next: Box<dyn Stage>,
}

impl Finish {
    pub fn new(end: End, next: Box<dyn Stage>) -> Self {
        Finish { end, names: None, next }
    }
}

impl Stage for Finish {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = names(layout);
        self.next.start(&Layout::in_records())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        match &self.names {
            Some(names) => self.next.push(&Named { names, record }),
            None => self.next.push(record),
        }
    }

    fn finish(&mut self) -> Result<()> {
        let mut rows = Vec::new();
        (self.end)(&mut rows)?;
        for row in &rows {
            self.next.push(row)?;
        }
        self.next.finish()
    }
}

/// Passes rows on until one passes `test`, then drops that row and the rest of its
/// input. Rows are passed on again from the start of the next input.
pub struct Stop {
    test: Test,
    cursor: Rc<Cursor>,
    /// `Cursor::entered()` of the input that is being dropped, if one is.
    stopped: Option<u64>,
    layout: Layout,
    next: Box<dyn Stage>,
}

impl Stop {
    pub fn new(test: Test, cursor: Rc<Cursor>, next: Box<dyn Stage>) -> Self {
        Stop {
            test,
            cursor,
            stopped: None,
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Stop {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let input = self.cursor.entered();
        if self.stopped == Some(input) {
            return Ok(());
        }
        let row = Row {
            layout: &self.layout,
            record,
        };
        if (self.test)(row)? {
            self.stopped = Some(input);
            return Ok(());
        }
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

/// Passes on rows that have exactly the columns `names`, in that order, and fails on any
/// other row. Rows without names of their own must have that many fields, and are given
/// the names.
pub struct Expect {
    names: Vec<String>,
    check: Check,
    /// The number of rows pushed so far, for error messages.
    rows: usize,
    next: Box<dyn Stage>,
}

/// How `Expect` handles a row, decided by the input layout.
enum Check {
    /// The layout has the expected names. Holds the input position of each.
    Reorder(Vec<usize>),
    /// The rows have no names: each must have as many fields as there are names.
    Width,
    /// Each record names its own fields and is checked against the names.
    Records,
}

impl Expect {
    pub fn new(names: Vec<String>, next: Box<dyn Stage>) -> Self {
        Expect {
            names,
            check: Check::Width,
            rows: 0,
            next,
        }
    }

    /// Fails unless `found` is the expected names in some order.
    fn compare(&self, found: &[&str]) -> Result<()> {
        let problem = match self.names.iter().find(|name| !found.contains(&name.as_str())) {
            Some(missing) => format!("no column \"{missing}\""),
            None => match found
                .iter()
                .find(|name| !self.names.iter().any(|expected| expected == *name))
            {
                Some(extra) => format!("unexpected column \"{extra}\""),
                None => return Ok(()),
            },
        };
        bail!("{problem} in a row with the columns {}", found.join(", "))
    }
}

impl Stage for Expect {
    /// Columns that are known here are checked now, so that a `match` rule or a `select`
    /// with the wrong columns fails before any row is read.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for shape in layout.shapes() {
            let shape: Vec<&str> = shape.iter().map(String::as_str).collect();
            self.compare(&shape).context("expect")?;
        }
        self.check = match (names(layout), layout.columns()) {
            (Some(found), _) => {
                let found: Vec<&str> = found.iter().map(String::as_str).collect();
                self.compare(&found).context("expect")?;
                let position = |name: &String| found.iter().position(|column| column == name);
                Check::Reorder(self.names.iter().filter_map(position).collect())
            }
            (None, Some(columns)) if columns.len() != self.names.len() => {
                bail!(
                    "expect: the input has {} columns, expected {}",
                    columns.len(),
                    self.names.len()
                )
            }
            (None, None) if layout.names_in_records() => Check::Records,
            (None, _) => Check::Width,
        };
        self.next.start(&Layout::named(&self.names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.rows += 1;
        let row = || format!("expect: row {}", self.rows);
        match &self.check {
            Check::Reorder(positions) => {
                let values: Vec<Value> = positions.iter().map(|position| record.get(*position)).collect();
                self.next.push(&values)
            }
            Check::Records if record.named() => {
                let values: Option<Vec<Value>> = self.names.iter().map(|name| record.field(name)).collect();
                match values.filter(|values| values.len() == record.len()) {
                    Some(values) => self.next.push(&values),
                    None => {
                        let found: Vec<&str> = (0..record.len()).filter_map(|position| record.name(position)).collect();
                        self.compare(&found).with_context(row)?;
                        bail!("{}: a column appears twice", row())
                    }
                }
            }
            Check::Records | Check::Width if record.len() != self.names.len() => {
                bail!("{}: {} fields, expected {}", row(), record.len(), self.names.len())
            }
            Check::Records | Check::Width => self.next.push(record),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.next.done()
    }
}

/// Pushes every row into each of `stages`, for a stream that is used more than once.
pub struct Fanout {
    stages: Vec<Box<dyn Stage>>,
}

impl Fanout {
    pub fn new(stages: Vec<Box<dyn Stage>>) -> Self {
        Fanout { stages }
    }
}

impl Stage for Fanout {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.start(layout))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.push(record))
    }

    fn finish(&mut self) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.finish())
    }

    fn done(&self) -> bool {
        self.stages.iter().all(|stage| stage.done())
    }

    /// NOTE: a batch is not offered on, as each stage taking it whole in turn would
    /// change the order in which their rows reach standard output.
    fn skips(&self, summary: &dyn Summary) -> bool {
        self.stages.iter().all(|stage| stage.skips(summary))
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::decimal::Decimal;
    use crate::scalar::Scalar;
    use proptest::prelude::*;

    pub type Rows = Vec<Vec<Value<'static>>>;

    /// How `give()` gives rows to a stage.
    #[derive(Clone, Copy, Debug)]
    pub enum Given {
        Pushed,
        Batched,
        /// In batches that a `Select` makes.
        Selected,
    }

    fn value() -> impl Strategy<Value = Value<'static>> {
        let decimal = |mantissa: i64, scale| Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa.into(), scale)));
        prop_oneof![
            8 => (0i64..12).prop_map(Value::Int),
            1 => prop_oneof![Just(i64::MIN), Just(i64::MAX)].prop_map(Value::Int),
            1 => Just(Value::Null),
            1 => (0i64..120).prop_map(move |mantissa| decimal(mantissa, 1)),
            1 => (0i64..4).prop_map(|value| Value::Float(value as f64 / 2.0)),
            1 => "[ab]{0,2}".prop_map(|text| Value::Str(text.into())),
            1 => (0i64..12).prop_map(|value| Value::Text(value.to_string().into())),
            1 => (1i8..4).prop_map(|day| Value::Scalar(Scalar::Date(jiff::civil::date(2026, 1, day)))),
        ]
    }

    /// A column of rows, most of which have values of one kind.
    fn column(rows: usize) -> impl Strategy<Value = Vec<Value<'static>>> {
        let of = move |one: BoxedStrategy<Value<'static>>| {
            let some = prop_oneof![6 => one.clone(), 1 => Just(Value::Null)];
            prop_oneof![
                proptest::collection::vec(some, rows),
                proptest::collection::vec(one, rows),
            ]
            .boxed()
        };
        prop_oneof![
            4 => of((0i64..12).prop_map(Value::Int).boxed()),
            2 => of(prop_oneof![Just(3i64), Just(i64::MIN), Just(i64::MAX), Just(1 << 40)].prop_map(Value::Int).boxed()),
            2 => of("[ab]{0,2}".prop_map(|text| Value::Str(text.into())).boxed()),
            1 => of((0i64..50).prop_map(|value| Value::Scalar(Scalar::Decimal(Decimal::fit(value.into(), 1)))).boxed()),
            1 => of((1i8..4).prop_map(|day| Value::Scalar(Scalar::Date(jiff::civil::date(2026, 1, day)))).boxed()),
            1 => Just(vec![Value::Null; rows]),
            2 => proptest::collection::vec(value(), rows),
        ]
    }

    /// Up to 40 rows of 3 columns.
    pub fn rows() -> impl Strategy<Value = Rows> {
        (0usize..40).prop_flat_map(|rows| {
            proptest::collection::vec(column(rows), 3).prop_map(move |columns| {
                (0..rows)
                    .map(|row| columns.iter().map(|column| column[row].clone()).collect())
                    .collect()
            })
        })
    }

    /// Gives `rows`, whose columns are called `names`, to `port`.
    pub fn give(rows: &Rows, names: [&str; 3], given: Given, mut port: Box<dyn Stage>) -> Result<()> {
        let layout = Layout::named(names);
        if let Given::Selected = given {
            let plain = |name: &str| Column {
                name: None,
                expr: Expr::Name(name.into()),
            };
            port = Box::new(Select::new(names.map(plain).into(), port));
        }
        port.start(&layout)?;
        if let Given::Pushed = given {
            rows.iter().try_for_each(|row| port.push(row))?;
        } else {
            // Two blocks, so that the second has other bounds and other words. It is small, so
            // that a grouping may have many more groups than it has rows.
            let (first, second) = rows.split_at(rows.len() * 9 / 10);
            for half in [first, second] {
                let mut block = Blocks::default();
                half.iter().for_each(|row| block.push(row).unwrap());
                block.finish().unwrap();
                block.replay_on(&mut *port, &layout, 1)?;
            }
        }
        port.finish()
    }

    /// Gathers its rows, and takes batches if `batches`. It fails on a batch whose parts do
    /// not agree with its rows.
    pub struct Gather {
        pub rows: Rc<RefCell<Vec<Vec<Value<'static>>>>>,
        pub batches: bool,
        pub width: usize,
    }

    impl Gather {
        pub fn new(batches: bool) -> Gather {
            Gather {
                rows: Rc::default(),
                batches,
                width: 0,
            }
        }

        fn row(&self, record: &dyn Record) -> Vec<Value<'static>> {
            (0..self.width).map(|at| record.get(at).infer().owned()).collect()
        }
    }

    /// The values of each row of the column of `batch` at `position`, as `column()` has them.
    fn sliced(batch: &dyn Batch, position: usize) -> Vec<Value<'static>> {
        let decimal = |value: i128, scale: i64| {
            Value::Scalar(crate::scalar::Scalar::Decimal(crate::decimal::Decimal::fit(
                value, scale,
            )))
        };
        let values: Vec<Value<'static>> = match batch.column(position).unwrap() {
            Slice::Int64(values) => values.iter().map(|value| Value::Int(*value)).collect(),
            Slice::Int32(values) => values.iter().map(|value| Value::Int((*value).into())).collect(),
            Slice::Double(values) => values.iter().map(|value| Value::Float(*value)).collect(),
            Slice::Decimal64(values, scale) => values.iter().map(|value| decimal((*value).into(), scale)).collect(),
            Slice::Decimal32(values, scale) => values.iter().map(|value| decimal((*value).into(), scale)).collect(),
            Slice::Decimal128(values, scale) => values.iter().map(|value| decimal(*value, scale)).collect(),
            Slice::Other(value) => return (0..batch.rows()).map(|row| value(row).infer().owned()).collect(),
        };
        let mut values = values.into_iter();
        let all = (0..batch.rows())
            .map(|row| match batch.is_null(position, row) {
                true => Value::Null,
                false => values.next().expect("a value for each row that is not null"),
            })
            .collect();
        assert_eq!(values.next(), None, "more values than rows that are not null");
        all
    }

    impl Stage for Gather {
        fn start(&mut self, layout: &Layout) -> Result<()> {
            self.width = layout.columns().map_or(0, <[_]>::len);
            Ok(())
        }

        fn push(&mut self, record: &dyn Record) -> Result<()> {
            let row = self.row(record);
            self.rows.borrow_mut().push(row);
            Ok(())
        }

        fn finish(&mut self) -> Result<()> {
            Ok(())
        }

        fn batches(&self) -> bool {
            self.batches
        }

        fn batch(&mut self, batch: &dyn Batch) -> Result<bool> {
            if !self.batches {
                return Ok(false);
            }
            let mut rows = Vec::new();
            for row in 0..batch.rows() {
                batch.visit(row, &mut |record| {
                    rows.push(self.row(record));
                    Ok(())
                })?;
            }
            for position in 0..self.width {
                let expected: Vec<Value<'static>> = rows.iter().map(|row| row[position].clone()).collect();
                let each = |value: &dyn Fn(usize) -> Value<'static>| (0..batch.rows()).map(value).collect::<Vec<_>>();
                assert_eq!(expected, each(&|row| batch.value(position, row).infer().owned()));
                assert_eq!(expected, sliced(batch, position));
                if let Some(nulls) = batch.nulls(position) {
                    assert_eq!(
                        expected,
                        each(&|row| match nulls.get(row) {
                            true => Value::Null,
                            false => expected[row].clone(),
                        })
                    );
                    assert_eq!(
                        nulls.count(),
                        expected.iter().filter(|value| **value == Value::Null).count()
                    );
                }
                if let Some(coded) = batch.codes(position) {
                    assert_eq!(
                        expected,
                        each(&|row| match coded.codes[row] {
                            NULL_CODE => Value::Null,
                            code => coded.word(coded.words[code as usize]).infer().owned(),
                        })
                    );
                }
            }
            self.rows.borrow_mut().extend(rows);
            Ok(true)
        }
    }
}

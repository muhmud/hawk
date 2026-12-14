//! Rows held by column, as `snapshot()` holds them, so that a stage that works on
//! columns takes them as a `Batch`.
//!
//! Glossary:
//!   block      up to `BLOCK` rows of the same shape, held column by column, or as
//!              `rows::Rows` when shapes change too often for columns to pay
//!   shape      what rows of a block share: their number of fields, the names of their
//!              fields if they name their own, and whether each has a line
//!   encoding   how one column of one block holds its values, chosen from them as they
//!              arrive, e.g. `Values::Int` for a column of whole numbers
//!   dense      holding a value for each row that is not null, as `Slice` does. A
//!              column with nulls maps each row to its value with `places`
//!   untyped    holding `Value::Text`, as a CSV field is. Such a column is held as
//!              numbers only when each value prints back as the text it was, e.g.
//!              `7` but not `007` or `+7`
//!
//! NOTE: `value()` gives each value as it arrived, and `column()` gives the values a
//! program sees, as `infer()` gives them. A CSV `Batch` gives the same, so a stage
//! treats a block as it treats a chunk of CSV.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Result;

use crate::bits::Bits;
use crate::decimal::{Decimal, MANTISSA};
use crate::record::Record;
use crate::rows::{self, Rows};
use crate::scalar::{Labels, Scalar};
use crate::stage::{Batch, Bounds, Coded, Known, Slice, Stage, Summary, NULL_CODE};
use crate::value::Value;

mod cache;
mod spill;

pub use cache::set_budget;
pub use spill::set_directory;

/// The most rows a block holds.
pub const BLOCK: usize = 65_536;

/// The fewest rows a block of columns ends with when a row of another shape arrives.
/// A block with fewer is held as rows, so that rows whose shapes keep changing do not
/// make many small blocks.
const SMALL: usize = 256;

/// The place in `places` of a null.
const NONE: u32 = u32::MAX;

/// Rows held in blocks, in the order they arrived.
#[derive(Default)]
pub struct Blocks {
    blocks: Vec<Block>,
    building: Option<Building>,
}

pub enum Block {
    Columns(Rc<Stored>),
    Rows(Rows),
}

impl Blocks {
    /// Adds a copy of `record`.
    pub fn push(&mut self, record: &dyn Record) -> Result<()> {
        let shape = Shape::of(record);
        match &mut self.building {
            Some(Building::Columns(building)) if building.shape != shape => {
                let rows = building.rows;
                let Some(Building::Columns(building)) = self.building.take() else {
                    unreachable!("matched above");
                };
                match rows < SMALL {
                    // The rows so far are copied into `Rows`, and the new one follows them.
                    true => {
                        let columns = building.finish().view();
                        let mut held = Rows::default();
                        for row in 0..columns.block.rows {
                            held.push(&columns.row(row));
                        }
                        self.building = Some(Building::Rows(held));
                    }
                    false => {
                        self.keep(building.finish())?;
                        self.building = Some(Building::Columns(Builder::new(shape)));
                    }
                }
            }
            Some(_) => {}
            None => self.building = Some(Building::Columns(Builder::new(shape))),
        }
        let full = match self.building.as_mut().expect("set above") {
            Building::Columns(building) => {
                building.push(record);
                building.rows == BLOCK
            }
            Building::Rows(rows) => {
                rows.push(record);
                rows.len() == BLOCK
            }
        };
        if full {
            self.end_block()?;
        }
        Ok(())
    }

    /// Ends the block being built, after the last row.
    pub fn finish(&mut self) -> Result<()> {
        self.end_block()
    }

    fn end_block(&mut self) -> Result<()> {
        match self.building.take() {
            Some(Building::Columns(building)) => self.keep(building.finish())?,
            Some(Building::Rows(rows)) => self.blocks.push(Block::Rows(rows)),
            None => {}
        }
        Ok(())
    }

    /// Gives the columns of `built` to the cache, which may write them to a file.
    fn keep(&mut self, built: Built) -> Result<()> {
        let (stored, columns) = built.store();
        cache::insert(&stored, columns)?;
        self.blocks.push(Block::Columns(stored));
        Ok(())
    }

    #[cfg(test)]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Gives every row to `stage`. A block of columns is offered to `skips()` and then
    /// to `batch()` when its rows have `width` fields by position, as the columns a
    /// stage knows of then are those of the block. A block's columns are fetched only
    /// if `skips()` does not pass over it, and only those that are asked for.
    pub fn replay(&self, stage: &mut dyn Stage, width: Option<usize>) -> Result<()> {
        for block in &self.blocks {
            match block {
                Block::Columns(stored) => {
                    let whole = stored.shape.names.is_none() && Some(stored.shape.width) == width;
                    if !(whole && stage.skips(&**stored)) {
                        let columns = Columns::of(stored);
                        replay(&columns, whole, stage)?;
                        if let Some(error) = columns.failure.take() {
                            return Err(error);
                        }
                    }
                }
                Block::Rows(rows) => {
                    for row in rows.iter() {
                        stage.push(&row)?;
                        if stage.done() {
                            break;
                        }
                    }
                }
            }
            if stage.done() {
                break;
            }
        }
        Ok(())
    }
}

/// Gives the rows of `columns` to `stage`, as a batch if `whole` and the stage takes it.
fn replay(columns: &Columns, whole: bool, stage: &mut dyn Stage) -> Result<()> {
    if whole && stage.batch(columns)? {
        return Ok(());
    }
    for row in 0..columns.block.rows {
        stage.push(&columns.row(row))?;
        if stage.done() {
            break;
        }
    }
    Ok(())
}

/// The block being built.
enum Building {
    Columns(Builder),
    Rows(Rows),
}

#[derive(Clone, PartialEq)]
struct Shape {
    width: usize,
    names: Option<Rc<[String]>>,
    lined: bool,
}

impl Shape {
    fn of(record: &dyn Record) -> Shape {
        let width = record.len();
        Shape {
            width,
            names: record.named().then(|| {
                (0..width)
                    .map(|position| record.name(position).unwrap_or_default().to_string())
                    .collect()
            }),
            lined: record.line().is_some(),
        }
    }
}

/// Builds a block of columns.
struct Builder {
    shape: Shape,
    rows: usize,
    columns: Vec<ColumnBuilder>,
    lines: Texts,
    labels: Labels,
}

impl Builder {
    fn new(shape: Shape) -> Builder {
        Builder {
            columns: (0..shape.width).map(|_| ColumnBuilder::default()).collect(),
            shape,
            rows: 0,
            lines: Texts::default(),
            labels: Labels::default(),
        }
    }

    fn push(&mut self, record: &dyn Record) {
        for (position, column) in self.columns.iter_mut().enumerate() {
            column.push(record.get(position), self.rows, &mut self.labels);
        }
        if let Some(line) = record.line() {
            self.lines.push(line);
        }
        self.rows += 1;
    }

    fn finish(self) -> Built {
        let rows = self.rows;
        let mut columns: Vec<Column> = self.columns.into_iter().map(|column| column.finish(rows)).collect();
        if self.shape.lined {
            columns.push(Column {
                values: Values::Plain(self.lines, Typing::Typed),
                places: None,
                nulls: None,
            });
        }
        Built {
            shape: self.shape,
            rows,
            columns,
            labels: self.labels,
        }
    }
}

/// A block of columns that has been built, before the cache takes its columns.
struct Built {
    shape: Shape,
    rows: usize,
    /// The columns, and after them the lines of the rows if they have them.
    columns: Vec<Column>,
    labels: Labels,
}

impl Built {
    /// The block, and its columns by position for the cache.
    fn store(self) -> (Rc<Stored>, Vec<(usize, Rc<Column>)>) {
        let stored = Rc::new(Stored {
            id: cache::number(),
            known: self.columns[..self.shape.width].iter().map(known).collect(),
            kept: self.columns.iter().map(|column| spill::kept(&column.values)).collect(),
            shape: self.shape,
            rows: self.rows,
            labels: self.labels,
            path: RefCell::new(None),
        });
        let columns = self.columns.into_iter().map(Rc::new).enumerate().collect();
        (stored, columns)
    }

    /// A view of the block that holds every column, for a block that is not kept.
    fn view(self) -> Columns {
        let (stored, columns) = self.store();
        Columns {
            held: columns.into_iter().map(|(_, column)| OnceCell::from(column)).collect(),
            block: stored,
            opened: OnceCell::new(),
            failure: RefCell::new(None),
        }
    }
}

/// A block of columns as the cache knows it. Its columns are in the cache, or in its
/// file, or both. A column the cache does not hold is always in the file, as the cache
/// writes the block's file before it lets the first of its columns go.
pub struct Stored {
    id: u64,
    shape: Shape,
    rows: usize,
    labels: Labels,
    /// What is known of each column, so that a stage can skip the block unread.
    known: Vec<Option<Known>>,
    /// How each column holds its values, which its file does not say.
    kept: Vec<spill::Kept>,
    /// The block's file, once it is written.
    path: RefCell<Option<std::path::PathBuf>>,
}

impl Summary for Stored {
    fn column(&self, position: usize) -> Option<Known> {
        self.known.get(position)?.clone()
    }
}

impl Drop for Stored {
    fn drop(&mut self) {
        cache::forget(self.id, self.kept.len());
        if let Some(path) = self.path.get_mut().take() {
            spill::remove(&path);
        }
    }
}

/// Whether the values of a column are as their source typed them, or untyped text
/// held as what it reads as.
#[derive(Clone, Copy, PartialEq)]
enum Typing {
    Typed,
    Untyped,
}

/// Text held end to end.
#[derive(Default)]
struct Texts {
    bytes: String,
    ends: Vec<u32>,
}

impl Texts {
    fn push(&mut self, text: &str) {
        self.bytes.push_str(text);
        self.ends.push(self.bytes.len() as u32);
    }

    fn get(&self, place: usize) -> &str {
        let start = if place == 0 { 0 } else { self.ends[place - 1] as usize };
        &self.bytes[start..self.ends[place] as usize]
    }

    fn len(&self) -> usize {
        self.ends.len()
    }
}

/// The encodings a column takes while its block is built.
#[derive(Default)]
enum Encoding {
    /// Only nulls so far.
    #[default]
    Empty,
    Int(Vec<i64>, Typing),
    Float(Vec<f64>),
    Decimal(Vec<i64>, u8, Typing),
    Bool(Vec<bool>),
    /// Text, coded by a dictionary while it has few different values.
    Text {
        typing: Typing,
        words: Words,
        codes: Vec<u32>,
    },
    /// Text with many different values.
    Plain(Texts, Typing),
    /// Values of several kinds, or of a kind with no encoding of its own, each as
    /// `rows::encode()` writes it.
    Encoded(Vec<u8>, Vec<u32>),
}

/// The code of each different value of a column of text.
type Words = HashMap<String, u32, foldhash::fast::FixedState>;

/// The most different values a column of text is coded with. A block with more cannot
/// have few, as `few()` asks.
const MOST_WORDS: usize = BLOCK / 4;

/// Whether `words` different values are few among `values`, so that coding pays.
fn few(words: usize, values: usize) -> bool {
    words * 4 <= values
}

#[derive(Default)]
struct ColumnBuilder {
    encoding: Encoding,
    /// How many values the column holds, which is the rows that are not null.
    values: usize,
    places: Option<Vec<u32>>,
}

/// What untyped text reads as, when it prints back as it was.
enum Read {
    Int(i64),
    Decimal(i64, u8),
}

/// What `text` reads as, if it is written as hawk prints a whole number, or a decimal
/// of at most 18 digits that a small decimal holds. Such text has no sign but a leading
/// `-`, no zero before another digit, and no `-` before a zero. `infer()` reads it as
/// that number, and the number prints back as the text.
fn read(text: &str) -> Option<Read> {
    let bytes = text.as_bytes();
    let (negative, digits) = match bytes.first()? {
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let point = digits.iter().position(|byte| *byte == b'.');
    let (whole, fraction) = match point {
        Some(point) => (&digits[..point], &digits[point + 1..]),
        None => (digits, &digits[digits.len()..]),
    };
    let canonical = !whole.is_empty()
        && (whole[0] != b'0' || whole.len() == 1)
        && (point.is_none() || !fraction.is_empty())
        && whole.len() + fraction.len() <= 18
        && whole.iter().chain(fraction).all(u8::is_ascii_digit);
    if !canonical {
        return None;
    }
    let magnitude = whole
        .iter()
        .chain(fraction)
        .fold(0i64, |value, digit| value * 10 + i64::from(digit - b'0'));
    if negative && magnitude == 0 {
        return None;
    }
    let value = if negative { -magnitude } else { magnitude };
    match point {
        None => Some(Read::Int(value)),
        Some(_) => (magnitude <= MANTISSA).then_some(Read::Decimal(value, fraction.len() as u8)),
    }
}

impl ColumnBuilder {
    fn push(&mut self, value: Value<'_>, row: usize, labels: &mut Labels) {
        if value == Value::Null {
            self.places.get_or_insert_with(|| (0..row as u32).collect()).push(NONE);
            return;
        }
        if let Some(places) = &mut self.places {
            places.push(self.values as u32);
        }
        self.values += 1;
        if !self.add(&value, labels) {
            self.degrade(&value, labels);
            assert!(self.add(&value, labels), "a degraded encoding takes any value");
        }
    }

    /// Adds `value` in the current encoding, and gives whether it could.
    fn add(&mut self, value: &Value<'_>, labels: &mut Labels) -> bool {
        match (&mut self.encoding, value) {
            (Encoding::Empty, _) => {
                self.encoding = match value {
                    Value::Int(_) => Encoding::Int(Vec::new(), Typing::Typed),
                    Value::Float(_) => Encoding::Float(Vec::new()),
                    Value::Bool(_) => Encoding::Bool(Vec::new()),
                    Value::Scalar(Scalar::Decimal(Decimal::Small(_, scale))) => {
                        Encoding::Decimal(Vec::new(), *scale, Typing::Typed)
                    }
                    Value::Str(_) => text(Typing::Typed),
                    Value::Text(value) => match read(value) {
                        Some(Read::Int(_)) => Encoding::Int(Vec::new(), Typing::Untyped),
                        Some(Read::Decimal(_, scale)) => Encoding::Decimal(Vec::new(), scale, Typing::Untyped),
                        None => text(Typing::Untyped),
                    },
                    _ => Encoding::Encoded(Vec::new(), Vec::new()),
                };
                self.add(value, labels)
            }
            (Encoding::Int(values, Typing::Typed), Value::Int(value)) => {
                values.push(*value);
                true
            }
            (Encoding::Float(values), Value::Float(value)) => {
                values.push(*value);
                true
            }
            (Encoding::Bool(values), Value::Bool(value)) => {
                values.push(*value);
                true
            }
            (
                Encoding::Decimal(values, scale, Typing::Typed),
                Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, other))),
            ) if scale == other => {
                values.push(*mantissa);
                true
            }
            (Encoding::Int(values, Typing::Untyped), Value::Text(text)) => match read(text) {
                Some(Read::Int(value)) => {
                    values.push(value);
                    true
                }
                _ => false,
            },
            (Encoding::Decimal(values, scale, Typing::Untyped), Value::Text(text)) => match read(text) {
                Some(Read::Decimal(mantissa, other)) if other == *scale => {
                    values.push(mantissa);
                    true
                }
                _ => false,
            },
            (Encoding::Text { typing, words, codes }, Value::Str(text) | Value::Text(text))
                if *typing == typing_of(value) =>
            {
                let code = match words.get(text.as_ref()) {
                    Some(code) => *code,
                    None => {
                        let code = words.len() as u32;
                        words.insert(text.to_string(), code);
                        code
                    }
                };
                codes.push(code);
                if words.len() > MOST_WORDS {
                    self.uncode();
                }
                true
            }
            (Encoding::Plain(texts, typing), Value::Str(text) | Value::Text(text)) if *typing == typing_of(value) => {
                texts.push(text);
                true
            }
            (Encoding::Encoded(bytes, ends), value) => {
                rows::encode(value, bytes, labels, None);
                ends.push(bytes.len() as u32);
                true
            }
            _ => false,
        }
    }

    /// Changes the encoding to one that takes `value` and every value held so far:
    /// untyped numbers to text when `value` is other untyped text, and anything else to
    /// `Encoded`.
    fn degrade(&mut self, value: &Value<'_>, labels: &mut Labels) {
        self.uncode();
        let held: Vec<Value<'static>> = (0..self.values - 1).map(|place| self.held(place)).collect();
        let untyped = |encoding: &Encoding| {
            matches!(
                encoding,
                Encoding::Int(_, Typing::Untyped) | Encoding::Decimal(_, _, Typing::Untyped)
            )
        };
        self.encoding = match untyped(&self.encoding) && matches!(value, Value::Text(_)) {
            true => text(Typing::Untyped),
            false => Encoding::Encoded(Vec::new(), Vec::new()),
        };
        for value in held {
            assert!(self.add(&value, labels), "the new encoding takes every value held");
        }
    }

    /// The value at `place` among those held, as it arrived.
    fn held(&self, place: usize) -> Value<'static> {
        match &self.encoding {
            Encoding::Empty => unreachable!("an empty column holds no value"),
            Encoding::Int(values, typing) => int(values[place], *typing),
            Encoding::Float(values) => Value::Float(values[place]),
            Encoding::Decimal(values, scale, typing) => decimal(values[place], *scale, *typing),
            Encoding::Bool(values) => Value::Bool(values[place]),
            Encoding::Text { .. } => unreachable!("degrade() uncodes text first"),
            Encoding::Plain(texts, typing) => typed(Cow::Owned(texts.get(place).to_string()), *typing),
            Encoding::Encoded(..) => unreachable!("an encoded column takes any value"),
        }
    }

    /// Holds coded text as plain text.
    fn uncode(&mut self) {
        if !matches!(self.encoding, Encoding::Text { .. }) {
            return;
        }
        let Encoding::Text { typing, words, codes } = std::mem::take(&mut self.encoding) else {
            unreachable!("matched above");
        };
        let mut ordered = vec![String::new(); words.len()];
        for (word, code) in words {
            ordered[code as usize] = word;
        }
        let mut texts = Texts::default();
        for code in codes {
            texts.push(&ordered[code as usize]);
        }
        self.encoding = Encoding::Plain(texts, typing);
    }

    fn finish(mut self, rows: usize) -> Column {
        if let Encoding::Text { words, .. } = &self.encoding {
            if !few(words.len(), self.values) {
                self.uncode();
            }
        }
        // Each buffer gives back what it grew by and did not use, as a block is kept.
        fn kept<T>(mut values: Vec<T>) -> Vec<T> {
            values.shrink_to_fit();
            values
        }
        let values = match self.encoding {
            Encoding::Empty => Values::Empty,
            Encoding::Int(values, typing) => Values::Int(kept(values), typing),
            Encoding::Float(values) => Values::Float(kept(values)),
            Encoding::Decimal(values, scale, typing) => Values::Decimal(kept(values), scale, typing),
            Encoding::Bool(values) => Values::Bool(kept(values)),
            Encoding::Text { typing, words, codes } => {
                let mut ordered = vec![String::new(); words.len()];
                for (word, code) in words {
                    ordered[code as usize] = word;
                }
                Values::Coded {
                    typing,
                    words: ordered,
                    codes: kept(codes),
                }
            }
            Encoding::Plain(mut texts, typing) => {
                texts.bytes.shrink_to_fit();
                texts.ends.shrink_to_fit();
                Values::Plain(texts, typing)
            }
            Encoding::Encoded(bytes, ends) => Values::Encoded(kept(bytes), kept(ends)),
        };
        let nulls = self
            .places
            .as_ref()
            .map(|places| Bits::of(rows, |row| places[row] == NONE));
        Column {
            values,
            places: self.places.map(kept),
            nulls,
        }
    }
}

fn text(typing: Typing) -> Encoding {
    Encoding::Text {
        typing,
        words: Words::default(),
        codes: Vec::new(),
    }
}

fn typing_of(value: &Value<'_>) -> Typing {
    match value {
        Value::Text(_) => Typing::Untyped,
        _ => Typing::Typed,
    }
}

fn typed(text: Cow<'_, str>, typing: Typing) -> Value<'_> {
    match typing {
        Typing::Typed => Value::Str(text),
        Typing::Untyped => Value::Text(text),
    }
}

fn int(value: i64, typing: Typing) -> Value<'static> {
    match typing {
        Typing::Typed => Value::Int(value),
        Typing::Untyped => Value::Text(Cow::Owned(value.to_string())),
    }
}

fn decimal(mantissa: i64, scale: u8, typing: Typing) -> Value<'static> {
    let decimal = Decimal::Small(mantissa, scale);
    match typing {
        Typing::Typed => Value::Scalar(Scalar::Decimal(decimal)),
        Typing::Untyped => Value::Text(Cow::Owned(decimal.to_string())),
    }
}

/// The values of a column of a block, which are dense.
enum Values {
    Empty,
    Int(Vec<i64>, Typing),
    Float(Vec<f64>),
    Decimal(Vec<i64>, u8, Typing),
    Bool(Vec<bool>),
    Coded {
        typing: Typing,
        words: Vec<String>,
        codes: Vec<u32>,
    },
    Plain(Texts, Typing),
    Encoded(Vec<u8>, Vec<u32>),
}

struct Column {
    values: Values,
    /// The place of each row's value among `values`, or `NONE` for a null, when the
    /// column has a null.
    places: Option<Vec<u32>>,
    nulls: Option<Bits>,
}

impl Column {
    /// A column of `rows` nulls.
    fn nulls(rows: usize) -> Column {
        Column {
            values: Values::Empty,
            places: Some(vec![NONE; rows]),
            nulls: Some(Bits::ones(rows)),
        }
    }
}

/// A view of a block for a replay. It fetches each column from the cache, or from the
/// block's file, when it is first asked for, and keeps it until the view is dropped,
/// so that the cache can let it go while the view still reads it.
pub struct Columns {
    block: Rc<Stored>,
    held: Vec<OnceCell<Rc<Column>>>,
    opened: OnceCell<Option<spill::Opened>>,
    /// The first failure to read a column from the file. The column then reads as
    /// nulls, and `replay()` gives the failure once the block is done.
    failure: RefCell<Option<anyhow::Error>>,
}

/// About the bytes `column` takes in memory.
fn bytes(column: &Column) -> usize {
    fn of<T>(values: &Vec<T>) -> usize {
        values.capacity() * std::mem::size_of::<T>()
    }
    let values = match &column.values {
        Values::Empty => 0,
        Values::Int(values, _) | Values::Decimal(values, _, _) => of(values),
        Values::Float(values) => of(values),
        Values::Bool(values) => of(values),
        Values::Coded { words, codes, .. } => of(codes) + words.iter().map(|word| word.capacity() + 24).sum::<usize>(),
        Values::Plain(texts, _) => texts.bytes.capacity() + of(&texts.ends),
        Values::Encoded(bytes, ends) => of(bytes) + of(ends),
    };
    values + column.places.as_ref().map_or(0, of) + column.nulls.as_ref().map_or(0, |nulls| nulls.words().len() * 8)
}

impl Columns {
    fn of(block: &Rc<Stored>) -> Columns {
        Columns {
            block: block.clone(),
            held: block.kept.iter().map(|_| OnceCell::new()).collect(),
            opened: OnceCell::new(),
            failure: RefCell::new(None),
        }
    }

    /// The column at `position`, fetched on first use.
    fn held(&self, position: usize) -> Option<&Column> {
        let cell = self.held.get(position)?;
        Some(cell.get_or_init(|| self.fetch(position)))
    }

    fn fetch(&self, position: usize) -> Rc<Column> {
        if let Some(column) = cache::get(self.block.id, position) {
            return column;
        }
        let fail = |error: anyhow::Error| {
            self.failure.borrow_mut().get_or_insert(error);
            Rc::new(Column::nulls(self.block.rows))
        };
        let opened = self.opened.get_or_init(|| {
            let path = self
                .block
                .path
                .borrow()
                .clone()
                .expect("a column the cache lets go is in the file");
            match spill::Opened::open(path, self.block.kept.clone(), self.block.rows) {
                Ok(opened) => Some(opened),
                Err(error) => {
                    self.failure.borrow_mut().get_or_insert(error);
                    None
                }
            }
        });
        let Some(opened) = opened else {
            return Rc::new(Column::nulls(self.block.rows));
        };
        match opened.column(position) {
            Ok(column) => {
                let column = Rc::new(column);
                if let Err(error) = cache::insert(&self.block, vec![(position, column.clone())]) {
                    self.failure.borrow_mut().get_or_insert(error);
                }
                column
            }
            Err(error) => fail(error),
        }
    }

    /// The line of each row, when rows have one.
    fn lines(&self) -> Option<&Texts> {
        if !self.block.shape.lined {
            return None;
        }
        match &self.held(self.block.shape.width)?.values {
            Values::Plain(texts, _) => Some(texts),
            _ => None,
        }
    }

    fn row(&self, row: usize) -> RowOf<'_> {
        RowOf { block: self, row }
    }

    /// The place of the value of `row` among those of `column`, or `None` for a null.
    fn place(column: &Column, row: usize) -> Option<usize> {
        match &column.places {
            None => Some(row),
            Some(places) => match places[row] {
                NONE => None,
                place => Some(place as usize),
            },
        }
    }

    fn get(&self, position: usize, row: usize) -> Value<'_> {
        if position >= self.block.shape.width {
            return Value::Null;
        }
        let Some(column) = self.held(position) else {
            return Value::Null;
        };
        let Some(place) = Self::place(column, row) else {
            return Value::Null;
        };
        match &column.values {
            Values::Empty => Value::Null,
            Values::Int(values, typing) => int(values[place], *typing),
            Values::Float(values) => Value::Float(values[place]),
            Values::Decimal(values, scale, typing) => decimal(values[place], *scale, *typing),
            Values::Bool(values) => Value::Bool(values[place]),
            Values::Coded { typing, words, codes } => typed(Cow::Borrowed(&words[codes[place] as usize]), *typing),
            Values::Plain(texts, typing) => typed(Cow::Borrowed(texts.get(place)), *typing),
            Values::Encoded(bytes, ends) => {
                let start = if place == 0 { 0 } else { ends[place - 1] as usize };
                let mut input = &bytes[start..ends[place] as usize];
                rows::decode(&mut input, &self.block.labels, "")
            }
        }
    }
}

/// A row of a block of columns.
struct RowOf<'a> {
    block: &'a Columns,
    row: usize,
}

impl Record for RowOf<'_> {
    fn len(&self) -> usize {
        self.block.block.shape.width
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.block.get(position, self.row)
    }

    fn named(&self) -> bool {
        self.block.block.shape.names.is_some()
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.block.block.shape.names.as_ref()?.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self
            .block
            .block
            .shape
            .names
            .as_ref()?
            .iter()
            .position(|field| field == name)?;
        Some(self.get(position))
    }

    fn line(&self) -> Option<&str> {
        self.block.lines().map(|lines| lines.get(self.row))
    }
}

impl Batch for Columns {
    fn rows(&self) -> usize {
        self.block.rows
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        let Some(column) = self.held(position) else {
            return Ok(Slice::Int64(Cow::Owned(Vec::new())));
        };
        Ok(match &column.values {
            Values::Empty => Slice::Int64(Cow::Owned(Vec::new())),
            Values::Int(values, _) => Slice::Int64(Cow::Borrowed(values)),
            Values::Float(values) => Slice::Double(Cow::Borrowed(values)),
            Values::Decimal(values, scale, _) => Slice::Decimal64(Cow::Borrowed(values), i64::from(*scale)),
            _ => Slice::Other(Box::new(move |row| self.get(position, row).infer())),
        })
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        self.get(position, row)
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        match self.held(position) {
            Some(column) => Self::place(column, row).is_none(),
            None => true,
        }
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        self.held(position)?.nulls.clone()
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(&self.row(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        f(&self.row(row))
    }

    /// Typed text, and untyped text whose every value reads as the text it is, so that
    /// a code stands for one value however it is read.
    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        let column = self.held(position)?;
        let Values::Coded { typing, words, codes } = &column.values else {
            return None;
        };
        let untyped = *typing == Typing::Untyped;
        if untyped
            && !words
                .iter()
                .all(|word| Value::Text(Cow::Borrowed(word)).infer() == Value::Str(Cow::Borrowed(word)))
        {
            return None;
        }
        let codes = match &column.places {
            None => Cow::Borrowed(&codes[..]),
            Some(places) => places
                .iter()
                .map(|place| match *place {
                    NONE => NULL_CODE,
                    place => codes[place as usize],
                })
                .collect(),
        };
        Some(Coded {
            codes,
            words: words.iter().map(String::as_str).collect(),
            untyped,
        })
    }
}

/// What is known of `column`: bounds of numbers and of typed text. Untyped text has
/// none, as what it reads as is not ordered as its text is.
fn known(column: &Column) -> Option<Known> {
    {
        let nulls = column.nulls.is_some();
        let bounds = match &column.values {
            Values::Empty => None,
            Values::Int(values, _) => {
                let (least, most) = crate::simd::range(values)?;
                Some(Bounds::Int(least, most))
            }
            Values::Decimal(values, scale, _) => {
                let (least, most) = crate::simd::range(values)?;
                Some(Bounds::Decimal(i128::from(least), i128::from(most), i64::from(*scale)))
            }
            Values::Float(values) => {
                if values.iter().any(|value| value.is_nan()) {
                    return None;
                }
                let least = values.iter().copied().fold(f64::INFINITY, f64::min);
                let most = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                Some(Bounds::Float(least, most))
            }
            Values::Coded {
                typing: Typing::Typed,
                words,
                ..
            } => {
                let least = words.iter().min()?;
                let most = words.iter().max()?;
                Some(Bounds::Text(least.as_bytes().to_vec(), most.as_bytes().to_vec()))
            }
            Values::Plain(texts, Typing::Typed) => {
                let least = (0..texts.len()).map(|place| texts.get(place)).min()?;
                let most = (0..texts.len()).map(|place| texts.get(place)).max()?;
                Some(Bounds::Text(least.as_bytes().to_vec(), most.as_bytes().to_vec()))
            }
            _ => return None,
        };
        Some(Known { bounds, nulls })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(blocks: &Blocks) -> Vec<Vec<Value<'static>>> {
        fn values(row: &dyn Record) -> Vec<Value<'static>> {
            (0..row.len()).map(|position| row.get(position).owned()).collect()
        }
        let mut out = Vec::new();
        for block in blocks.blocks() {
            match block {
                Block::Columns(stored) => {
                    let held = Columns::of(stored);
                    out.extend((0..stored.rows).map(|row| values(&held.row(row))));
                    assert!(held.failure.take().is_none());
                }
                Block::Rows(held) => out.extend(held.iter().map(|row| values(&row))),
            }
        }
        out
    }

    fn text(value: &str) -> Value<'static> {
        Value::Text(Cow::Owned(value.to_string()))
    }

    fn input() -> Vec<Vec<Value<'static>>> {
        vec![
            vec![
                text("7"),
                text("1.50"),
                Value::Int(1),
                text("a"),
                Value::Str("x".into()),
            ],
            vec![text("007"), text("2.25"), Value::Null, text("b"), Value::Float(1.5)],
            vec![Value::Null, text("-3.00"), Value::Int(-4), Value::Null, Value::Null],
            vec![text("+8"), text("1e3"), Value::Int(9), text("a"), Value::Bool(true)],
        ]
    }

    /// Each value reads back as it arrived, whatever the encoding its column took.
    #[test]
    fn values_read_back_as_they_arrived() {
        let mut blocks = Blocks::default();
        for row in &input() {
            blocks.push(row).unwrap();
        }
        blocks.finish().unwrap();
        assert_eq!(rows(&blocks), input());
    }

    /// Columns past the budget are let go once their block is written to a file. The
    /// block reads back as it was, its columns come back to the cache as they are read,
    /// and its file goes when the block does.
    #[test]
    fn evicted_columns_read_back_as_they_were() {
        let directory = std::env::temp_dir().join(format!("hawk-test-spill-{}", std::process::id()));
        set_budget(0);
        set_directory(directory.clone());
        let mut blocks = Blocks::default();
        for row in &input() {
            blocks.push(row).unwrap();
        }
        blocks.finish().unwrap();
        let Block::Columns(stored) = &blocks.blocks()[0] else {
            panic!("expected columns");
        };
        assert!(stored.path.borrow().is_some());
        assert!(!cache::held(stored.id, 0));
        assert_eq!(rows(&blocks), input());
        set_budget(usize::MAX);
        assert_eq!(rows(&blocks), input());
        assert!(cache::held(stored.id, 0));
        drop(blocks);
        assert!(!directory.join(format!("hawk-{}", std::process::id())).exists());
        std::fs::remove_dir(&directory).unwrap();
    }

    /// Untyped text that prints back as it was is held as numbers, and its column reads
    /// as numbers, while its values read as the text they were.
    #[test]
    fn untyped_numbers_are_held_as_numbers() {
        let mut blocks = Blocks::default();
        for row in [[text("10"), text("1.50")], [text("-2"), text("0.25")]] {
            blocks.push(&row.to_vec()).unwrap();
        }
        blocks.finish().unwrap();
        let Block::Columns(stored) = &blocks.blocks()[0] else {
            panic!("expected columns");
        };
        let columns = &Columns::of(stored);
        assert!(matches!(Batch::column(columns, 0).unwrap(), Slice::Int64(values) if values[..] == [10, -2]));
        assert!(matches!(Batch::column(columns, 1).unwrap(), Slice::Decimal64(values, 2) if values[..] == [150, 25]));
        assert_eq!(columns.get(1, 1), text("0.25"));
        assert_eq!(
            Summary::column(&**stored, 0),
            Some(Known {
                bounds: Some(Bounds::Int(-2, 10)),
                nulls: false
            })
        );
    }

    /// `read()` gives what `infer()` gives, for text that prints back as it was.
    #[test]
    fn read_agrees_with_infer() {
        let cases = [
            "0",
            "7",
            "-7",
            "10",
            "007",
            "+7",
            "-0",
            "0.5",
            "-0.5",
            "0.50",
            "577.10",
            "-0.00",
            "00.5",
            ".5",
            "5.",
            "1e3",
            "1.5e3",
            "123456789012345678",
            "1234567890123456789",
            "12345678901234567.8",
            "1-2",
            "--1",
            "-",
            "",
            "1.2.3",
            "9223372036854775807",
            "abc",
        ];
        for case in cases {
            let inferred = Value::Text(Cow::Borrowed(case)).infer();
            let expected = match &inferred {
                Value::Int(value) if value.to_string() == case => Some(inferred.clone()),
                Value::Scalar(Scalar::Decimal(decimal @ Decimal::Small(..))) if decimal.to_string() == case => {
                    Some(inferred.clone())
                }
                _ => None,
            };
            let read = read(case).map(|read| match read {
                Read::Int(value) => Value::Int(value),
                Read::Decimal(mantissa, scale) => Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, scale))),
            });
            let fits = |value: &Option<Value<'_>>| value.as_ref().map(Value::text).map(|text| text.into_owned());
            // Text of 19 digits is held as text, which keeps it exact, though `infer()`
            // reads it as a number.
            if case.trim_start_matches('-').len() < 19 {
                assert_eq!(fits(&read), fits(&expected), "{case}");
            } else {
                assert_eq!(read, None, "{case}");
            }
        }
    }

    /// A row of another shape ends a large block, and turns a small one into rows.
    #[test]
    fn shapes_divide_blocks() {
        let mut blocks = Blocks::default();
        for number in 0..SMALL as i64 {
            blocks.push(&vec![Value::Int(number)]).unwrap();
        }
        blocks.push(&vec![Value::Int(1), Value::Int(2)]).unwrap();
        blocks.push(&vec![Value::Int(3)]).unwrap();
        blocks.finish().unwrap();
        let kinds: Vec<bool> = blocks
            .blocks()
            .iter()
            .map(|block| matches!(block, Block::Columns(_)))
            .collect();
        assert_eq!(kinds, [true, false]);
        assert_eq!(rows(&blocks).len(), SMALL + 2);
    }
}

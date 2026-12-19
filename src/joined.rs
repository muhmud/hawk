//! A join whose sides are held by column, so that it takes batches and gives them. SQL's
//! joins run on it. Those of a program, whose rows may name their own fields, are
//! `pair::Join`, and the two give the same rows in the same order.
//!
//! Glossary:
//!   side     the left or the right stream, as in `pair`
//!   number   of a key: from 0 up, and the same for equal keys of both sides. A row whose
//!            key has a null, or is known to equal none of the other side's, has `NONE`
//!   early    of the side that ends first, when its keys are numbered as it ends. Rows of
//!            the other side then find theirs as they come, and those that find none are
//!            dropped unless the join keeps them
//!   keeps    of a kind of join and a side: whether a row of it with no pair is put out,
//!            e.g. a left join keeps the left side

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::rc::Rc;

use anyhow::{ensure, Context, Result};
use jiff::civil::Date;

use crate::blocks::BLOCK;
use crate::decimal::Decimal;
use crate::group::Keys;
use crate::pair::{JoinKind, Rest};
use crate::record::{Layout, Record, Row};
use crate::scalar::Scalar;
use crate::stage::{picked, Batch, Bounds, Coded, Expr, Known, Reader, Slice, Stage, Summary, NULL_CODE};
use crate::value::Value;

/// In place of a number of a key, or of a row of a side.
const NONE: u32 = u32::MAX;

/// The most rows of a side that is numbered early. The keys of a larger one are better
/// looked up in those of the other, which may be fewer.
const MOST_EARLY: usize = 1 << 21;

/// The values of a column for every row, with a stand-in for a null.
#[derive(Default)]
enum Values {
    /// Of a column whose every row is null.
    #[default]
    Empty,
    Int(Vec<i64>),
    Float(Vec<f64>),
    /// Small decimals as their mantissas, with the scale they share.
    Decimal(Vec<i64>, u8),
    Date(Vec<Date>),
    Coded(Words),
    /// Text, and where that of each row ends.
    Text(String, Vec<usize>),
    Other(Vec<Value<'static>>),
}

/// Text as a code for each row and the word of each code.
#[derive(Default)]
struct Words {
    codes: Vec<u32>,
    words: Vec<Box<str>>,
    known: HashMap<Box<str>, u32, foldhash::fast::FixedState>,
}

#[derive(Default)]
struct Column {
    rows: usize,
    values: Values,
    /// Whether each row is null, if one is. `Values::Empty` goes without.
    nulls: Option<Vec<bool>>,
}

impl Column {
    /// Adds a value as a program sees it; see `Value::infer()`.
    fn push(&mut self, value: Value<'_>) {
        let value = value.infer();
        if value == Value::Null {
            return self.push_null();
        }
        match (&mut self.values, &value) {
            (Values::Int(values), Value::Int(value)) => values.push(*value),
            (Values::Float(values), Value::Float(value)) => values.push(*value),
            (Values::Decimal(values, scale), Value::Scalar(Scalar::Decimal(Decimal::Small(value))))
                if value.scale() == *scale =>
            {
                values.push(value.mantissa())
            }
            (Values::Date(values), Value::Scalar(Scalar::Date(value))) => values.push(*value),
            (Values::Text(text, ends), Value::Str(value)) => {
                text.push_str(value);
                ends.push(text.len());
            }
            (Values::Other(values), value) => values.push(value.owned()),
            (Values::Empty, value) => {
                self.begin(match value {
                    Value::Int(_) => Values::Int(Vec::new()),
                    Value::Float(_) => Values::Float(Vec::new()),
                    Value::Scalar(Scalar::Decimal(Decimal::Small(value))) => Values::Decimal(Vec::new(), value.scale()),
                    Value::Scalar(Scalar::Date(_)) => Values::Date(Vec::new()),
                    Value::Str(_) => Values::Text(String::new(), Vec::new()),
                    _ => Values::Other(Vec::new()),
                });
                return self.push(value.borrowed());
            }
            _ => {
                self.loosen();
                return self.push(value);
            }
        }
        if let Some(nulls) = &mut self.nulls {
            nulls.push(false);
        }
        self.rows += 1;
    }

    fn push_null(&mut self) {
        if !matches!(self.values, Values::Empty) {
            self.nulls.get_or_insert_with(|| vec![false; self.rows]).push(true);
            self.stand_in(1);
        }
        self.rows += 1;
    }

    /// Adds the values that stand in for `count` nulls.
    fn stand_in(&mut self, count: usize) {
        fn more<T: Clone>(values: &mut Vec<T>, count: usize, value: T) {
            values.resize(values.len() + count, value);
        }
        match &mut self.values {
            Values::Empty => {}
            Values::Int(values) | Values::Decimal(values, _) => more(values, count, 0),
            Values::Float(values) => more(values, count, 0.0),
            Values::Date(values) => more(values, count, Date::default()),
            Values::Coded(words) => more(&mut words.codes, count, 0),
            Values::Text(text, ends) => more(ends, count, text.len()),
            Values::Other(values) => more(values, count, Value::Null),
        }
    }

    /// Has an empty column hold `values`, which are none yet.
    fn begin(&mut self, values: Values) {
        self.values = values;
        if self.rows > 0 {
            self.nulls = Some(vec![true; self.rows]);
            self.stand_in(self.rows);
        }
    }

    /// Holds coded text as text, and any other values as `Values::Other`.
    fn loosen(&mut self) {
        let values = match &self.values {
            Values::Coded(words) => {
                let (mut text, mut ends) = (String::new(), Vec::with_capacity(self.rows));
                for row in 0..self.rows {
                    if !self.is_null(row) {
                        text.push_str(&words.words[words.codes[row] as usize]);
                    }
                    ends.push(text.len());
                }
                Values::Text(text, ends)
            }
            _ => Values::Other((0..self.rows).map(|row| self.value(row).owned()).collect()),
        };
        self.values = values;
    }

    fn is_null(&self, row: usize) -> bool {
        match &self.nulls {
            Some(nulls) => nulls[row],
            None => matches!(self.values, Values::Empty),
        }
    }

    fn value(&self, row: usize) -> Value<'_> {
        if self.is_null(row) {
            return Value::Null;
        }
        match &self.values {
            Values::Empty => Value::Null,
            Values::Int(values) => Value::Int(values[row]),
            Values::Float(values) => Value::Float(values[row]),
            Values::Decimal(values, scale) => {
                Value::Scalar(Scalar::Decimal(Decimal::fit(values[row].into(), (*scale).into())))
            }
            Values::Date(values) => Value::Scalar(Scalar::Date(values[row])),
            Values::Coded(words) => Value::Str(Cow::Borrowed(&words.words[words.codes[row] as usize])),
            Values::Text(text, ends) => {
                let start = if row == 0 { 0 } else { ends[row - 1] };
                Value::Str(Cow::Borrowed(&text[start..ends[row]]))
            }
            Values::Other(values) => values[row].borrowed(),
        }
    }

    /// Adds the column of `batch` at `position`.
    fn extend(&mut self, batch: &dyn Batch, position: usize) -> Result<()> {
        if matches!(self.values, Values::Empty | Values::Coded(_)) {
            if let Some(coded) = batch.codes(position).filter(|coded| !coded.untyped) {
                self.extend_coded(&coded);
                return Ok(());
            }
        }
        let wide = |values: &[i32]| Cow::Owned(values.iter().map(|value| i64::from(*value)).collect());
        let slice = match batch.column(position)? {
            Slice::Int32(values) => Slice::Int64(wide(&values)),
            Slice::Decimal32(values, scale) => Slice::Decimal64(wide(&values), scale),
            slice => slice,
        };
        if let Values::Empty = &self.values {
            match &slice {
                Slice::Int64(values) if !values.is_empty() => self.begin(Values::Int(Vec::new())),
                Slice::Double(values) if !values.is_empty() => self.begin(Values::Float(Vec::new())),
                Slice::Decimal64(values, scale) if !values.is_empty() => {
                    if let Ok(scale) = u8::try_from(*scale) {
                        self.begin(Values::Decimal(Vec::new(), scale));
                    }
                }
                _ => {}
            }
        }
        match (&mut self.values, &slice) {
            (Values::Int(into), Slice::Int64(values)) => {
                dense(into, &mut self.nulls, values, batch, position);
                self.rows += batch.rows();
            }
            (Values::Float(into), Slice::Double(values)) => {
                dense(into, &mut self.nulls, values, batch, position);
                self.rows += batch.rows();
            }
            (Values::Decimal(into, held), Slice::Decimal64(values, scale)) if i64::from(*held) == *scale => {
                dense(into, &mut self.nulls, values, batch, position);
                self.rows += batch.rows();
            }
            (_, Slice::Other(value)) => (0..batch.rows()).for_each(|row| self.push(value(row))),
            _ => (0..batch.rows()).for_each(|row| self.push(batch.value(position, row))),
        }
        Ok(())
    }

    fn extend_coded(&mut self, coded: &Coded<'_>) {
        if let Values::Empty = &self.values {
            if coded.codes.iter().all(|code| *code == NULL_CODE) {
                self.rows += coded.codes.len();
                return;
            }
            self.begin(Values::Coded(Words::default()));
        }
        let Values::Coded(Words { codes, words, known }) = &mut self.values else {
            unreachable!("the column is coded");
        };
        // The code here of each of the batch's words, once a row has it.
        let mut own = vec![NULL_CODE; coded.words.len()];
        for (row, code) in coded.codes.iter().enumerate() {
            if *code == NULL_CODE {
                self.nulls
                    .get_or_insert_with(|| vec![false; self.rows + row])
                    .push(true);
                codes.push(0);
                continue;
            }
            let own = &mut own[*code as usize];
            if *own == NULL_CODE {
                let word = coded.words[*code as usize];
                *own = *known.entry(word.into()).or_insert_with(|| {
                    words.push(word.into());
                    words.len() as u32 - 1
                });
            }
            codes.push(*own);
            if let Some(nulls) = &mut self.nulls {
                nulls.push(false);
            }
        }
        self.rows += coded.codes.len();
    }

    /// The whole numbers of the column, or `None` if it has anything else that is not null.
    /// Those of an empty column are none.
    fn ints(&self) -> Option<&[i64]> {
        match &self.values {
            Values::Empty => Some(&[]),
            Values::Int(values) => Some(values),
            _ => None,
        }
    }
}

/// Adds to `into` the column of `batch` at `position`, whose values that are not null are
/// `values`, with a stand-in for each null.
fn dense<T: Copy + Default>(
    into: &mut Vec<T>,
    nulls: &mut Option<Vec<bool>>,
    values: &[T],
    batch: &dyn Batch,
    position: usize,
) {
    let (before, rows) = (into.len(), batch.rows());
    if values.len() == rows {
        into.extend_from_slice(values);
        if let Some(nulls) = nulls {
            nulls.resize(before + rows, false);
        }
        return;
    }
    let nulls = nulls.get_or_insert_with(|| vec![false; before]);
    let known = batch.nulls(position);
    let mut values = values.iter();
    for row in 0..rows {
        let null = match &known {
            Some(known) => known.get(row),
            None => batch.is_null(position, row),
        };
        nulls.push(null);
        into.push(match null {
            true => T::default(),
            false => *values.next().expect("a row that is not null has a value"),
        });
    }
}

/// The numbers of keys that are whole numbers.
struct Ints {
    /// How many columns a key has.
    width: usize,
    /// The keys in the order of their numbers, one after the other.
    keys: Vec<i64>,
    count: usize,
    lookup: Lookup,
    /// The least and greatest value of each column, if there is a key.
    bounds: Vec<(i64, i64)>,
}

enum Lookup {
    /// The number of each key from the least to the greatest, of keys of one column that are
    /// close together.
    Near(i64, Vec<u32>),
    Hashed(hashbrown::HashTable<u32>),
}

impl Ints {
    /// Numbers the keys of `rows` rows, whose columns `columns` are, and gives that of each.
    fn of(columns: &[&Column], rows: usize) -> Option<(Ints, Vec<u32>)> {
        let values = columns.iter().map(|column| column.ints()).collect::<Option<Vec<_>>>()?;
        let mut ints = Ints {
            width: columns.len(),
            keys: Vec::new(),
            count: 0,
            lookup: Lookup::Hashed(hashbrown::HashTable::new()),
            bounds: Vec::new(),
        };
        if columns.iter().any(|column| matches!(column.values, Values::Empty)) {
            return Some((ints, vec![NONE; rows]));
        }
        let whole = |row: usize| !columns.iter().any(|column| column.is_null(row));
        for row in (0..rows).filter(|row| whole(*row)) {
            match ints.bounds.is_empty() {
                true => ints.bounds = values.iter().map(|values| (values[row], values[row])).collect(),
                false => {
                    for ((least, most), values) in ints.bounds.iter_mut().zip(&values) {
                        *least = (*least).min(values[row]);
                        *most = (*most).max(values[row]);
                    }
                }
            }
        }
        if let [(least, most)] = ints.bounds[..] {
            let range = most.abs_diff(least);
            if range < 4 * rows as u64 + 1024 {
                ints.lookup = Lookup::Near(least, vec![NONE; range as usize + 1]);
            }
        }
        let mut key = vec![0; columns.len()];
        let numbers = (0..rows)
            .map(|row| match whole(row) {
                true => {
                    key.iter_mut().zip(&values).for_each(|(key, values)| *key = values[row]);
                    ints.number(&key)
                }
                false => NONE,
            })
            .collect();
        Some((ints, numbers))
    }

    fn number(&mut self, key: &[i64]) -> u32 {
        let next = self.count as u32;
        let (keys, width) = (&self.keys, self.width);
        let held = |number: u32| &keys[number as usize * width..][..width];
        let found = match &mut self.lookup {
            Lookup::Near(least, numbers) => {
                let slot = &mut numbers[key[0].abs_diff(*least) as usize];
                if *slot == NONE {
                    *slot = next;
                }
                *slot
            }
            Lookup::Hashed(table) => {
                let entry = table.entry(
                    hashed(key),
                    |number| held(*number) == key,
                    |number| hashed(held(*number)),
                );
                *entry.or_insert(next).get()
            }
        };
        if found == next {
            self.keys.extend_from_slice(key);
            self.count += 1;
        }
        found
    }

    fn find(&self, key: &[i64]) -> u32 {
        match &self.lookup {
            Lookup::Near(least, numbers) => match key[0].checked_sub(*least).map(usize::try_from) {
                Some(Ok(at)) => numbers.get(at).copied().unwrap_or(NONE),
                _ => NONE,
            },
            Lookup::Hashed(table) => {
                let held = |number: &u32| &self.keys[*number as usize * self.width..][..self.width];
                table
                    .find(hashed(key), |number| held(number) == key)
                    .copied()
                    .unwrap_or(NONE)
            }
        }
    }

    /// The number of each of `rows` keys whose columns `columns` are, or `None` if one is not
    /// of whole numbers.
    fn find_all(&self, columns: &[&Column], rows: usize) -> Option<Vec<u32>> {
        let values = columns.iter().map(|column| column.ints()).collect::<Option<Vec<_>>>()?;
        if self.count == 0 || columns.iter().any(|column| matches!(column.values, Values::Empty)) {
            return Some(vec![NONE; rows]);
        }
        let mut key = vec![0; columns.len()];
        Some(
            (0..rows)
                .map(|row| match columns.iter().any(|column| column.is_null(row)) {
                    true => NONE,
                    false => {
                        key.iter_mut().zip(&values).for_each(|(key, values)| *key = values[row]);
                        self.find(&key)
                    }
                })
                .collect(),
        )
    }

    /// Whether no row of a run that `summary` describes has one of the keys, whose columns are
    /// at `places`.
    fn excludes(&self, places: &[usize], summary: &dyn Summary) -> bool {
        self.count == 0
            || places
                .iter()
                .zip(&self.bounds)
                .any(|(place, (least, most))| match summary.column(*place) {
                    Some(Known { bounds: None, .. }) => true,
                    Some(Known {
                        bounds: Some(Bounds::Int(low, high)),
                        ..
                    }) => high < *least || low > *most,
                    _ => false,
                })
    }
}

fn hashed(key: &[i64]) -> u64 {
    let mut hasher = foldhash::fast::FixedState::default().build_hasher();
    key.iter().for_each(|value| hasher.write_i64(*value));
    hasher.finish()
}

/// Where a column of a side's key is.
enum Key {
    Column(usize),
    /// Worked out of each row as it comes.
    Worked(Reader, Column),
}

#[derive(Default)]
struct Side {
    layout: Layout,
    columns: Vec<Column>,
    rows: usize,
    keys: Vec<Key>,
    /// The number of each row's key, if it was found early.
    numbers: Option<Vec<u32>>,
    ended: bool,
}

impl Side {
    fn keys(&self) -> Vec<&Column> {
        let column = |key| match key {
            &Key::Column(position) => &self.columns[position],
            Key::Worked(_, column) => column,
        };
        self.keys.iter().map(column).collect()
    }

    /// The columns of the key, if each is a column of the side.
    fn places(&self) -> Option<Vec<usize>> {
        let place = |key: &Key| match key {
            Key::Column(position) => Some(*position),
            Key::Worked(..) => None,
        };
        self.keys.iter().map(place).collect()
    }

    fn grow(&mut self, rows: usize) -> Result<()> {
        self.rows += rows;
        ensure!(self.rows < NONE as usize, "join: a side has too many rows");
        Ok(())
    }

    fn extend(&mut self, batch: &dyn Batch) -> Result<()> {
        for (position, column) in self.columns.iter_mut().enumerate() {
            column.extend(batch, position)?;
        }
        for key in &mut self.keys {
            if let Key::Worked(reader, column) = key {
                for row in 0..batch.rows() {
                    batch.visit(row, &mut |record| {
                        let layout = &self.layout;
                        column.push(reader.read(Row { layout, record })?);
                        Ok(())
                    })?;
                }
            }
        }
        self.grow(batch.rows())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        for (position, column) in self.columns.iter_mut().enumerate() {
            column.push(record.get(position));
        }
        for key in &mut self.keys {
            if let Key::Worked(reader, column) = key {
                let layout = &self.layout;
                column.push(reader.read(Row { layout, record })?);
            }
        }
        self.grow(1)
    }
}

/// See the top of the file. It takes inner, left, right and full joins, and sides whose
/// columns are the same for every row.
pub struct Joined {
    kind: JoinKind,
    /// The key of each side, until the side starts.
    on: [Vec<Expr>; 2],
    rest: Option<Rest>,
    sides: [Side; 2],
    next: Box<dyn Stage>,
    /// The keys of the side that ended first, if they were numbered early.
    early: Option<Ints>,
    most_early: usize,
}

impl Joined {
    pub fn new(kind: JoinKind, on: [Vec<Expr>; 2], rest: Option<Rest>, next: Box<dyn Stage>) -> Joined {
        Joined {
            kind,
            on,
            rest,
            sides: Default::default(),
            next,
            early: None,
            most_early: MOST_EARLY,
        }
    }

    /// Whether a join of `kind` can run here.
    pub fn takes(kind: JoinKind) -> bool {
        matches!(
            kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
        )
    }

    fn keeps(&self, side: usize) -> bool {
        match self.kind {
            JoinKind::Left => side == 0,
            JoinKind::Right => side == 1,
            JoinKind::Full => true,
            _ => false,
        }
    }

    fn start(&mut self, side: usize, layout: &Layout) -> Result<()> {
        let width = layout.columns().context("join: a side has no columns")?.len();
        let held = &mut self.sides[side];
        held.layout = layout.clone();
        held.columns = (0..width).map(|_| Column::default()).collect();
        for expr in std::mem::take(&mut self.on[side]) {
            let reader = Reader::new(expr, layout)?.0;
            held.keys.push(match reader.position() {
                Some(position) => Key::Column(position),
                None => Key::Worked(reader, Column::default()),
            });
        }
        Ok(())
    }

    fn batch(&mut self, side: usize, batch: &dyn Batch) -> Result<()> {
        let keeps = self.keeps(side);
        let held = &mut self.sides[side];
        let places = held.places().filter(|_| held.numbers.is_some());
        let (Some(early), Some(places)) = (&self.early, places) else {
            return held.extend(batch);
        };
        let mut keys = Vec::new();
        for place in &places {
            let mut key = Column::default();
            key.extend(batch, *place)?;
            keys.push(key);
        }
        let Some(found) = early.find_all(&keys.iter().collect::<Vec<_>>(), batch.rows()) else {
            held.numbers = None;
            return held.extend(batch);
        };
        let numbers = held.numbers.as_mut().expect("the side has numbers");
        let paired: Vec<u32> = match keeps {
            true => Vec::new(),
            false => (0..found.len() as u32)
                .filter(|row| found[*row as usize] != NONE)
                .collect(),
        };
        if keeps || paired.len() == found.len() {
            numbers.extend(found);
            return held.extend(batch);
        }
        if paired.is_empty() {
            return Ok(());
        }
        numbers.extend(paired.iter().map(|row| found[*row as usize]));
        let picked = picked(batch, &paired);
        held.extend(&*picked)
    }

    fn push(&mut self, side: usize, record: &dyn Record) -> Result<()> {
        let keeps = self.keeps(side);
        let held = &mut self.sides[side];
        let places = held.places().filter(|_| held.numbers.is_some());
        if let (Some(early), Some(places)) = (&self.early, places) {
            let mut key = Vec::with_capacity(places.len());
            let (mut null, mut other) = (false, false);
            for place in places {
                match record.get(place) {
                    Value::Int(value) => key.push(value),
                    Value::Null => null = true,
                    _ => other = true,
                }
            }
            let number = match null || other {
                true => NONE,
                false => early.find(&key),
            };
            if other && !null {
                held.numbers = None;
            } else if number == NONE && !keeps {
                return Ok(());
            } else if let Some(numbers) = &mut held.numbers {
                numbers.push(number);
            }
        }
        held.push(record)
    }

    /// Whether no row of a run that `summary` describes can have a pair, nor is kept without.
    fn skips(&self, side: usize, summary: &dyn Summary) -> bool {
        let held = &self.sides[side];
        match (&self.early, held.places()) {
            (Some(early), Some(places)) if held.numbers.is_some() && !self.keeps(side) => {
                early.excludes(&places, summary)
            }
            _ => false,
        }
    }

    /// Whether no row of a side that comes now can have a pair, nor is kept without.
    fn done(&self, side: usize) -> bool {
        let none = self.early.as_ref().is_some_and(|early| early.count == 0);
        none && self.sides[side].numbers.is_some() && !self.keeps(side)
    }

    /// Ends a side, and gives whether both have ended.
    fn end(&mut self, side: usize) -> bool {
        self.sides[side].ended = true;
        if self.sides[1 - side].ended {
            return true;
        }
        let held = &mut self.sides[side];
        if held.rows <= self.most_early && held.places().is_some() {
            if let Some((ints, numbers)) = Ints::of(&held.keys(), held.rows) {
                held.numbers = Some(numbers);
                self.sides[1 - side].numbers = Some(Vec::new());
                self.early = Some(ints);
            }
        }
        false
    }

    /// The layout of the rows put out: the left side's columns, then the right's.
    fn layout(&self) -> Layout {
        let columns = |side: &Side| side.layout.columns().unwrap_or_default().to_vec();
        let [left, right] = &self.sides;
        Layout::new(columns(left).into_iter().chain(columns(right)).collect())
    }

    /// The number of each row's key on either side, and how many numbers there are.
    fn numbered(&mut self) -> ([Vec<u32>; 2], usize) {
        let [left, right] = &mut self.sides;
        if let (Some(early), Some(_), Some(_)) = (&self.early, &left.numbers, &right.numbers) {
            let taken = |side: &mut Side| side.numbers.take().unwrap_or_default();
            return ([taken(left), taken(right)], early.count);
        }
        // The fewer keys are numbered, and the others looked up among them.
        let turned = left.rows < right.rows;
        let (fewer, more) = if turned { (left, right) } else { (right, left) };
        if let Some((ints, numbers)) = Ints::of(&fewer.keys(), fewer.rows) {
            if let Some(found) = ints.find_all(&more.keys(), more.rows) {
                let both = if turned { [numbers, found] } else { [found, numbers] };
                return (both, ints.count);
            }
        }
        let mut known = Keys::default();
        let mut number = |side: &Side| {
            let keys = side.keys();
            let number = |row| {
                let key: Vec<Value<'_>> = keys.iter().map(|column| column.value(row)).collect();
                match key.contains(&Value::Null) {
                    true => NONE,
                    false => known.number(&key).0 as u32,
                }
            };
            (0..side.rows).map(number).collect::<Vec<u32>>()
        };
        let [left, right] = &self.sides;
        let both = [number(left), number(right)];
        (both, known.len())
    }

    /// Puts the pairs out once both sides have ended, in the order of the left side and then
    /// of the right. The rows of the right that are kept without a pair come last.
    fn run(&mut self) -> Result<()> {
        let ([lefts, rights], count) = self.numbered();
        // The rows of the right with each number, one after the other.
        let mut starts = vec![0u32; count + 1];
        rights
            .iter()
            .filter(|number| **number != NONE)
            .for_each(|number| starts[*number as usize + 1] += 1);
        (0..count).for_each(|number| starts[number + 1] += starts[number]);
        let mut places = vec![0u32; starts[count] as usize];
        let mut filled = starts.clone();
        for (row, number) in rights.iter().enumerate().filter(|(_, number)| **number != NONE) {
            let at = &mut filled[*number as usize];
            places[*at as usize] = row as u32;
            *at += 1;
        }
        let (keeps_left, keeps_right) = (self.keeps(0), self.keeps(1));
        let mut paired = vec![false; if keeps_right { rights.len() } else { 0 }];
        let mut out = Pairs {
            sides: &self.sides,
            rows: [Vec::new(), Vec::new()],
        };
        let next = &mut *self.next;
        let mut tried = 0;
        for (left, number) in lefts.iter().enumerate() {
            let range = match *number {
                NONE => 0..0,
                number => starts[number as usize] as usize..starts[number as usize + 1] as usize,
            };
            let mut alone = true;
            for right in &places[range] {
                tried += 1;
                crate::io::check_at(tried)?;
                if let Some(rest) = &self.rest {
                    let record = Joint {
                        sides: &self.sides,
                        rows: [left as u32, *right],
                    };
                    if !rest(&record)? {
                        continue;
                    }
                }
                alone = false;
                if keeps_right {
                    paired[*right as usize] = true;
                }
                if !out.add(left as u32, *right, next)? {
                    return Ok(());
                }
            }
            if alone && keeps_left && !out.add(left as u32, NONE, next)? {
                return Ok(());
            }
        }
        for (right, _) in paired.iter().enumerate().filter(|(_, paired)| !**paired) {
            if !out.add(NONE, right as u32, next)? {
                return Ok(());
            }
        }
        out.give(next)?;
        Ok(())
    }
}

/// The stage that one side of a `Joined` pushes its rows into, 0 for the left and 1 for the
/// right.
pub struct Port {
    joined: Rc<RefCell<Joined>>,
    side: usize,
}

impl Port {
    pub fn new(joined: &Rc<RefCell<Joined>>, side: usize) -> Port {
        Port {
            joined: joined.clone(),
            side,
        }
    }
}

impl Stage for Port {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.joined.borrow_mut().start(self.side, layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.joined.borrow_mut().push(self.side, record)
    }

    fn finish(&mut self) -> Result<()> {
        let joined = &mut *self.joined.borrow_mut();
        if !joined.end(self.side) {
            return Ok(());
        }
        let layout = joined.layout();
        joined.next.start(&layout)?;
        joined.run()?;
        joined.next.finish()
    }

    fn done(&self) -> bool {
        self.joined.borrow().done(self.side)
    }

    fn batches(&self) -> bool {
        true
    }

    fn batch(&mut self, batch: &dyn Batch) -> Result<bool> {
        self.joined.borrow_mut().batch(self.side, batch)?;
        Ok(true)
    }

    fn skips(&self, summary: &dyn Summary) -> bool {
        self.joined.borrow().skips(self.side, summary)
    }
}

/// Pairs of rows as a batch, which reads a column of either side when it is asked for.
struct Pairs<'a> {
    sides: &'a [Side; 2],
    /// The row of each side in each pair, or `NONE` for a row that has no pair.
    rows: [Vec<u32>; 2],
}

impl<'a> Pairs<'a> {
    /// Adds a pair, and gives whether `next` can take more.
    fn add(&mut self, left: u32, right: u32, next: &mut dyn Stage) -> Result<bool> {
        self.rows[0].push(left);
        self.rows[1].push(right);
        match self.rows[0].len() < BLOCK {
            true => Ok(true),
            false => self.give(next),
        }
    }

    /// Gives the pairs to `next`, and gives whether it can take more.
    fn give(&mut self, next: &mut dyn Stage) -> Result<bool> {
        crate::io::check()?;
        if !self.rows[0].is_empty() && !next.done() && !next.batch(self)? {
            for row in 0..self.rows() {
                self.push(row, next)?;
                if next.done() {
                    break;
                }
            }
        }
        self.rows.iter_mut().for_each(Vec::clear);
        Ok(!next.done())
    }

    /// The column at `position`, and the row of it in each pair.
    fn place(&self, position: usize) -> (&'a Column, &[u32]) {
        let width = self.sides[0].columns.len();
        match position < width {
            true => (&self.sides[0].columns[position], &self.rows[0]),
            false => (&self.sides[1].columns[position - width], &self.rows[1]),
        }
    }

    fn joint(&self, row: usize) -> Joint<'a> {
        Joint {
            sides: self.sides,
            rows: [self.rows[0][row], self.rows[1][row]],
        }
    }
}

impl Batch for Pairs<'_> {
    fn rows(&self) -> usize {
        self.rows[0].len()
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        let (column, rows) = self.place(position);
        fn gathered<T: Copy>(values: &[T], column: &Column, rows: &[u32]) -> Cow<'static, [T]> {
            match &column.nulls {
                None if !rows.contains(&NONE) => rows.iter().map(|row| values[*row as usize]).collect(),
                _ => {
                    let held = |row: &&u32| **row != NONE && !column.is_null(**row as usize);
                    rows.iter().filter(held).map(|row| values[*row as usize]).collect()
                }
            }
        }
        Ok(match &column.values {
            Values::Empty => Slice::Int64(Cow::Owned(Vec::new())),
            Values::Int(values) => Slice::Int64(gathered(values, column, rows)),
            Values::Float(values) => Slice::Double(gathered(values, column, rows)),
            Values::Decimal(values, scale) => Slice::Decimal64(gathered(values, column, rows), (*scale).into()),
            _ => Slice::Other(Box::new(move |row| self.value(position, row))),
        })
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        let (column, rows) = self.place(position);
        match rows[row] {
            NONE => Value::Null,
            row => column.value(row as usize),
        }
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        let (column, rows) = self.place(position);
        rows[row] == NONE || column.is_null(rows[row] as usize)
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(&self.joint(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        f(&self.joint(row))
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        let (column, rows) = self.place(position);
        let Values::Coded(words) = &column.values else {
            return None;
        };
        let code = |row: &u32| match *row == NONE || column.is_null(*row as usize) {
            true => NULL_CODE,
            false => words.codes[*row as usize],
        };
        // A grouping goes through the words of each batch.
        if words.words.len() > rows.len() {
            return None;
        }
        Some(Coded {
            codes: rows.iter().map(code).collect(),
            words: words.words.iter().map(|word| &**word).collect(),
            untyped: false,
        })
    }
}

/// A pair as a row: the left's values, then the right's.
struct Joint<'a> {
    sides: &'a [Side; 2],
    rows: [u32; 2],
}

impl Record for Joint<'_> {
    fn len(&self) -> usize {
        self.sides[0].columns.len() + self.sides[1].columns.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        let width = self.sides[0].columns.len();
        let (side, at) = if position < width {
            (0, position)
        } else {
            (1, position - width)
        };
        match (self.rows[side], self.sides[side].columns.get(at)) {
            (NONE, _) | (_, None) => Value::Null,
            (row, Some(column)) => column.value(row as usize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::Blocks;
    use crate::native;
    use crate::pair::{self, Join, Pair};
    use crate::stage::testing::Gather;
    use crate::stage::{self, Select};
    use proptest::prelude::*;

    type Values = Vec<Vec<Value<'static>>>;

    /// How the rows of a side are given to a join.
    #[derive(Clone, Copy, Debug)]
    enum Given {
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
            proptest::collection::vec(prop_oneof![6 => one, 1 => Just(Value::Null)], rows).boxed()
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

    fn side() -> impl Strategy<Value = Values> {
        (0usize..40).prop_flat_map(|rows| {
            proptest::collection::vec(column(rows), 3).prop_map(move |columns| {
                (0..rows)
                    .map(|row| columns.iter().map(|column| column[row].clone()).collect())
                    .collect()
            })
        })
    }

    fn given() -> impl Strategy<Value = Given> {
        prop_oneof![Just(Given::Pushed), Just(Given::Batched), Just(Given::Selected)]
    }

    fn give(rows: &Values, names: [&str; 3], given: Given, mut port: Box<dyn Stage>) {
        let layout = Layout::named(names);
        if let Given::Selected = given {
            let plain = |name: &str| stage::Column {
                name: None,
                expr: Expr::Name(name.into()),
            };
            port = Box::new(Select::new(names.map(plain).into(), port));
        }
        port.start(&layout).unwrap();
        if let Given::Pushed = given {
            rows.iter().for_each(|row| port.push(row).unwrap());
        } else {
            // Two blocks, so that the second has other bounds and other words.
            let (first, second) = rows.split_at(rows.len() / 2);
            for half in [first, second] {
                let mut block = Blocks::default();
                half.iter().for_each(|row| block.push(row).unwrap());
                block.finish().unwrap();
                block.replay_on(&mut *port, &layout, 1).unwrap();
            }
        }
        port.finish().unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(3000))]

        /// A join by column gives the rows that `pair::Join` gives, in its order, whichever
        /// side ends first.
        #[test]
        fn a_join_by_column_gives_what_a_join_by_row_gives(
            sides in [side(), side()],
            kind in prop_oneof![Just(JoinKind::Inner), Just(JoinKind::Left), Just(JoinKind::Right), Just(JoinKind::Full)],
            keys in 1usize..3,
            worked in any::<bool>(),
            tested in any::<bool>(),
            givens in [given(), given()],
            right_first in any::<bool>(),
            early in any::<bool>(),
            batches in any::<bool>(),
        ) {
            let names = [["a", "b", "c"], ["d", "e", "f"]];
            let on = || -> Vec<Expr> {
                let key = |at: usize| match worked && at == 0 {
                    true => Expr::Compute(Box::new(move |row| Ok(row.record.get(at).owned()))),
                    false => Expr::Position(at),
                };
                (0..keys).map(key).collect()
            };
            let rest = || tested.then(|| Rc::new(|row: &dyn Record| Ok(row.get(2).infer() != row.get(5).infer())) as Rest);
            let order = if right_first { [1, 0] } else { [0, 1] };

            let gather = Gather::new(false);
            let expected = gather.rows.clone();
            let next = Box::new(Wide { gather, width: 6 });
            let join = Join { kind, left: on(), right: on(), shared: Vec::new(), suffix: String::new(), rest: rest() };
            let pair = Pair::new(Box::new(join), next);
            for side in order {
                let port = if side == 0 { pair::Port::left(&pair) } else { pair::Port::right(&pair) };
                give(&sides[side], names[side], Given::Pushed, Box::new(port));
            }

            let gather = Gather::new(batches);
            let found = gather.rows.clone();
            let mut joined = Joined::new(kind, [on(), on()], rest(), Box::new(gather));
            joined.most_early = if early { usize::MAX } else { 0 };
            let joined = Rc::new(RefCell::new(joined));
            for side in order {
                give(&sides[side], names[side], givens[side], Box::new(Port::new(&joined, side)));
            }
            prop_assert_eq!(&*found.borrow(), &*expected.borrow());
        }

        /// A `Select` of columns and of native expressions gives the same from a batch as
        /// from each row.
        #[test]
        fn a_select_gives_the_same_from_a_batch(rows in side()) {
            let gathered = |given: Given| {
                let gather = Gather::new(true);
                let found = gather.rows.clone();
                let sum = native::Expr::Binary(
                    native::Op::Add,
                    Box::new(native::Expr::Column("a".into())),
                    Box::new(native::Expr::Column("b".into())),
                );
                let columns = vec![
                    stage::Column { name: None, expr: Expr::Name("c".into()) },
                    stage::Column { name: Some("n".into()), expr: Expr::Native(sum, Box::new(|_| Ok(Value::Str("unsure".into())))) },
                    stage::Column { name: None, expr: Expr::Name("a".into()) },
                ];
                give(&rows, ["a", "b", "c"], given, Box::new(Select::new(columns, Box::new(gather))));
                let rows = found.borrow().clone();
                rows
            };
            prop_assert_eq!(gathered(Given::Pushed), gathered(Given::Batched));
        }
    }

    /// A `Gather` of rows of `width` values, whose layout does not give how many they have.
    struct Wide {
        gather: Gather,
        width: usize,
    }

    impl Stage for Wide {
        fn start(&mut self, _: &Layout) -> Result<()> {
            self.gather.width = self.width;
            Ok(())
        }

        fn push(&mut self, record: &dyn Record) -> Result<()> {
            self.gather.push(record)
        }

        fn finish(&mut self) -> Result<()> {
            Ok(())
        }
    }
}

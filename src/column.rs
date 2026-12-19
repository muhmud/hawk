//! Columns in memory that grow a value or a batch at a time.

use std::borrow::Cow;
use std::collections::HashMap;

use anyhow::Result;
use jiff::civil::Date;

use crate::bits::Bits;
use crate::blocks::BLOCK;
use crate::decimal::Decimal;
use crate::record::Record;
use crate::scalar::Scalar;
use crate::stage::{Batch, Coded, Slice, Stage, NULL_CODE};
use crate::value::Value;

/// The values of a column for every row, with a stand-in for a null.
#[derive(Default)]
pub enum Values {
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
pub struct Words {
    pub codes: Vec<u32>,
    pub words: Vec<Box<str>>,
    known: HashMap<Box<str>, u32, foldhash::fast::FixedState>,
}

/// The values of a column, held by their kind as long as they have one.
#[derive(Default)]
pub struct Column {
    rows: usize,
    pub values: Values,
    /// Whether each row is null, if one is. `Values::Empty` goes without.
    pub nulls: Option<Vec<bool>>,
}

impl Column {
    pub fn push(&mut self, value: Value<'_>) {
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

    pub fn is_null(&self, row: usize) -> bool {
        match &self.nulls {
            Some(nulls) => nulls[row],
            None => matches!(self.values, Values::Empty),
        }
    }

    pub fn value(&self, row: usize) -> Value<'_> {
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

    /// Adds the column of `batch` at `position`, whose untyped text is taken as what it reads
    /// as; see `Value::infer()`.
    pub fn extend(&mut self, batch: &dyn Batch, position: usize) -> Result<()> {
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
            _ => (0..batch.rows()).for_each(|row| self.push(batch.value(position, row).infer())),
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
    pub fn ints(&self) -> Option<&[i64]> {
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

/// Rows held by column until there are enough for a batch.
pub struct Held {
    columns: Vec<Column>,
    rows: usize,
}

impl Held {
    pub fn new(width: usize) -> Held {
        Held {
            columns: (0..width).map(|_| Column::default()).collect(),
            rows: 0,
        }
    }

    /// Adds a row, and gives the rows to `next` once they fill a batch.
    pub fn push(&mut self, row: &[Value<'_>], next: &mut dyn Stage) -> Result<()> {
        for (column, value) in self.columns.iter_mut().zip(row) {
            column.push(value.borrowed());
        }
        self.rows += 1;
        match self.rows < BLOCK {
            true => Ok(()),
            false => self.give(next),
        }
    }

    /// Gives the rows there are to `next`.
    pub fn give(&mut self, next: &mut dyn Stage) -> Result<()> {
        if self.rows > 0 && !next.batch(self)? {
            for row in 0..self.rows {
                if next.done() {
                    break;
                }
                Batch::push(self, row, next)?;
            }
        }
        *self = Held::new(self.columns.len());
        Ok(())
    }
}

impl Batch for Held {
    fn rows(&self) -> usize {
        self.rows
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        fn held<'a, T: Copy>(values: &'a [T], nulls: &Option<Vec<bool>>) -> Cow<'a, [T]> {
            match nulls {
                None => Cow::Borrowed(values),
                Some(nulls) => {
                    let held = values.iter().zip(nulls).filter(|(_, null)| !**null);
                    held.map(|(value, _)| *value).collect()
                }
            }
        }
        let column = &self.columns[position];
        Ok(match &column.values {
            Values::Empty => Slice::Int64(Cow::Owned(Vec::new())),
            Values::Int(values) => Slice::Int64(held(values, &column.nulls)),
            Values::Float(values) => Slice::Double(held(values, &column.nulls)),
            Values::Decimal(values, scale) => Slice::Decimal64(held(values, &column.nulls), (*scale).into()),
            _ => Slice::Other(Box::new(|row| column.value(row).infer())),
        })
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        self.columns
            .get(position)
            .map_or(Value::Null, |column| column.value(row))
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        self.columns[position].is_null(row)
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        let nulls = self.columns[position].nulls.as_ref()?;
        Some(Bits::of(nulls.len(), |row| nulls[row]))
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(&HeldRow { of: self, row })
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        f(&HeldRow { of: self, row })
    }
}

struct HeldRow<'a> {
    of: &'a Held,
    row: usize,
}

impl Record for HeldRow<'_> {
    fn len(&self) -> usize {
        self.of.columns.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.of.value(position, self.row)
    }
}

//! Stages that depend on the order of rows.

use std::cmp::Ordering;

use anyhow::Result;

use crate::group::compare;
use crate::record::{Keeper, Kept, Layout, Record, Row};
use crate::rows::Rows;
use crate::stage::{Expr, Reader, Stage};
use crate::value::Value;

/// One column that a `Sort` orders by.
pub struct SortKey {
    pub expr: Expr,
    pub direction: Direction,
}

/// How one key orders rows: from low to high unless `descending`, and with nulls after
/// every other value unless `nulls_first`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Direction {
    pub descending: bool,
    pub nulls_first: bool,
}

/// Passes on every row once the input is over, ordered by the key columns: by the first,
/// then among rows that are equal in it by the second, and so on. Rows that are equal in
/// every key keep their input order. A null is after every other value.
///
/// NOTE: this holds every row in memory until the input ends, unless it has a `limit`.
pub struct Sort {
    /// How many rows are passed on, when only the first so many are wanted. No more
    /// than `LIMIT_SLACK` times as many are then held.
    limit: Option<usize>,
    keys: Vec<SortKey>,
    readers: Vec<Reader>,
    /// Whether each key is descending.
    descending: Vec<Direction>,
    layout: Layout,
    /// The rows held, in the order they arrived.
    rows: Rows,
    /// The values of the keys of each row, inferred, as a row at the same place.
    keyed: Rows,
    next: Box<dyn Stage>,
}

impl Sort {
    pub fn new(keys: Vec<SortKey>, limit: Option<u64>, next: Box<dyn Stage>) -> Self {
        Sort {
            limit: limit.and_then(|limit| usize::try_from(limit).ok()),
            keys,
            readers: Vec::new(),
            descending: Vec::new(),
            layout: Layout::unknown(),
            rows: Rows::default(),
            keyed: Rows::default(),
            next,
        }
    }
}

impl Stage for Sort {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for key in std::mem::take(&mut self.keys) {
            self.readers.push(Reader::new(key.expr, layout)?.0);
            self.descending.push(key.direction);
        }
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut values = Vec::with_capacity(self.readers.len());
        for reader in &mut self.readers {
            values.push(reader.read(row)?.infer());
        }
        self.keyed.push(&values);
        self.rows.push(record);
        match self.limit {
            Some(limit) if self.rows.len() >= limit.max(LIMIT_FLOOR).saturating_mul(LIMIT_SLACK) => self.trim(),
            _ => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        let (rows, keyed) = (std::mem::take(&mut self.rows), std::mem::take(&mut self.keyed));
        for place in self.ordered(&keyed)? {
            self.next.push(&rows.get(place))?;
        }
        self.next.finish()
    }
}

/// A `Sort` with a limit orders its rows and drops those past the limit each time it
/// holds `LIMIT_SLACK` times the limit, or times `LIMIT_FLOOR` for a small limit.
const LIMIT_SLACK: usize = 2;
const LIMIT_FLOOR: usize = 1024;

impl Sort {
    /// The places of the rows of `keyed` in order, and with a limit only the first so
    /// many. The places are sorted, and the rows stay where they are.
    fn ordered(&self, keyed: &Rows) -> Result<Vec<usize>> {
        let width = self.descending.len();
        let mut values: Vec<Value<'_>> = Vec::with_capacity(keyed.len() * width);
        for row in keyed.iter() {
            values.extend((0..width).map(|position| row.value(position)));
        }
        let mut places = match bytes::ordered(&values, &self.descending) {
            Some(places) => places,
            None => {
                let keys = |place: usize| &values[place * width..(place + 1) * width];
                let mut failure = None;
                let mut places: Vec<usize> = (0..keyed.len()).collect();
                places.sort_by(|a, b| {
                    order("sort", keys(*a), keys(*b), &self.descending).unwrap_or_else(|error| {
                        failure.get_or_insert(error);
                        Ordering::Equal
                    })
                });
                if let Some(failure) = failure {
                    return Err(failure);
                }
                places
            }
        };
        if let Some(limit) = self.limit {
            places.truncate(limit);
        }
        Ok(places)
    }

    /// Keeps only the first `limit` rows in order, for a sort that has a limit.
    fn trim(&mut self) -> Result<()> {
        let places = self.ordered(&self.keyed)?;
        let (mut rows, mut keyed) = (Rows::default(), Rows::default());
        for place in places {
            rows.push(&self.rows.get(place));
            keyed.push(&self.keyed.get(place));
        }
        (self.rows, self.keyed) = (rows, keyed);
        Ok(())
    }
}

/// Orders two rows by their key values, which must be inferred, for the stage called
/// `user`, with a `Direction` for each key.
pub fn order(user: &str, a: &[Value<'_>], b: &[Value<'_>], directions: &[Direction]) -> Result<Ordering> {
    for ((a, b), direction) in a.iter().zip(b).zip(directions) {
        let nulls = |null: Ordering| if direction.nulls_first { null.reverse() } else { null };
        let order = match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => return Ok(nulls(Ordering::Greater)),
            (_, Value::Null) => return Ok(nulls(Ordering::Less)),
            _ => compare(user, a, b)?,
        };
        match (order, direction.descending) {
            (Ordering::Equal, _) => {}
            (order, true) => return Ok(order.reverse()),
            (order, false) => return Ok(order),
        }
    }
    Ok(Ordering::Equal)
}

/// Drops the first `count` rows and passes on the rest.
pub struct Skip {
    count: u64,
    next: Box<dyn Stage>,
}

impl Skip {
    pub fn new(count: u64, next: Box<dyn Stage>) -> Self {
        Skip { count, next }
    }
}

impl Stage for Skip {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if self.count > 0 {
            self.count -= 1;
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

/// Which rows a `Keep` holds on to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeptRows {
    /// The last this many.
    Tail(usize),
    /// This many chosen at random, each row as likely as any other.
    Sample(usize),
}

/// Holds a number of rows and passes them on, in the order they arrived, when the input
/// ends.
pub struct Keep {
    rows: KeptRows,
    /// The rows held, each with the count of rows that had arrived when it did.
    held: std::collections::VecDeque<(u64, Kept)>,
    keeper: Keeper,
    seen: u64,
    random: Random,
    next: Box<dyn Stage>,
}

impl Keep {
    pub fn new(rows: KeptRows, seed: Option<u64>, next: Box<dyn Stage>) -> Self {
        Keep {
            rows,
            held: Default::default(),
            keeper: Keeper::default(),
            seen: 0,
            random: Random::new(seed),
            next,
        }
    }
}

impl Stage for Keep {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.seen += 1;
        let mut kept = || self.keeper.keep(record);
        match self.rows {
            KeptRows::Tail(0) | KeptRows::Sample(0) => {}
            KeptRows::Tail(count) => {
                if self.held.len() == count {
                    self.held.pop_front();
                }
                self.held.push_back((self.seen, kept()));
            }
            KeptRows::Sample(count) if self.held.len() < count => self.held.push_back((self.seen, kept())),
            KeptRows::Sample(count) => {
                let place = (self.random.fraction() * self.seen as f64) as usize;
                if place < count {
                    self.held[place] = (self.seen, kept());
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let mut held: Vec<_> = std::mem::take(&mut self.held).into();
        held.sort_by_key(|(arrived, _)| *arrived);
        for (_, row) in &held {
            self.next.push(row)?;
        }
        self.next.finish()
    }
}

/// Passes on each row with a probability of `fraction`.
pub struct Sample {
    fraction: f64,
    random: Random,
    next: Box<dyn Stage>,
}

impl Sample {
    pub fn new(fraction: f64, seed: Option<u64>, next: Box<dyn Stage>) -> Self {
        Sample {
            fraction,
            random: Random::new(seed),
            next,
        }
    }
}

impl Stage for Sample {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        match self.random.fraction() < self.fraction {
            true => self.next.push(record),
            false => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// A source of random numbers for sampling (SplitMix64). With a seed it gives the same
/// numbers each run, and without one it is seeded from the clock.
struct Random(u64);

impl Random {
    fn new(seed: Option<u64>) -> Self {
        let clock = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos() as u64)
        };
        Random(seed.unwrap_or_else(clock))
    }

    /// A number from 0 up to but not including 1.
    fn fraction(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((mixed ^ (mixed >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Passes on the first `count` rows and drops the rest.
pub struct Head {
    count: u64,
    next: Box<dyn Stage>,
}

impl Head {
    pub fn new(count: u64, next: Box<dyn Stage>) -> Self {
        Head { count, next }
    }
}

impl Stage for Head {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        self.count -= 1;
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }

    fn done(&self) -> bool {
        self.count == 0 || self.next.done()
    }
}

/// Sort keys as bytes that compare as `order()` orders their values, so that a sort
/// compares bytes rather than values.
///
/// Glossary:
///   class    what the values of one key column are, which decides how each is written,
///            e.g. `Class::Whole` for a column of whole numbers
///   key      the bytes of one row: each of its key columns, then its place
///
/// NOTE: a column that holds anything a class does not cover, such as a date or a big
/// decimal, gives `None`, and the sort compares values, which also reports a column it
/// cannot order. Each class must order as `group::compare()` does.
mod bytes {
    use crate::decimal::Decimal;
    use crate::scalar::Scalar;
    use crate::value::Value;

    use super::Direction;

    /// The values of one key column that are not null, as they are written.
    #[derive(Clone, Copy, PartialEq)]
    enum Number {
        /// None yet, or none at all.
        Nothing,
        /// Whole numbers, as 8 bytes.
        Whole,
        /// Whole numbers and small decimals, as 16-byte mantissas of this scale.
        Decimal(u8),
        /// Floats, and whole numbers that a float holds exactly, as the 8 bytes of a float.
        Float,
    }

    /// The largest whole number that a float holds exactly, either side of zero.
    const EXACT: i64 = 1 << 53;

    #[derive(Clone, Copy)]
    struct Class {
        number: Number,
        text: bool,
        truth: bool,
    }

    /// The class of each column of `values`, which holds `width` values a row, or `None`
    /// if a column holds a value no class covers, or values `order()` cannot compare.
    fn classes(values: &[Value<'_>], width: usize) -> Option<Vec<Class>> {
        let mut classes = vec![
            Class {
                number: Number::Nothing,
                text: false,
                truth: false,
            };
            width
        ];
        for (place, value) in values.iter().enumerate() {
            let class = &mut classes[place % width];
            let number = match value {
                Value::Null => continue,
                Value::Str(_) => {
                    class.text = true;
                    continue;
                }
                Value::Bool(_) => {
                    class.truth = true;
                    continue;
                }
                Value::Int(value) => match class.number {
                    Number::Float if value.unsigned_abs() > EXACT as u64 => return None,
                    Number::Nothing => Number::Whole,
                    number => number,
                },
                Value::Scalar(Scalar::Decimal(Decimal::Small(_, scale))) => match class.number {
                    Number::Nothing | Number::Whole => Number::Decimal(*scale),
                    Number::Decimal(other) => Number::Decimal(other.max(*scale)),
                    Number::Float => return None,
                },
                Value::Float(_) => match class.number {
                    Number::Nothing | Number::Float => Number::Float,
                    Number::Whole => Number::Float,
                    Number::Decimal(_) => return None,
                },
                _ => return None,
            };
            class.number = number;
        }
        // Whole numbers seen before the first float must also be exact as floats.
        for (place, value) in values.iter().enumerate() {
            if let (Number::Float, Value::Int(value)) = (classes[place % width].number, value) {
                if value.unsigned_abs() > EXACT as u64 {
                    return None;
                }
            }
        }
        let mixed = |class: &Class| class.truth && (class.text || class.number != Number::Nothing);
        (!classes.iter().any(mixed)).then_some(classes)
    }

    /// Writes `value`, which is not null, as `class` has it.
    fn write(value: &Value<'_>, class: Class, key: &mut Vec<u8>) {
        match (value, class.number) {
            (Value::Str(text), _) => {
                key.push(2);
                for byte in text.bytes() {
                    match byte {
                        0 | 1 => key.extend_from_slice(&[1, byte + 1]),
                        byte => key.push(byte),
                    }
                }
                key.push(0);
            }
            (Value::Bool(truth), _) => key.extend_from_slice(&[3, u8::from(*truth)]),
            (Value::Int(value), Number::Whole) => {
                key.push(1);
                key.extend_from_slice(&((*value as u64) ^ (1 << 63)).to_be_bytes());
            }
            (Value::Int(value), Number::Float) => float(*value as f64, key),
            (Value::Float(value), _) => float(*value, key),
            (value, Number::Decimal(scale)) => {
                let mantissa = match value {
                    Value::Int(value) => i128::from(*value) * 10i128.pow(u32::from(scale)),
                    Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, own))) => {
                        i128::from(*mantissa) * 10i128.pow(u32::from(scale - own))
                    }
                    _ => unreachable!("classes() admits only whole numbers and small decimals here"),
                };
                key.push(1);
                key.extend_from_slice(&((mantissa as u128) ^ (1 << 127)).to_be_bytes());
            }
            _ => unreachable!("classes() admits no other value"),
        }
    }

    /// Writes a float so that its bytes order as `f64::total_cmp()` orders floats.
    fn float(value: f64, key: &mut Vec<u8>) {
        let bits = value.to_bits();
        let ordered = match bits >> 63 {
            1 => !bits,
            _ => bits ^ (1 << 63),
        };
        key.push(1);
        key.extend_from_slice(&ordered.to_be_bytes());
    }

    /// The places of the rows in order, where `values` holds each row's key values, one
    /// for each of `directions`, or `None` if they cannot be written as bytes.
    pub fn ordered(values: &[Value<'_>], directions: &[Direction]) -> Option<Vec<usize>> {
        let width = directions.len();
        let rows = values.len() / width.max(1);
        if width == 0 || rows > u32::MAX as usize {
            return None;
        }
        let classes = classes(values, width)?;
        let mut bytes: Vec<u8> = Vec::new();
        let mut ends: Vec<usize> = Vec::with_capacity(rows);
        for (row, keys) in values.chunks(width).enumerate() {
            for ((value, class), direction) in keys.iter().zip(&classes).zip(directions) {
                // A null is after every other value, in either direction, unless it is to
                // come first.
                if *value == Value::Null {
                    bytes.push(if direction.nulls_first { 0 } else { 2 });
                    continue;
                }
                bytes.push(1);
                let start = bytes.len();
                write(value, *class, &mut bytes);
                if direction.descending {
                    bytes[start..].iter_mut().for_each(|byte| *byte = !*byte);
                }
            }
            // The place of the row makes every key differ, and keeps rows that are
            // equal in every key in the order they came.
            bytes.extend_from_slice(&(row as u32).to_be_bytes());
            ends.push(bytes.len());
        }
        let key = |row: usize| &bytes[if row == 0 { 0 } else { ends[row - 1] }..ends[row]];
        // A key that is no longer than 16 or 32 bytes is sorted as one or two whole
        // numbers, padded with zeros. Keys differ before either ends, as each ends with
        // the place of its row, so the padding does not change their order.
        let longest = (0..rows).map(|row| key(row).len()).max().unwrap_or(0);
        let wide = |row: usize, from: usize| {
            let mut padded = [0u8; 16];
            let key = key(row).get(from..).unwrap_or_default();
            let length = key.len().min(16);
            padded[..length].copy_from_slice(&key[..length]);
            u128::from_be_bytes(padded)
        };
        let places = |sorted: Vec<u32>| Some(sorted.into_iter().map(|row| row as usize).collect());
        if longest <= 16 {
            let mut sorted: Vec<(u128, u32)> = (0..rows).map(|row| (wide(row, 0), row as u32)).collect();
            sorted.sort_unstable_by_key(|(key, _)| *key);
            return places(sorted.into_iter().map(|(_, row)| row).collect());
        }
        if longest <= 32 {
            let mut sorted: Vec<(u128, u128, u32)> =
                (0..rows).map(|row| (wide(row, 0), wide(row, 16), row as u32)).collect();
            sorted.sort_unstable_by_key(|(high, low, _)| (*high, *low));
            return places(sorted.into_iter().map(|(.., row)| row).collect());
        }
        // A longer key is compared by its first 16 bytes, and by the rest where they tie.
        let mut sorted: Vec<(u128, u32)> = (0..rows).map(|row| (wide(row, 0), row as u32)).collect();
        sorted.sort_unstable_by(|(a, a_row), (b, b_row)| {
            a.cmp(b).then_with(|| key(*a_row as usize).cmp(key(*b_row as usize)))
        });
        places(sorted.into_iter().map(|(_, row)| row).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::Decimal;
    use crate::scalar::Scalar;

    /// Sorting by keys written as bytes gives the order that comparing values gives, for
    /// every mix of values the bytes cover, in every direction.
    #[test]
    fn keys_as_bytes_order_as_values_do() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let texts = ["", "a", "ab", "a\0", "a\u{1}", "a\u{1}b", "b", "é", "Z", "a b"];
        let columns: [&dyn Fn(u64) -> Value<'static>; 5] = [
            &|n| Value::Int((n % 7) as i64 - 3),
            &|n| match n % 3 {
                0 => Value::Int((n % 5) as i64 - 2),
                1 => Value::Scalar(Scalar::Decimal(Decimal::Small((n % 400) as i64 - 200, 2))),
                _ => Value::Scalar(Scalar::Decimal(Decimal::Small((n % 40) as i64 - 20, 1))),
            },
            &|n| match n % 2 {
                0 => Value::Int((n % 5) as i64 - 2),
                _ => Value::Float((n % 9) as f64 / 4.0 - 1.0),
            },
            &move |n| match n % 3 {
                0 => Value::Int((n % 4) as i64),
                _ => Value::Str(texts[(n % texts.len() as u64) as usize].into()),
            },
            &|n| Value::Bool(n % 2 == 0),
        ];
        for first in 0..columns.len() {
            for second in 0..columns.len() {
                for direction in 0..8u8 {
                    let directions = [
                        Direction {
                            descending: direction & 1 != 0,
                            nulls_first: direction & 2 != 0,
                        },
                        Direction {
                            descending: direction & 4 != 0,
                            nulls_first: false,
                        },
                    ];
                    let mut values = Vec::new();
                    for _ in 0..500 {
                        for column in [first, second] {
                            let n = random();
                            values.push(match n % 11 {
                                0 => Value::Null,
                                _ => columns[column](n / 11),
                            });
                        }
                    }
                    let mut expected: Vec<usize> = (0..500).collect();
                    expected.sort_by(|a, b| {
                        order(
                            "test",
                            &values[a * 2..a * 2 + 2],
                            &values[b * 2..b * 2 + 2],
                            &directions,
                        )
                        .unwrap()
                    });
                    let found = bytes::ordered(&values, &directions).expect("these values are written as bytes");
                    assert_eq!(found, expected, "columns {first} and {second}, directions {direction}");
                }
            }
        }
    }

    /// A column that bytes do not cover is left to the comparison of values.
    #[test]
    fn keys_that_bytes_do_not_cover_are_left_to_values() {
        let direction = [Direction::default()];
        let mixed = [Value::Bool(true), Value::Int(1)];
        assert!(bytes::ordered(&mixed, &direction).is_none());
        let wide = [Value::Int(i64::MAX), Value::Float(1.5)];
        assert!(bytes::ordered(&wide, &direction).is_none());
        let date = [Value::Scalar(Scalar::Date(jiff::civil::date(2024, 3, 1)))];
        assert!(bytes::ordered(&date, &direction).is_none());
    }
}

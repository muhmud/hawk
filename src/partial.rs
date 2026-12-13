//! Aggregates that a thread other than the program's works out for a run of rows, such
//! as a row group of a Parquet file, for the grouping stage to merge.
//!
//! Glossary:
//!   partial  what the stages after a reader ask to be worked out: the tests of their
//!            `where`s and a select of aggregates; see `Stage::partial()`
//!   tally    the groups of one run of rows with the aggregates of each, in the order
//!            the groups were first seen; see `Stage::merge()`
//!
//! NOTE: a tally must merge to what the stages would have made of the batch, so
//! `tally()` gives up on anything else: a row Lua must work out, a float, a key that
//! is not a `Part`.

use std::borrow::Cow;
use std::hash::{BuildHasher, Hasher};

use crate::group::{Kind, Part};
use crate::native::{self, Evaluated, Vector};
use crate::record::Layout;
use crate::stage::{picked, Batch, Coded, Slice};
use crate::value::Value;

/// What the stages after a reader work out without Lua; see `Stage::partial()`.
#[derive(Clone, Debug)]
pub struct Partial {
    /// The tests of the `where`s before the grouping, in order.
    pub tests: Vec<native::Expr>,
    /// The names of the input's columns, which `tests` and `Of::Native` read.
    pub names: Vec<String>,
    /// The positions of the key columns.
    pub keys: Vec<usize>,
    pub aggregates: Vec<(Kind, Of)>,
}

/// What an aggregate of a `Partial` is of.
#[derive(Clone, Debug)]
pub enum Of {
    /// Every row, as for `count()`.
    Rows,
    Column(usize),
    Native(native::Expr),
}

/// One aggregate of one group of a `Tally`.
#[derive(Debug)]
pub enum Tallied {
    Count(i64),
    /// A sum of whole numbers.
    Whole(i128),
    /// A sum of decimals, as a mantissa of the scale given.
    Decimal(i128, u8),
    /// The least or greatest whole number, or decimal mantissa with its scale.
    Bound(i64, Option<u8>),
    /// The total, the total of the sizes and the count of whole numbers, or of decimal
    /// mantissas with their scale, for an average.
    Average {
        total: i128,
        reach: u128,
        count: u64,
        scale: Option<u8>,
    },
    /// No value, as for the sum or least value of no rows.
    Nothing,
}

/// The groups of a run of rows, each with its key and its aggregates.
#[derive(Debug)]
pub struct Tally {
    pub groups: Vec<(Box<[Part]>, Vec<Tallied>)>,
}

/// The values an aggregate takes in, for every row, with whether each row is null,
/// which an aggregate passes over as `Accumulator::step()` does.
enum Input<'a> {
    Rows,
    Whole(Cow<'a, [i64]>, Option<Vec<bool>>),
    Decimal(Cow<'a, [i64]>, u8, Option<Vec<bool>>),
    /// Values of another kind, which only a count takes.
    Other(Vec<bool>),
}

/// The tally of `batch` for `partial`, or `None` if it is not certain to merge to what
/// the stages would make of the batch.
pub fn tally(partial: &Partial, batch: &dyn Batch) -> Option<Tally> {
    let layout = Layout::named(partial.names.clone());
    // The rows that the tests pass, as places in `batch`.
    let mut rows: Option<Vec<u32>> = None;
    for test in &partial.tests {
        let choice = match &rows {
            None => native::choose(test, batch, &layout).ok()??,
            Some(rows) => native::choose(test, &*picked(batch, rows), &layout).ok()??,
        };
        if !choice.unsure.is_empty() {
            return None;
        }
        rows = Some(match rows {
            None => choice.chosen,
            Some(rows) => choice.chosen.iter().map(|row| rows[*row as usize]).collect(),
        });
    }
    let chosen = rows.as_ref().map(|rows| picked(batch, rows));
    let view: &dyn Batch = match &chosen {
        Some(chosen) => &**chosen,
        None => batch,
    };
    let count = view.rows();
    // The group of each row.
    let hasher = foldhash::fast::FixedState::default();
    let mut table: hashbrown::HashTable<(Box<[Part]>, usize)> = hashbrown::HashTable::new();
    let mut keys: Vec<Box<[Part]>> = Vec::new();
    let mut places = Vec::with_capacity(count);
    let mut find = |key: &[Value<'_>]| -> Option<usize> {
        let mut hashing = hasher.build_hasher();
        if !key.iter().all(|value| Part::feed(value, &mut hashing)) {
            return None;
        }
        let hash = hashing.finish();
        let same = |(parts, _): &(Box<[Part]>, usize)| parts.iter().zip(key).all(|(part, value)| part.is(value));
        Some(match table.find(hash, same) {
            Some((_, place)) => *place,
            None => {
                let parts: Box<[Part]> = key.iter().map(Part::of).collect();
                keys.push(parts.clone());
                table.insert_unique(hash, (parts, keys.len() - 1), |(parts, _)| Part::hashed(parts, &hasher));
                keys.len() - 1
            }
        })
    };
    // With one key of coded text, the group of each code is found once, as its first
    // row is met.
    let coded = match partial.keys[..] {
        [position] => view.codes(position),
        _ => None,
    };
    match &coded {
        Some(Coded { codes, words }) => {
            let mut found = vec![usize::MAX; words.len() + 1];
            for code in codes.iter() {
                let slot = (*code as usize).min(words.len());
                if found[slot] == usize::MAX {
                    found[slot] = match words.get(slot) {
                        Some(word) => find(&[Value::Str(Cow::Borrowed(word))])?,
                        None => find(&[Value::Null])?,
                    };
                }
                places.push(found[slot]);
            }
        }
        None => {
            let mut key = Vec::with_capacity(partial.keys.len());
            for row in 0..count {
                key.clear();
                key.extend(partial.keys.iter().map(|position| view.value(*position, row)));
                places.push(find(&key)?);
            }
        }
    }
    // With no key columns there is one group, even of no rows.
    if partial.keys.is_empty() && keys.is_empty() {
        keys.push(Box::new([]));
    }
    let mut columns: Vec<Vec<Tallied>> = Vec::new();
    for (kind, of) in &partial.aggregates {
        let input = match of {
            Of::Rows => Input::Rows,
            Of::Column(position) => column(view, *position, *kind)?,
            Of::Native(expr) => match native::evaluate(expr, view, &layout).ok()?? {
                Evaluated { unsure: Some(_), .. } => return None,
                Evaluated {
                    vector: Vector::Int(values),
                    nulls,
                    ..
                } => Input::Whole(values, nulls),
                Evaluated {
                    vector: Vector::Decimal(values, scale),
                    nulls,
                    ..
                } => Input::Decimal(values, scale, nulls),
                Evaluated { nulls: Some(nulls), .. } if *kind == Kind::Count => Input::Other(nulls),
                _ if *kind == Kind::Count => Input::Rows,
                _ => return None,
            },
        };
        columns.push(tallied(*kind, &input, &places, keys.len())?);
    }
    let mut groups: Vec<(Box<[Part]>, Vec<Tallied>)> = keys.into_iter().map(|key| (key, Vec::new())).collect();
    for column in columns {
        for ((_, tallied), value) in groups.iter_mut().zip(column) {
            tallied.push(value);
        }
    }
    Some(Tally { groups })
}

/// The column at `position` as an aggregate of `kind` takes it.
fn column(view: &dyn Batch, position: usize, kind: Kind) -> Option<Input<'_>> {
    let rows = view.rows();
    let nulls = || (0..rows).map(|row| view.is_null(position, row)).collect::<Vec<_>>();
    // The values of a column with nulls, each put in its row.
    let spread = |values: &[i64], nulls: &[bool]| -> Vec<i64> {
        let mut next = values.iter();
        nulls
            .iter()
            .map(|null| if *null { 0 } else { next.next().copied().unwrap_or(0) })
            .collect()
    };
    let wide = |values: Vec<i64>, scale: Option<i64>| -> Option<Input<'static>> {
        let nulls = (values.len() < rows).then(nulls);
        let values = match &nulls {
            Some(nulls) => spread(&values, nulls),
            None => values,
        };
        Some(match scale {
            None => Input::Whole(values.into(), nulls),
            Some(scale) => Input::Decimal(values.into(), u8::try_from(scale).ok()?, nulls),
        })
    };
    Some(match view.column(position).ok()? {
        Slice::Int64(values) if values.len() == rows => Input::Whole(values, None),
        Slice::Decimal64(values, scale) if values.len() == rows => {
            Input::Decimal(values, u8::try_from(scale).ok()?, None)
        }
        Slice::Int64(values) => wide(values.into_owned(), None)?,
        Slice::Int32(values) => wide(values.iter().map(|value| i64::from(*value)).collect(), None)?,
        Slice::Decimal64(values, scale) => wide(values.into_owned(), Some(scale))?,
        Slice::Decimal32(values, scale) => wide(values.iter().map(|value| i64::from(*value)).collect(), Some(scale))?,
        Slice::Decimal128(values, scale) => {
            let mantissas: Option<Vec<i64>> = values.iter().map(|value| i64::try_from(*value).ok()).collect();
            wide(mantissas?, Some(scale))?
        }
        _ if kind == Kind::Count => Input::Other(nulls()),
        _ => return None,
    })
}

/// The aggregate of `kind` of each of `groups` groups, where `places` gives the group
/// of each row.
fn tallied(kind: Kind, input: &Input<'_>, places: &[usize], groups: usize) -> Option<Vec<Tallied>> {
    Some(match (kind, input) {
        (Kind::Count, Input::Other(nulls)) => {
            let mut counts = vec![0i64; groups];
            places
                .iter()
                .zip(nulls)
                .for_each(|(place, null)| counts[*place] += i64::from(!*null));
            counts.into_iter().map(Tallied::Count).collect()
        }
        (Kind::Count, Input::Whole(_, Some(nulls)) | Input::Decimal(_, _, Some(nulls))) => {
            let mut counts = vec![0i64; groups];
            places
                .iter()
                .zip(nulls)
                .for_each(|(place, null)| counts[*place] += i64::from(!*null));
            counts.into_iter().map(Tallied::Count).collect()
        }
        (Kind::Count, _) => {
            let mut counts = vec![0i64; groups];
            places.iter().for_each(|place| counts[*place] += 1);
            counts.into_iter().map(Tallied::Count).collect()
        }
        (Kind::Sum, Input::Whole(values, nulls) | Input::Decimal(values, _, nulls)) => {
            let mut runs: Vec<Option<i128>> = vec![None; groups];
            for (row, (place, value)) in places.iter().zip(values.iter()).enumerate() {
                if !nulls.as_ref().is_some_and(|nulls| nulls[row]) {
                    *runs[*place].get_or_insert(0) += i128::from(*value);
                }
            }
            let scale = match input {
                Input::Decimal(_, scale, _) => Some(*scale),
                _ => None,
            };
            runs.into_iter()
                .map(|run| match (run, scale) {
                    (None, _) => Tallied::Nothing,
                    (Some(run), None) => Tallied::Whole(run),
                    (Some(run), Some(scale)) => Tallied::Decimal(run, scale),
                })
                .collect()
        }
        (Kind::Avg, Input::Whole(values, nulls) | Input::Decimal(values, _, nulls)) => {
            let scale = match input {
                Input::Decimal(_, scale, _) => Some(*scale),
                _ => None,
            };
            let mut averages: Vec<Option<(i128, u128, u64)>> = vec![None; groups];
            for (row, (place, value)) in places.iter().zip(values.iter()).enumerate() {
                if !nulls.as_ref().is_some_and(|nulls| nulls[row]) {
                    let (total, reach, count) = averages[*place].get_or_insert((0, 0, 0));
                    *total += i128::from(*value);
                    *reach += u128::from(value.unsigned_abs());
                    *count += 1;
                }
            }
            averages
                .into_iter()
                .map(|average| match average {
                    None => Tallied::Nothing,
                    Some((total, reach, count)) => Tallied::Average {
                        total,
                        reach,
                        count,
                        scale,
                    },
                })
                .collect()
        }
        (Kind::Min | Kind::Max, Input::Whole(values, nulls) | Input::Decimal(values, _, nulls)) => {
            let least = kind == Kind::Min;
            let mut bounds: Vec<Option<i64>> = vec![None; groups];
            for (row, (place, value)) in places.iter().zip(values.iter()).enumerate() {
                if nulls.as_ref().is_some_and(|nulls| nulls[row]) {
                    continue;
                }
                let bound = &mut bounds[*place];
                if bound.is_none_or(|bound| if least { *value < bound } else { *value > bound }) {
                    *bound = Some(*value);
                }
            }
            let scale = match input {
                Input::Decimal(_, scale, _) => Some(*scale),
                _ => None,
            };
            bounds
                .into_iter()
                .map(|bound| bound.map_or(Tallied::Nothing, |bound| Tallied::Bound(bound, scale)))
                .collect()
        }
        _ => return None,
    })
}

impl Tallied {
    /// What the grouping stage steps its accumulator with for a bound.
    pub fn bound(mantissa: i64, scale: Option<u8>) -> Value<'static> {
        match scale {
            None => Value::Int(mantissa),
            Some(scale) => Value::Scalar(crate::scalar::Scalar::Decimal(crate::decimal::Decimal::fit(
                i128::from(mantissa),
                i64::from(scale),
            ))),
        }
    }
}

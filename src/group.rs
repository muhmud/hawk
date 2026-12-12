//! Stages that tell rows apart by the values of some of their columns.
//!
//! Glossary:
//!   key          the values that place a row in a group, e.g. `ann` for `"customer"`
//!   group        the rows that have the same key
//!   aggregate    one value worked out from all the rows of a group, e.g. `sum("qty")`
//!   accumulator  the running state of one aggregate for one group

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};

use crate::record::{Layout, Record, Row};
use crate::scalar::{self, Op};
use crate::stage::{Expr, Reader, Stage};
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Rows, or with a column the rows where it is not null.
    Count,
    Sum,
    Avg,
    Min,
    Max,
    /// The first value that is not null.
    First,
    /// The last value that is not null.
    Last,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Count => "count",
            Kind::Sum => "sum",
            Kind::Avg => "avg",
            Kind::Min => "min",
            Kind::Max => "max",
            Kind::First => "first",
            Kind::Last => "last",
        }
    }
}

/// A column of a `Group`.
pub enum GroupExpr {
    /// A column that is part of the key.
    Key(Expr),
    /// An aggregate of the values of `Expr`. Only `Kind::Count` may have no `Expr`.
    Aggregate(Kind, Option<Expr>),
}

pub struct GroupColumn {
    /// The output name. When `None`, a key keeps the name it has in the input, and an
    /// aggregate has no name.
    pub name: Option<String>,
    pub expr: GroupExpr,
}

/// Gathers rows into groups by their key columns, and once the input is over passes on
/// one row for each group, in the order the groups were first seen. Without key columns
/// there is one group, which gives a row even when there are no input rows.
///
/// NOTE: this holds every group in memory until the input ends.
pub struct Group {
    columns: Vec<GroupColumn>,
    readers: Vec<Column>,
    layout: Layout,
    /// The place in `groups` of the group with each key; see `key()`.
    places: HashMap<String, usize>,
    groups: Vec<Members>,
    next: Box<dyn Stage>,
}

/// A `GroupColumn` resolved against the input layout.
enum Column {
    Key(Reader),
    Aggregate(Kind, Option<Reader>),
}

/// One group: its values for the key columns as its first row had them, and an
/// accumulator for each aggregate column.
struct Members {
    keys: Vec<Value<'static>>,
    accumulators: Vec<Accumulator>,
}

impl Group {
    pub fn new(columns: Vec<GroupColumn>, next: Box<dyn Stage>) -> Self {
        Group {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            places: HashMap::new(),
            groups: Vec::new(),
            next,
        }
    }

    fn members(&self, keys: Vec<Value<'static>>) -> Members {
        let accumulator = |column: &Column| match column {
            Column::Key(_) => None,
            Column::Aggregate(kind, _) => Some(Accumulator::new(*kind)),
        };
        Members {
            keys,
            accumulators: self.readers.iter().filter_map(accumulator).collect(),
        }
    }
}

impl Stage for Group {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in std::mem::take(&mut self.columns) {
            let (reader, inherited) = match column.expr {
                GroupExpr::Key(expr) => {
                    let (reader, name) = Reader::new(expr, layout)?;
                    (Column::Key(reader), name)
                }
                GroupExpr::Aggregate(kind, None) => (Column::Aggregate(kind, None), None),
                GroupExpr::Aggregate(kind, Some(expr)) => {
                    (Column::Aggregate(kind, Some(Reader::new(expr, layout)?.0)), None)
                }
            };
            names.push(column.name.or(inherited));
            self.readers.push(reader);
        }
        self.layout = layout.clone();
        self.next.start(&Layout::new(names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for column in &mut self.readers {
            match column {
                Column::Key(reader) => keys.push(reader.read(row)?),
                Column::Aggregate(_, None) => values.push(None),
                Column::Aggregate(_, Some(reader)) => values.push(Some(reader.read(row)?)),
            }
        }
        let key = key(&keys);
        let place = match self.places.get(&key) {
            Some(place) => *place,
            None => {
                let members = self.members(keys.iter().map(Value::owned).collect());
                self.groups.push(members);
                self.places.insert(key, self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        for (accumulator, value) in self.groups[place].accumulators.iter_mut().zip(values) {
            accumulator.step(value)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let keyed = self.readers.iter().any(|column| matches!(column, Column::Key(_)));
        if self.groups.is_empty() && !keyed {
            let members = self.members(Vec::new());
            self.groups.push(members);
        }
        for members in std::mem::take(&mut self.groups) {
            let mut keys = members.keys.into_iter();
            let mut accumulators = members.accumulators.into_iter();
            let value = |column: &Column| match column {
                Column::Key(_) => keys.next(),
                Column::Aggregate(..) => accumulators.next().map(|accumulator| accumulator.value()),
            };
            let values: Vec<Value> = self.readers.iter().filter_map(value).collect();
            self.next.push(&values)?;
        }
        self.next.finish()
    }
}

/// Text that is the same for two lists of values exactly when the values are equal as a
/// program sees them, so `7` and `007` from a CSV file give the same text and `7` and
/// `"7"` from a JSON file do not.
pub fn key(values: &[Value<'_>]) -> String {
    let mut key = String::new();
    for value in values {
        let value = value.borrowed().infer();
        let text = match &value {
            Value::Scalar(scalar) => scalar.canonical().into(),
            value => value.text(),
        };
        key.push_str(&format!("{}:{}:{text}", value.kind(), text.len()));
    }
    key
}

/// The running state of one aggregate for one group.
pub enum Accumulator {
    Count(i64),
    /// The sum is an integer until a value has a fractional part or the sum overflows.
    Sum(Number),
    /// A sum that has met a scalar; see `scalar::arithmetic()`.
    Total(Value<'static>),
    Avg {
        sum: f64,
        /// The sum once a value was a scalar, which `sum` is then no part of.
        exact: Option<Value<'static>>,
        count: u64,
    },
    Min(Option<Value<'static>>),
    Max(Option<Value<'static>>),
    First(Option<Value<'static>>),
    Last(Option<Value<'static>>),
}

#[derive(Clone, Copy)]
pub enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    fn float(self) -> f64 {
        match self {
            Number::Int(value) => value as f64,
            Number::Float(value) => value,
        }
    }
}

impl Accumulator {
    pub fn new(kind: Kind) -> Self {
        match kind {
            Kind::Count => Accumulator::Count(0),
            Kind::Sum => Accumulator::Sum(Number::Int(0)),
            Kind::Avg => Accumulator::Avg {
                sum: 0.0,
                exact: None,
                count: 0,
            },
            Kind::Min => Accumulator::Min(None),
            Kind::Max => Accumulator::Max(None),
            Kind::First => Accumulator::First(None),
            Kind::Last => Accumulator::Last(None),
        }
    }

    /// Takes in the value of one row. `None` is a row of an aggregate that has no
    /// column, which is a `count()`. A null value is skipped.
    pub fn step(&mut self, value: Option<Value<'_>>) -> Result<()> {
        let value = match value.map(Value::infer) {
            Some(Value::Null) => return Ok(()),
            Some(value) => value,
            None => Value::Bool(true),
        };
        let add = |user: &str, a: &Value<'_>, b: &Value<'_>| {
            scalar::arithmetic(Op::Add, a, b).map_err(|error| anyhow!("{user}: {error}"))
        };
        if let (Accumulator::Sum(sum), Value::Scalar(_)) = (&*self, &value) {
            *self = Accumulator::Total(match sum {
                Number::Int(0) => value.owned(),
                Number::Int(sum) => add("sum", &Value::Int(*sum), &value)?,
                Number::Float(sum) => add("sum", &Value::Float(*sum), &value)?,
            });
            return Ok(());
        }
        match self {
            Accumulator::Count(count) => *count += 1,
            Accumulator::Total(total) => *total = add("sum", total, &value)?,
            Accumulator::Avg { sum, exact, count } if exact.is_some() || matches!(value, Value::Scalar(_)) => {
                *exact = Some(match exact {
                    Some(exact) => add("avg", exact, &value)?,
                    None if *count == 0 => value.owned(),
                    None => add("avg", &Value::Float(*sum), &value)?,
                });
                *count += 1;
            }
            Accumulator::Sum(sum) => {
                *sum = match (*sum, number("sum", &value)?) {
                    (Number::Int(sum), Number::Int(value)) => match sum.checked_add(value) {
                        Some(sum) => Number::Int(sum),
                        None => Number::Float(sum as f64 + value as f64),
                    },
                    (sum, value) => Number::Float(sum.float() + value.float()),
                }
            }
            Accumulator::Avg { sum, count, .. } => {
                *sum += number("avg", &value)?.float();
                *count += 1;
            }
            Accumulator::Min(least) => {
                if !matches!(least, Some(least) if compare("min", least, &value)? != Ordering::Greater) {
                    *least = Some(value.owned());
                }
            }
            Accumulator::Max(most) => {
                if !matches!(most, Some(most) if compare("max", most, &value)? != Ordering::Less) {
                    *most = Some(value.owned());
                }
            }
            Accumulator::First(first) => {
                if first.is_none() {
                    *first = Some(value.owned());
                }
            }
            Accumulator::Last(last) => *last = Some(value.owned()),
        }
        Ok(())
    }

    /// The aggregate of the values taken in. With no values a count or sum is 0, and
    /// any other aggregate is null.
    pub fn value(&self) -> Value<'static> {
        match self {
            Accumulator::Count(count) => Value::Int(*count),
            Accumulator::Sum(Number::Int(sum)) => Value::Int(*sum),
            Accumulator::Sum(Number::Float(sum)) => Value::Float(*sum),
            Accumulator::Total(total) => total.clone(),
            Accumulator::Avg { count: 0, .. } => Value::Null,
            Accumulator::Avg {
                exact: Some(exact),
                count,
                ..
            } => scalar::arithmetic(Op::Div, exact, &Value::Int(*count as i64)).unwrap_or(Value::Null),
            Accumulator::Avg { sum, count, .. } => Value::Float(sum / *count as f64),
            Accumulator::Min(value)
            | Accumulator::Max(value)
            | Accumulator::First(value)
            | Accumulator::Last(value) => value.clone().unwrap_or(Value::Null),
        }
    }
}

/// `value` as a number, for the aggregate called `aggregate`. `value` must be inferred.
fn number(aggregate: &str, value: &Value<'_>) -> Result<Number> {
    match value {
        Value::Int(value) => Ok(Number::Int(*value)),
        Value::Float(value) => Ok(Number::Float(*value)),
        other => bail!("{aggregate}: \"{}\" is not a number", other.text()),
    }
}

/// Orders two inferred values, for the stage or aggregate called `user`. Numbers are
/// ordered by value, text by its bytes, and scalars as `scalar::compare()` orders them.
/// Nothing else can be ordered.
pub fn compare(user: &str, a: &Value<'_>, b: &Value<'_>) -> Result<Ordering> {
    Ok(match (a, b) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
            let float = |value: &Value| match value {
                Value::Int(value) => *value as f64,
                Value::Float(value) => *value,
                _ => unreachable!("both values are numbers"),
            };
            float(a).total_cmp(&float(b))
        }
        (Value::Str(a), Value::Str(b)) => a.cmp(b),
        (Value::Scalar(_), _) | (_, Value::Scalar(_)) if scalar::compare(a, b)?.is_some() => {
            scalar::compare(a, b)?.unwrap_or(Ordering::Equal)
        }
        _ => bail!(
            "{user}: cannot order \"{}\" ({}) and \"{}\" ({})",
            a.text(),
            a.kind(),
            b.text(),
            b.kind()
        ),
    })
}

/// Passes on the first row with each key, and drops the rows that repeat one. The key is
/// the listed columns, or without any the whole row.
///
/// NOTE: this holds every key in memory until the input ends.
pub struct Distinct {
    columns: Vec<Expr>,
    readers: Vec<Reader>,
    layout: Layout,
    seen: HashSet<String>,
    next: Box<dyn Stage>,
}

impl Distinct {
    pub fn new(columns: Vec<Expr>, next: Box<dyn Stage>) -> Self {
        Distinct {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            seen: HashSet::new(),
            next,
        }
    }
}

impl Stage for Distinct {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for column in std::mem::take(&mut self.columns) {
            self.readers.push(Reader::new(column, layout)?.0);
        }
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut values = Vec::new();
        for reader in &mut self.readers {
            values.push(reader.read(row)?);
        }
        if self.readers.is_empty() {
            values.push(row.fields());
        }
        match self.seen.insert(key(&values)) {
            true => self.next.push(record),
            false => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

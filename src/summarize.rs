//! `summarize()`: one row for each column of a stream, holding statistics of its values.
//!
//! Glossary:
//!   statistic  one column of the output, e.g. `nulls` or `median`; see `Statistic`
//!   class      what a value is for ordering, e.g. a number or text; values of one class
//!              order among themselves, and classes order by `class()`

use std::cmp::Ordering;
use std::collections::HashMap;

use anyhow::{bail, Result};

use crate::decimal::Decimal;
use crate::group::{compare, Accumulator, Kind};
use crate::record::{Layout, Record};
use crate::scalar::Scalar;
use crate::sort::bytes::{self, Plain};
use crate::sort::Direction;
use crate::stage::Stage;
use crate::value::Value;

/// A column of the output of `Summarize`, in the order the output has them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Statistic {
    /// The kinds of the values, in the order first seen, e.g. `integer, text`. A decimal
    /// gives its most places, e.g. `decimal(2)`.
    Type,
    /// The values that are not null.
    Count,
    /// The rows where the column is null or missing.
    Nulls,
    /// How many different values there are. Values that are equal are one, so `7` and
    /// `7.0` are one value.
    Distinct,
    Min,
    Max,
    /// The mean of a column of numbers, exact for decimals, as `avg()` gives it.
    Mean,
    /// The sample standard deviation of a column of numbers.
    Stddev,
    P25,
    Median,
    P75,
    /// The most common value. Of values as common, the first seen.
    Mode,
    /// The fewest characters a value is written in.
    Minlen,
    /// The most characters a value is written in.
    Maxlen,
}

impl Statistic {
    pub const ALL: [Statistic; 14] = [
        Statistic::Type,
        Statistic::Count,
        Statistic::Nulls,
        Statistic::Distinct,
        Statistic::Min,
        Statistic::Max,
        Statistic::Mean,
        Statistic::Stddev,
        Statistic::P25,
        Statistic::Median,
        Statistic::P75,
        Statistic::Mode,
        Statistic::Minlen,
        Statistic::Maxlen,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Statistic::Type => "type",
            Statistic::Count => "count",
            Statistic::Nulls => "nulls",
            Statistic::Distinct => "distinct",
            Statistic::Min => "min",
            Statistic::Max => "max",
            Statistic::Mean => "mean",
            Statistic::Stddev => "stddev",
            Statistic::P25 => "p25",
            Statistic::Median => "median",
            Statistic::P75 => "p75",
            Statistic::Mode => "mode",
            Statistic::Minlen => "minlen",
            Statistic::Maxlen => "maxlen",
        }
    }

    pub fn named(name: &str) -> Option<Statistic> {
        Statistic::ALL.into_iter().find(|statistic| statistic.name() == name)
    }

    /// Whether the statistic needs every value held until the input ends.
    fn holds(self) -> bool {
        matches!(
            self,
            Statistic::Distinct
                | Statistic::Min
                | Statistic::Max
                | Statistic::P25
                | Statistic::Median
                | Statistic::P75
                | Statistic::Mode
        )
    }
}

/// What `Summarize` has seen of one column.
struct Seen {
    name: String,
    /// The values that are not null, inferred, in the order seen. Empty unless a
    /// statistic holds them; see `Statistic::holds()`.
    values: Vec<Value<'static>>,
    count: usize,
    /// The kinds of the values in the order first seen, and for decimals the most places.
    kinds: Vec<(&'static str, u64)>,
    mean: Accumulator,
    stddev: Accumulator,
    /// Whether every value is a number, which `mean` and `stddev` need.
    numbers: bool,
    lengths: Option<(usize, usize)>,
}

impl Seen {
    fn new(name: String) -> Self {
        Seen {
            name,
            values: Vec::new(),
            count: 0,
            kinds: Vec::new(),
            mean: Accumulator::new(Kind::Avg),
            stddev: Accumulator::new(Kind::Stddev),
            numbers: true,
            lengths: None,
        }
    }
}

/// Passes on one row for each column of its input once the input ends, in the order of
/// the columns: a `column` holding its name, then the statistics asked for. A statistic
/// that does not apply to a column, such as the mean of text, is null.
///
/// NOTE: `Statistic::holds()` statistics hold every value of every column in memory
/// until the input ends.
pub struct Summarize {
    statistics: Vec<Statistic>,
    layout: Layout,
    columns: Vec<Seen>,
    /// The place in `columns` of each column by name, for records that name their own
    /// fields.
    places: HashMap<String, usize>,
    rows: usize,
    wants: Wants,
    next: Box<dyn Stage>,
}

/// What `Summarize::take()` keeps of each value, for the statistics asked for.
#[derive(Clone, Copy)]
struct Wants {
    kinds: bool,
    lengths: bool,
    /// The mean and the standard deviation.
    spread: bool,
    values: bool,
}

impl Summarize {
    /// A summary with `statistics`, which come out in the order of `Statistic::ALL`.
    pub fn new(statistics: Vec<Statistic>, next: Box<dyn Stage>) -> Self {
        let asked = |wanted: &[Statistic]| statistics.iter().any(|statistic| wanted.contains(statistic));
        let wants = Wants {
            kinds: asked(&[Statistic::Type]),
            lengths: asked(&[Statistic::Minlen, Statistic::Maxlen]),
            spread: asked(&[Statistic::Mean, Statistic::Stddev]),
            values: statistics.iter().any(|statistic| statistic.holds()),
        };
        Summarize {
            wants,
            statistics: Statistic::ALL
                .into_iter()
                .filter(|statistic| statistics.contains(statistic))
                .collect(),
            layout: Layout::unknown(),
            columns: Vec::new(),
            places: HashMap::new(),
            rows: 0,
            next,
        }
    }

    /// Takes in `value`, from the column at `place`.
    fn take(&mut self, place: usize, value: Value<'_>) -> Result<()> {
        let value = value.infer();
        if value == Value::Null {
            return Ok(());
        }
        let wants = self.wants;
        let seen = &mut self.columns[place];
        seen.count += 1;
        if wants.kinds {
            let (kind, places) = kind(&value);
            match seen.kinds.iter_mut().find(|(seen, _)| *seen == kind) {
                Some((_, most)) => *most = (*most).max(places),
                None => seen.kinds.push((kind, places)),
            }
        }
        if wants.lengths {
            let length = value.text().chars().count();
            seen.lengths = Some(match seen.lengths {
                None => (length, length),
                Some((least, most)) => (least.min(length), most.max(length)),
            });
        }
        if wants.spread {
            seen.numbers &= class(&value).0 == 0;
            if seen.numbers {
                seen.mean.step(Some(value.borrowed()))?;
                seen.stddev.step(Some(value.borrowed()))?;
            }
        }
        if wants.values {
            seen.values.push(value.owned());
        }
        Ok(())
    }

    /// The output row for `seen`.
    fn row(&self, seen: &Seen) -> Vec<Value<'static>> {
        let values = sorted(&seen.values);
        let fraction = |fraction: f64| percentile(&values, fraction);
        let mut row = vec![Value::Str(seen.name.clone().into())];
        for statistic in &self.statistics {
            row.push(match statistic {
                Statistic::Type if seen.kinds.is_empty() => Value::Null,
                Statistic::Type => {
                    let kinds: Vec<String> = seen
                        .kinds
                        .iter()
                        .map(|(kind, places)| match *kind {
                            "decimal" => format!("decimal({places})"),
                            kind => kind.to_string(),
                        })
                        .collect();
                    Value::Str(kinds.join(", ").into())
                }
                Statistic::Count => Value::Int(seen.count as i64),
                Statistic::Nulls => Value::Int((self.rows - seen.count) as i64),
                Statistic::Distinct => Value::Int(runs(&values).len() as i64),
                Statistic::Min => values.first().map_or(Value::Null, |value| (*value).clone()),
                Statistic::Max => values.last().map_or(Value::Null, |value| (*value).clone()),
                Statistic::Mean if seen.numbers => seen.mean.value(),
                Statistic::Stddev if seen.numbers => seen.stddev.value(),
                Statistic::Mean | Statistic::Stddev => Value::Null,
                Statistic::P25 => fraction(0.25),
                Statistic::Median => fraction(0.5),
                Statistic::P75 => fraction(0.75),
                Statistic::Mode => mode(&values),
                Statistic::Minlen => seen.lengths.map_or(Value::Null, |(least, _)| Value::Int(least as i64)),
                Statistic::Maxlen => seen.lengths.map_or(Value::Null, |(_, most)| Value::Int(most as i64)),
            });
        }
        row
    }
}

impl Stage for Summarize {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        if let Some(columns) = layout.columns() {
            for (position, name) in columns.iter().enumerate() {
                let name = name.clone().unwrap_or_else(|| (position + 1).to_string());
                self.columns.push(Seen::new(name));
            }
        }
        self.layout = layout.clone();
        let names = std::iter::once("column").chain(self.statistics.iter().map(|statistic| statistic.name()));
        self.next.start(&Layout::named(names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.rows += 1;
        for position in 0..record.len() {
            let place = match (record.named(), self.layout.columns()) {
                (true, _) => {
                    let name = record.name(position).unwrap_or_default();
                    match self.places.get(name) {
                        Some(place) => *place,
                        None => {
                            self.places.insert(name.to_string(), self.columns.len());
                            self.columns.push(Seen::new(name.to_string()));
                            self.columns.len() - 1
                        }
                    }
                }
                // A row of a stream without a header may be wider than those before it.
                (false, None) => {
                    while self.columns.len() <= position {
                        self.columns.push(Seen::new((self.columns.len() + 1).to_string()));
                    }
                    position
                }
                (false, Some(columns)) if position >= columns.len() => continue,
                (false, Some(_)) => position,
            };
            self.take(place, record.get(position))?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        for seen in &self.columns {
            let row = self.row(seen);
            self.next.push(&row)?;
        }
        self.next.finish()
    }
}

/// The kind of `value`, which is inferred and not null, and for a decimal its places.
fn kind(value: &Value<'_>) -> (&'static str, u64) {
    match value {
        Value::Int(_) => ("integer", 0),
        Value::Float(_) => ("float", 0),
        Value::Str(_) | Value::Text(_) => ("text", 0),
        Value::Bool(_) => ("boolean", 0),
        Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => ("decimal", u64::from(small.scale())),
        Value::Scalar(Scalar::Decimal(Decimal::Big(big))) => ("decimal", big.as_bigint_and_exponent().1.max(0) as u64),
        other => (other.kind(), 0),
    }
}

/// The class of `value` for ordering: numbers, then text, then booleans, then anything
/// else by the name of its kind.
fn class(value: &Value<'_>) -> (u8, &'static str) {
    match value {
        Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_)) => (0, ""),
        Value::Str(_) | Value::Text(_) => (1, ""),
        Value::Bool(_) => (2, ""),
        other => (3, other.kind()),
    }
}

/// Orders two values by their class, then within it as `compare()` does. Arrays and
/// objects, which `compare()` cannot order, are equal among themselves.
fn ordered(a: &Value<'_>, b: &Value<'_>) -> Ordering {
    class(a)
        .cmp(&class(b))
        .then_with(|| compare("summarize", a, b).unwrap_or(Ordering::Equal))
}

/// `values` in order, with equal values in the order they came. They are sorted as bytes
/// where `sort::bytes` can write them, as a column of numbers or text can be.
fn sorted<'a>(values: &'a [Value<'static>]) -> Vec<&'a Value<'static>> {
    let plain: Option<Vec<Plain<'_>>> = values.iter().map(Plain::of).collect();
    if let Some(places) = plain.and_then(|plain| bytes::ordered(&plain, &[Direction::default()])) {
        return places.into_iter().map(|place| &values[place]).collect();
    }
    let mut sorted: Vec<&Value<'static>> = values.iter().collect();
    sorted.sort_by(|a, b| ordered(a, b));
    sorted
}

/// The runs of equal values in `values`, which are in order, as their starts and ends.
fn runs(values: &[&Value<'static>]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (place, value) in values.iter().enumerate() {
        match runs.last_mut() {
            Some((start, end)) if ordered(values[*start], value) == Ordering::Equal => *end = place + 1,
            _ => runs.push((place, place + 1)),
        }
    }
    runs
}

/// The value below which `fraction` of `values`, which are in order, lie. Between two
/// numbers it is between them, as `percentile()` gives it, and between two values of
/// any other class it is the lower. Values of more than one class have none.
fn percentile(values: &[&Value<'static>], fraction: f64) -> Value<'static> {
    let (Some(first), Some(last)) = (values.first(), values.last()) else {
        return Value::Null;
    };
    if class(first) != class(last) {
        return Value::Null;
    }
    let place = fraction * (values.len() - 1) as f64;
    let (below, above) = (values[place.floor() as usize], values[place.ceil() as usize]);
    let float = |value: &Value<'_>| match value {
        Value::Int(value) => Some(*value as f64),
        Value::Float(value) => Some(*value),
        other => crate::scalar::float(other),
    };
    match (class(below).0, float(below), float(above)) {
        (0, Some(low), Some(high)) if ordered(below, above) != Ordering::Equal => {
            Value::Float(low + (high - low) * place.fract())
        }
        _ => below.clone(),
    }
}

/// The most common of `sorted`, values in order whose equal values are in the order
/// they were seen. Of values as common, the one seen first.
fn mode(sorted: &[&Value<'static>]) -> Value<'static> {
    // The values are held in a `Vec` in the order seen, so the one at the lower address
    // was seen first.
    let first = |value: &Value<'static>| std::ptr::from_ref(value) as usize;
    let mut best: Option<(usize, &Value<'static>)> = None;
    for (start, end) in runs(sorted) {
        let better = match best {
            None => true,
            Some((most, value)) => end - start > most || (end - start == most && first(sorted[start]) < first(value)),
        };
        if better {
            best = Some((end - start, sorted[start]));
        }
    }
    best.map_or(Value::Null, |(_, value)| value.clone())
}

/// The statistics a program names, e.g. `{ "nulls", "mean" }`, or every one without.
pub fn statistics(names: Option<Vec<String>>) -> Result<Vec<Statistic>> {
    let Some(names) = names else {
        return Ok(Statistic::ALL.to_vec());
    };
    let mut statistics = Vec::new();
    for name in names {
        match Statistic::named(&name) {
            Some(statistic) => statistics.push(statistic),
            None => {
                let known: Vec<&str> = Statistic::ALL.iter().map(|statistic| statistic.name()).collect();
                bail!(
                    "summarize: no statistic called \"{name}\"; there are {}",
                    known.join(", ")
                );
            }
        }
    }
    if statistics.is_empty() {
        bail!("summarize: no statistics given");
    }
    Ok(statistics)
}

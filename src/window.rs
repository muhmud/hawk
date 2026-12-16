//! Windowed columns: values worked out for each row from the rows around it.
//!
//! Glossary:
//!   partition  the rows that have the same `by` values. Without `by` every row is in
//!              one partition.
//!   frame      the rows of a partition that an aggregate takes in for one row, e.g.
//!              that row and the 9 before it for `{ preceding = 9 }`. Its ends are
//!              offsets from the row, here `start = -9` and `end = 0`.
//!   peers      the rows of a partition that are equal in every order column. Without an
//!              order no two rows are peers.
//!   order      the columns a partition is ordered by before frames, ranks and
//!              neighbours are worked out. Without one it is the order rows arrived in.

use std::cmp::Ordering;
use std::collections::VecDeque;

use anyhow::{bail, Result};

use crate::group::{Accumulator, Keys, Kind};
use crate::matching::{expand, Expanding, Matcher};
use crate::record::{Layout, Record, Row};
use crate::scalar;
use crate::sort::{order, Direction, SortKey};
use crate::stage::{Expr, Reader, Stage};
use crate::temporal;
use crate::value::Value;

/// What a windowed column works out.
#[derive(Clone, Debug, PartialEq)]
pub enum Function {
    /// An aggregate of the rows of the frame.
    Aggregate(Kind),
    /// The value this many rows before the row in its partition.
    Lag(usize),
    /// The value this many rows after the row in its partition.
    Lead(usize),
    /// The 1-based place of the row in its partition.
    RowNumber,
    /// The place of the row among those with different order values, where peers share
    /// a place and the next place is skipped, e.g. 1, 1, 3.
    Rank,
    /// As `Rank`, without skipping, e.g. 1, 1, 2.
    DenseRank,
    /// `Rank` as a fraction of the partition, from 0 for the first place to 1.
    PercentRank,
    /// The fraction of the partition's rows that are at or before the row's place.
    CumeDist,
    /// The 1-based number of the row's bucket when the partition is cut into this many
    /// buckets of as equal a size as possible, larger ones first.
    Ntile(usize),
    /// The value of this row of the frame, counted from 1.
    Nth(usize),
    /// The value of this row of the frame, counted from 1 at its last row.
    NthLast(usize),
    /// The value of the last row of the frame.
    LastValue,
}

impl Function {
    pub fn name(&self) -> &'static str {
        match self {
            Function::Aggregate(kind) => kind.name(),
            Function::Lag(_) => "lag",
            Function::Lead(_) => "lead",
            Function::RowNumber => "row_number",
            Function::Rank => "rank",
            Function::DenseRank => "dense_rank",
            Function::PercentRank => "percent_rank",
            Function::CumeDist => "cume_dist",
            Function::Ntile(_) => "ntile",
            Function::Nth(1) => "first_value",
            Function::Nth(_) | Function::NthLast(_) => "nth_value",
            Function::LastValue => "last_value",
        }
    }

    /// Whether the function works over a frame. The others ignore the frame of their
    /// `Over`.
    pub fn framed(&self) -> bool {
        matches!(
            self,
            Function::Aggregate(_) | Function::Nth(_) | Function::NthLast(_) | Function::LastValue
        )
    }

    /// Whether the function means nothing without an order.
    pub fn ranks(&self) -> bool {
        matches!(
            self,
            Function::Rank | Function::DenseRank | Function::PercentRank | Function::CumeDist
        )
    }

    /// Whether the function reads the value of one row, and so can be told to pass over
    /// rows where it is null.
    pub fn reads_a_row(&self) -> bool {
        matches!(
            self,
            Function::Lag(_) | Function::Lead(_) | Function::Nth(_) | Function::NthLast(_) | Function::LastValue
        )
    }
}

/// What the ends of a frame count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    /// Rows, e.g. `start = -2` is the second row before the current one.
    Rows,
    /// Groups of peers, e.g. `start = -2` is the first row of the second group before
    /// the current row's, and `end = 0` is the last of its peers.
    Groups,
    /// Distance in the value of the order column, of which there must be one, e.g.
    /// `start = -2` is the first row whose value is within 2 before the current row's.
    /// The distance is in units of `1 / RANGE_SCALE`, and for a column of dates or times
    /// those are of a second.
    /// An end of 0 is the first or last of the row's peers.
    Range,
}

/// How many of the units of a `Unit::Range` distance make 1.
pub const RANGE_SCALE: f64 = 1e6;

/// The rows near the current one that are left out of its frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exclude {
    Nothing,
    Current,
    /// The current row and its peers.
    Group,
    /// The peers of the current row, and not the row itself.
    Ties,
}

/// A column of a `Window`.
pub enum WindowExpr {
    /// A column of the row itself.
    Plain(Expr),
    Over(Over),
}

/// A windowed column as a program describes it.
pub struct Over {
    pub function: Function,
    /// The column the function reads. A count, a row number and a rank have none.
    pub of: Option<Expr>,
    pub by: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub unit: Unit,
    /// The first row of the frame, as an offset from the current row in `unit`, e.g. -9
    /// rows. `None` is the first row of the partition.
    pub start: Option<i64>,
    /// The last row of the frame, as an offset. `None` is the last row of the partition.
    pub end: Option<i64>,
    pub exclude: Exclude,
    /// Whether a function that reads the value of one row passes over rows where it is
    /// null.
    pub ignore_nulls: bool,
    /// What a lag or a lead gives where there is no row to read.
    pub default: Value<'static>,
}

pub struct WindowColumn {
    /// The output name. When `None`, a plain column keeps the name it has in the input,
    /// and a windowed column has no name.
    pub name: Option<String>,
    pub expr: WindowExpr,
}

/// NOTE: only a plain column may be a pattern. A windowed column of one fails in
/// `Reader::new()`.
impl Expanding for WindowColumn {
    fn pattern(&self) -> Option<(&Matcher, bool)> {
        match &self.expr {
            WindowExpr::Plain(Expr::Matching(matcher)) => Some((matcher, false)),
            _ => None,
        }
    }

    fn plain(&self) -> Option<&Expr> {
        match &self.expr {
            WindowExpr::Plain(expr) => Some(expr),
            WindowExpr::Over(_) => None,
        }
    }

    fn chosen(&self, position: usize, name: String) -> Self {
        WindowColumn {
            name: Some(name),
            expr: WindowExpr::Plain(Expr::Position(position)),
        }
    }
}

/// Passes on one row for each input row, in input order, built from plain and windowed
/// columns.
///
/// NOTE: rows are passed on as they arrive only if every windowed column streams; see
/// `Resolved::streams()`. Otherwise every row is held in memory until the input ends.
pub struct Window {
    columns: Vec<WindowColumn>,
    readers: Vec<Column>,
    layout: Layout,
    /// Whether rows are passed on as they arrive.
    streaming: bool,
    held: Vec<Held>,
    next: Box<dyn Stage>,
}

/// A `WindowColumn` resolved against the input layout.
enum Column {
    Plain(Reader),
    Over(Box<Resolved>),
}

struct Resolved {
    function: Function,
    of: Option<Reader>,
    by: Vec<Reader>,
    order: Vec<Reader>,
    /// The direction of each order column.
    descending: Vec<Direction>,
    unit: Unit,
    start: Option<i64>,
    end: Option<i64>,
    exclude: Exclude,
    ignore_nulls: bool,
    default: Value<'static>,
    /// The number of each partition, by its `by` values; see `Read::partition`.
    known: Keys,
    /// The state of each partition, by its number, when rows are passed on as they
    /// arrive.
    partitions: Vec<Running>,
}

/// What a windowed column keeps for one partition when rows are passed on as they
/// arrive.
struct Running {
    rows: i64,
    /// Takes in every row that has entered the frame, for a frame with no start.
    all: Option<Accumulator>,
    /// The values of the most recent rows, oldest first: those a frame with a start
    /// reaches back to, those yet to enter a frame without one, or those a lag needs.
    recent: VecDeque<Option<Value<'static>>>,
}

/// A row that is held until the input ends.
struct Held {
    plain: Vec<Value<'static>>,
    /// What each windowed column read from the row, in column order.
    over: Vec<Read>,
}

/// What a windowed column read from one row.
struct Read {
    /// The value of the column the function reads. `None` if it reads none.
    value: Option<Value<'static>>,
    /// The number of the row's partition, from 0 in the order partitions are first met.
    partition: usize,
    order: Vec<Value<'static>>,
}

impl Read {
    fn is_null(&self) -> bool {
        matches!(self.value, None | Some(Value::Null))
    }
}

impl Window {
    pub fn new(columns: Vec<WindowColumn>, next: Box<dyn Stage>) -> Self {
        Window {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            streaming: true,
            held: Vec::new(),
            next,
        }
    }
}

/// A partition in its order, with what is needed to find the frame of each row.
struct Ordered<'a> {
    rows: Vec<&'a Read>,
    /// For each row, its place in the order the rows arrived.
    arrived: Vec<usize>,
    /// For each row, the number of its group of peers, counted from 0.
    group: Vec<usize>,
    /// For each group of peers, its first and last row.
    groups: Vec<(usize, usize)>,
    /// For a `Unit::Range` frame, the order value of each row that has one, in order.
    numbers: Vec<f64>,
    /// The place of the first row that has an order value. The rows without one are
    /// all before it or all after the last, as `nulls_first` says.
    valued: usize,
}

impl Ordered<'_> {
    /// The first and last of the peers of the row at `place`.
    fn peers(&self, place: usize) -> (usize, usize) {
        self.groups[self.group[place]]
    }
}

impl Resolved {
    /// Whether the column can be worked out as rows arrive: an aggregate, a lag or a
    /// row number, over rows in the order they arrive, with a frame counted in rows that
    /// ends at the current row or before it and leaves nothing out.
    fn streams(&self) -> bool {
        let function = matches!(
            self.function,
            Function::Aggregate(_) | Function::Lag(_) | Function::RowNumber
        );
        function
            && self.order.is_empty()
            && self.unit == Unit::Rows
            && self.exclude == Exclude::Nothing
            && self.end.is_some_and(|end| end <= 0)
    }

    fn read(&mut self, row: Row<'_>) -> Result<Read> {
        let value = match &mut self.of {
            Some(reader) => Some(reader.read(row)?.owned()),
            None => None,
        };
        let mut by = Vec::with_capacity(self.by.len());
        for reader in &mut self.by {
            by.push(reader.read(row)?);
        }
        let mut order = Vec::with_capacity(self.order.len());
        for reader in &mut self.order {
            order.push(reader.read(row)?.infer().owned());
        }
        Ok(Read {
            value,
            partition: self.known.number(&by).0,
            order,
        })
    }

    /// The column's value for a row that has just arrived, which is the last row of its
    /// partition so far.
    fn next(&mut self, read: Read) -> Result<Value<'static>> {
        if self.partitions.len() <= read.partition {
            self.partitions.resize_with(read.partition + 1, || Running {
                rows: 0,
                all: None,
                recent: VecDeque::new(),
            });
        }
        let running = &mut self.partitions[read.partition];
        running.rows += 1;
        // How many rows arrive after a row before it enters the frame.
        let behind = self.end.map_or(0, |end| end.unsigned_abs() as usize);
        Ok(match (&self.function, self.start) {
            (Function::RowNumber, _) => Value::Int(running.rows),
            (Function::Lag(0), _) => read.value.unwrap_or(Value::Null),
            (Function::Lag(back), _) => {
                let found = match running.recent.len() == *back {
                    true => running.recent.front().cloned().flatten().unwrap_or(Value::Null),
                    false => self.default.clone(),
                };
                if !(self.ignore_nulls && read.is_null()) {
                    running.recent.push_back(read.value);
                    if running.recent.len() > *back {
                        running.recent.pop_front();
                    }
                }
                found
            }
            (Function::Aggregate(kind), None) => {
                running.recent.push_back(read.value);
                let all = running.all.get_or_insert_with(|| Accumulator::new(kind.clone()));
                while running.recent.len() > behind {
                    all.step(running.recent.pop_front().flatten())?;
                }
                all.value()
            }
            (Function::Aggregate(kind), Some(start)) => {
                running.recent.push_back(read.value);
                if running.recent.len() > start.unsigned_abs() as usize + 1 {
                    running.recent.pop_front();
                }
                let framed = running.recent.len().saturating_sub(behind);
                aggregate(kind.clone(), running.recent.iter().take(framed))?
            }
            _ => unreachable!("a column that does not stream is worked out by over()"),
        })
    }

    /// Puts the rows of a partition in the window's order and finds their peers.
    fn ordered<'a>(&self, rows: Vec<&'a Read>) -> Result<Ordered<'a>> {
        let mut failure = None;
        let mut arrived: Vec<usize> = (0..rows.len()).collect();
        arrived.sort_by(|a, b| {
            order(self.function.name(), &rows[*a].order, &rows[*b].order, &self.descending).unwrap_or_else(|error| {
                failure.get_or_insert(error);
                Ordering::Equal
            })
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        let rows: Vec<&Read> = arrived.iter().map(|place| rows[*place]).collect();
        let mut group = Vec::with_capacity(rows.len());
        let mut groups: Vec<(usize, usize)> = Vec::new();
        for place in 0..rows.len() {
            let tied = place > 0
                && !self.order.is_empty()
                && order("window", &rows[place - 1].order, &rows[place].order, &self.descending)? == Ordering::Equal;
            match groups.last_mut().filter(|_| tied) {
                Some(peers) => peers.1 = place,
                None => groups.push((place, place)),
            }
            group.push(groups.len() - 1);
        }
        let mut numbers = Vec::new();
        let mut valued = None;
        let measured =
            self.unit == Unit::Range && [self.start, self.end].iter().any(|end| !matches!(end, None | Some(0)));
        if measured {
            for (place, row) in rows.iter().enumerate() {
                if !matches!(row.order.first(), Some(Value::Null)) {
                    valued.get_or_insert(place);
                }
                match row.order.first() {
                    Some(Value::Int(value)) => numbers.push(*value as f64),
                    Some(Value::Float(value)) => numbers.push(*value),
                    Some(Value::Null) => {}
                    Some(Value::Scalar(scalar)) if temporal::seconds(scalar).is_some() => {
                        numbers.extend(temporal::seconds(scalar))
                    }
                    Some(number @ Value::Scalar(_)) if scalar::float(number).is_some() => {
                        numbers.extend(scalar::float(number))
                    }
                    other => bail!(
                        "{}: a range frame needs numbers or times to order by, got \"{}\"",
                        self.function.name(),
                        other.map(Value::text).unwrap_or_default()
                    ),
                }
            }
        }
        Ok(Ordered {
            rows,
            arrived,
            group,
            groups,
            numbers,
            valued: valued.unwrap_or(0),
        })
    }

    /// The first and last place of the frame of the row at `place`, before anything is
    /// left out, if it has any rows.
    fn frame(&self, ordered: &Ordered<'_>, place: usize) -> Option<(usize, usize)> {
        let last = ordered.rows.len() as i64 - 1;
        let (first, end) = match self.unit {
            Unit::Rows => (
                self.start.map_or(0, |start| place as i64 + start),
                self.end.map_or(last, |end| place as i64 + end),
            ),
            Unit::Groups => {
                let group = ordered.group[place] as i64;
                let groups = ordered.groups.len() as i64 - 1;
                let first = self.start.map_or(0, |start| group + start);
                let end = self.end.map_or(groups, |end| group + end);
                if first > end || first > groups || end < 0 {
                    return None;
                }
                (
                    ordered.groups[first.max(0) as usize].0 as i64,
                    ordered.groups[end.min(groups) as usize].1 as i64,
                )
            }
            Unit::Range => {
                let peers = ordered.peers(place);
                let (numbers, valued) = (&ordered.numbers, ordered.valued);
                // The value of the row, and the direction values run in along the rows.
                let measure = place
                    .checked_sub(valued)
                    .and_then(|place| numbers.get(place))
                    .map(|value| match self.descending.first() {
                        Some(direction) if direction.descending => (*value, -1.0),
                        _ => (*value, 1.0),
                    });
                let first = match (self.start, measure) {
                    (None, _) => 0,
                    (Some(0), _) | (Some(_), None) => peers.0,
                    (Some(start), Some((value, way))) => {
                        let bound = value + way * start as f64 / RANGE_SCALE;
                        valued + numbers.partition_point(|other| (bound - other) * way > 0.0)
                    }
                };
                let end = match (self.end, measure) {
                    (None, _) => last,
                    (Some(0), _) | (Some(_), None) => peers.1 as i64,
                    (Some(end), Some((value, way))) => {
                        let bound = value + way * end as f64 / RANGE_SCALE;
                        (valued + numbers.partition_point(|other| (bound - other) * way >= 0.0)) as i64 - 1
                    }
                };
                (first as i64, end)
            }
        };
        let (first, end) = (first.max(0), end.min(last));
        (first <= end).then_some((first as usize, end as usize))
    }

    /// The column's value for every row of one partition. `rows` are the partition's
    /// rows in the order they arrived, and the result is in that order too.
    fn over(&self, rows: Vec<&Read>) -> Result<Vec<Value<'static>>> {
        let ordered = self.ordered(rows)?;
        let rows = &ordered.rows;
        let last = rows.len() - 1;
        let value = |place: usize| rows[place].value.clone().unwrap_or(Value::Null);
        // Whether a function that reads the value of one row may read the row at `place`.
        let readable = |place: &usize| !(self.ignore_nulls && rows[*place].is_null());
        // The places of the frame of the row at `place`, less those that are left out.
        let framed = |place: usize| {
            let peers = ordered.peers(place);
            let kept = move |other: &usize| match self.exclude {
                Exclude::Nothing => true,
                Exclude::Current => *other != place,
                Exclude::Group => *other < peers.0 || *other > peers.1,
                Exclude::Ties => *other == place || *other < peers.0 || *other > peers.1,
            };
            let (first, end) = self.frame(&ordered, place).unwrap_or((1, 0));
            (first..=end).filter(kept)
        };
        let mut values = Vec::with_capacity(rows.len());
        // Takes in rows before `taken`, for an aggregate whose frame has no start and
        // leaves nothing out.
        let mut all = None;
        let mut taken = 0;
        for place in 0..rows.len() {
            let peers = ordered.peers(place);
            values.push(match &self.function {
                Function::RowNumber => Value::Int(place as i64 + 1),
                Function::Lag(0) | Function::Lead(0) => value(place),
                Function::Lag(back) => (0..place)
                    .rev()
                    .filter(readable)
                    .nth(back - 1)
                    .map_or_else(|| self.default.clone(), value),
                Function::Lead(ahead) => (place + 1..=last)
                    .filter(readable)
                    .nth(ahead - 1)
                    .map_or_else(|| self.default.clone(), value),
                Function::Rank => Value::Int(peers.0 as i64 + 1),
                Function::DenseRank => Value::Int(ordered.group[place] as i64 + 1),
                Function::PercentRank => Value::Float(match last {
                    0 => 0.0,
                    last => peers.0 as f64 / last as f64,
                }),
                Function::CumeDist => Value::Float((peers.1 + 1) as f64 / rows.len() as f64),
                Function::Ntile(buckets) => {
                    let (size, larger) = (rows.len() / buckets, rows.len() % buckets);
                    let bucket = match place < larger * (size + 1) {
                        true => place / (size + 1),
                        false => larger + (place - larger * (size + 1)) / size,
                    };
                    Value::Int(bucket as i64 + 1)
                }
                Function::Nth(nth) => framed(place).filter(readable).nth(nth - 1).map_or(Value::Null, value),
                Function::NthLast(nth) => framed(place)
                    .rev()
                    .filter(readable)
                    .nth(nth - 1)
                    .map_or(Value::Null, value),
                Function::LastValue => framed(place).rev().find(readable).map_or(Value::Null, value),
                Function::Aggregate(kind) if self.start.is_none() && self.exclude == Exclude::Nothing => {
                    let all = all.get_or_insert_with(|| Accumulator::new(kind.clone()));
                    let end = self.frame(&ordered, place).map(|(_, end)| end);
                    while end.is_some_and(|end| taken <= end) {
                        all.step(rows[taken].value.as_ref().map(Value::borrowed))?;
                        taken += 1;
                    }
                    all.value()
                }
                Function::Aggregate(kind) => aggregate(kind.clone(), framed(place).map(|place| &rows[place].value))?,
            });
        }
        // Puts the values back in the order the rows arrived.
        let mut arrived = vec![Value::Null; values.len()];
        for (value, place) in values.into_iter().zip(&ordered.arrived) {
            arrived[*place] = value;
        }
        Ok(arrived)
    }
}

/// The aggregate `kind` of `values`, where `None` is a row of an aggregate that reads no
/// column.
fn aggregate<'a>(kind: Kind, values: impl Iterator<Item = &'a Option<Value<'static>>>) -> Result<Value<'static>> {
    let mut accumulator = Accumulator::new(kind);
    for value in values {
        accumulator.step(value.as_ref().map(Value::borrowed))?;
    }
    Ok(accumulator.value())
}

impl Stage for Window {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in expand(std::mem::take(&mut self.columns), layout, "select")? {
            let (reader, inherited) = match column.expr {
                WindowExpr::Plain(expr) => {
                    let (reader, name) = Reader::new(expr, layout)?;
                    (Column::Plain(reader), name)
                }
                WindowExpr::Over(over) => {
                    let reader = |expr: Expr| Ok(Reader::new(expr, layout)?.0);
                    let mut order = Vec::new();
                    let mut descending = Vec::new();
                    for key in over.order {
                        order.push(reader(key.expr)?);
                        descending.push(key.direction);
                    }
                    let resolved = Resolved {
                        function: over.function,
                        of: over.of.map(reader).transpose()?,
                        by: over.by.into_iter().map(reader).collect::<Result<_>>()?,
                        order,
                        descending,
                        unit: over.unit,
                        start: over.start,
                        end: over.end,
                        exclude: over.exclude,
                        ignore_nulls: over.ignore_nulls,
                        default: over.default,
                        known: Keys::default(),
                        partitions: Vec::new(),
                    };
                    self.streaming &= resolved.streams();
                    (Column::Over(Box::new(resolved)), None)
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
        if self.streaming {
            let mut values = Vec::with_capacity(self.readers.len());
            for column in &mut self.readers {
                values.push(match column {
                    Column::Plain(reader) => reader.read(row)?,
                    Column::Over(over) => {
                        let read = over.read(row)?;
                        over.next(read)?
                    }
                });
            }
            return self.next.push(&values);
        }
        let mut held = Held {
            plain: Vec::new(),
            over: Vec::new(),
        };
        for column in &mut self.readers {
            match column {
                Column::Plain(reader) => held.plain.push(reader.read(row)?.owned()),
                Column::Over(over) => held.over.push(over.read(row)?),
            }
        }
        self.held.push(held);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let held = std::mem::take(&mut self.held);
        // For each windowed column, in column order, its value for every held row.
        let mut worked: Vec<Vec<Value<'static>>> = Vec::new();
        let windowed = self.readers.iter().filter_map(|column| match column {
            Column::Plain(_) => None,
            Column::Over(over) => Some(over),
        });
        for (column, over) in windowed.enumerate() {
            let mut partitions: Vec<Vec<usize>> = Vec::new();
            for (row, held) in held.iter().enumerate() {
                let place = held.over[column].partition;
                if partitions.len() <= place {
                    partitions.resize_with(place + 1, Vec::new);
                }
                partitions[place].push(row);
            }
            let mut values = vec![Value::Null; held.len()];
            for rows in partitions {
                let reads = rows.iter().map(|row| &held[*row].over[column]).collect();
                for (row, value) in rows.iter().zip(over.over(reads)?) {
                    values[*row] = value;
                }
            }
            worked.push(values);
        }
        for (row, held) in held.into_iter().enumerate() {
            let mut plain = held.plain.into_iter();
            let mut over = worked.iter().map(|values| values[row].clone());
            let value = |column: &Column| match column {
                Column::Plain(_) => plain.next(),
                Column::Over(_) => over.next(),
            };
            let values: Vec<Value> = self.readers.iter().filter_map(value).collect();
            self.next.push(&values)?;
        }
        self.next.finish()
    }
}

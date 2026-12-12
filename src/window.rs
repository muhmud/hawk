//! Windowed columns: values worked out for each row from the rows around it.
//!
//! Glossary:
//!   partition  the rows that have the same `by` values. Without `by` every row is in
//!              one partition.
//!   frame      the rows of a partition that an aggregate takes in for one row, e.g.
//!              that row and the 9 before it for `{ preceding = 9 }`. Its ends are
//!              offsets from the row, here `start = -9` and `end = 0`.
//!   order      the columns a partition is ordered by before frames, ranks and
//!              neighbours are worked out. Without one it is the order rows arrived in.

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};

use anyhow::Result;

use crate::group::{key, Accumulator, Kind};
use crate::record::{Layout, Record, Row};
use crate::sort::{order, SortKey};
use crate::stage::{Expr, Reader, Stage};
use crate::value::Value;

/// What a windowed column works out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Function {
    /// An aggregate of the rows of the frame.
    Aggregate(Kind),
    /// The value this many rows before the row in its partition.
    Lag(usize),
    /// The value this many rows after the row in its partition.
    Lead(usize),
    /// The 1-based place of the row in its partition.
    RowNumber,
    /// The place of the row among those with different order values, where rows that
    /// are equal share a place and the next place is skipped, e.g. 1, 1, 3.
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
}

impl Function {
    pub fn name(self) -> &'static str {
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
            Function::Nth(_) => "nth_value",
        }
    }

    /// Whether the function works over a frame. The others ignore `Over::start` and
    /// `Over::end`.
    pub fn framed(self) -> bool {
        matches!(self, Function::Aggregate(_) | Function::Nth(_))
    }

    /// Whether the function means nothing without an order.
    pub fn ranks(self) -> bool {
        matches!(
            self,
            Function::Rank | Function::DenseRank | Function::PercentRank | Function::CumeDist
        )
    }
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
    /// The first row of the frame, as an offset from the current row, e.g. -9 for the
    /// ninth row before it. `None` is the first row of the partition.
    pub start: Option<i64>,
    /// The last row of the frame, as an offset. `None` is the last row of the partition.
    pub end: Option<i64>,
}

pub struct WindowColumn {
    /// The output name. When `None`, a plain column keeps the name it has in the input,
    /// and a windowed column has no name.
    pub name: Option<String>,
    pub expr: WindowExpr,
}

/// Passes on one row for each input row, in input order, built from plain and windowed
/// columns.
///
/// NOTE: rows are passed on as they arrive only if every windowed column is an
/// aggregate, a lag or a row number, with no order and a frame that ends at the current
/// row or before it. Otherwise every row is held in memory until the input ends.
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
    Over(Resolved),
}

struct Resolved {
    function: Function,
    of: Option<Reader>,
    by: Vec<Reader>,
    order: Vec<Reader>,
    /// Whether each order column is descending.
    descending: Vec<bool>,
    start: Option<i64>,
    end: Option<i64>,
    /// The state of each partition, by its key, when rows are passed on as they arrive.
    partitions: HashMap<String, Running>,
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
    partition: String,
    order: Vec<Value<'static>>,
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

impl Resolved {
    fn streams(&self) -> bool {
        let function = matches!(
            self.function,
            Function::Aggregate(_) | Function::Lag(_) | Function::RowNumber
        );
        function && self.order.is_empty() && self.end.is_some_and(|end| end <= 0)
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
            partition: key(&by),
            order,
        })
    }

    /// The column's value for a row that has just arrived, which is the last row of its
    /// partition so far.
    fn next(&mut self, read: Read) -> Result<Value<'static>> {
        let running = self.partitions.entry(read.partition).or_insert_with(|| Running {
            rows: 0,
            all: None,
            recent: VecDeque::new(),
        });
        running.rows += 1;
        // How many rows arrive after a row before it enters the frame.
        let behind = self.end.map_or(0, |end| end.unsigned_abs() as usize);
        Ok(match (self.function, self.start) {
            (Function::RowNumber, _) => Value::Int(running.rows),
            (Function::Lag(back), _) => {
                running.recent.push_back(read.value);
                match running.recent.len() > back {
                    true => running.recent.pop_front().flatten().unwrap_or(Value::Null),
                    false => Value::Null,
                }
            }
            (Function::Aggregate(kind), None) => {
                running.recent.push_back(read.value);
                let all = running.all.get_or_insert_with(|| Accumulator::new(kind));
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
                aggregate(kind, running.recent.iter().take(framed))?
            }
            _ => unreachable!("a column that does not stream is worked out by over()"),
        })
    }

    /// The column's value for every row of one partition. `rows` are the partition's
    /// rows in the order they arrived, and the result is in that order too.
    fn over(&self, mut rows: Vec<&Read>) -> Result<Vec<Value<'static>>> {
        let arrived: Vec<*const Read> = rows.iter().map(|read| *read as *const Read).collect();
        let mut failure = None;
        rows.sort_by(|a, b| {
            order(self.function.name(), &a.order, &b.order, &self.descending).unwrap_or_else(|error| {
                failure.get_or_insert(error);
                Ordering::Equal
            })
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        let last = rows.len() - 1;
        let value = |place: usize| rows[place].value.clone().unwrap_or(Value::Null);
        let tied = |place: usize| {
            place > 0
                && matches!(
                    order("rank", &rows[place - 1].order, &rows[place].order, &self.descending),
                    Ok(Ordering::Equal)
                )
        };
        // The first and last place of the frame of the row at `place`, if it has any rows.
        let frame = |place: usize| {
            let first = self.start.map_or(0, |start| (place as i64 + start).max(0));
            let end = self
                .end
                .map_or(last as i64, |end| (place as i64 + end).min(last as i64));
            (first <= end).then_some((first as usize, end as usize))
        };
        let count = rows.len() as f64;
        let mut ordered = Vec::with_capacity(rows.len());
        // Takes in rows before `taken`, for an aggregate whose frame has no start.
        let mut all = None;
        let mut taken = 0;
        let mut rank = 0;
        // The last place that is tied with the current one.
        let mut peers = 0;
        for place in 0..rows.len() {
            ordered.push(match self.function {
                Function::RowNumber => Value::Int(place as i64 + 1),
                Function::Lag(back) => place.checked_sub(back).map_or(Value::Null, value),
                Function::Lead(ahead) => Some(place + ahead)
                    .filter(|place| *place <= last)
                    .map_or(Value::Null, value),
                Function::Rank => {
                    if !tied(place) {
                        rank = place as i64 + 1;
                    }
                    Value::Int(rank)
                }
                Function::DenseRank => {
                    if !tied(place) {
                        rank += 1;
                    }
                    Value::Int(rank)
                }
                Function::PercentRank => {
                    if !tied(place) {
                        rank = place as i64;
                    }
                    Value::Float(if last == 0 { 0.0 } else { rank as f64 / last as f64 })
                }
                Function::CumeDist => {
                    if place == 0 || place > peers {
                        peers = place;
                        while peers < last && tied(peers + 1) {
                            peers += 1;
                        }
                    }
                    Value::Float((peers + 1) as f64 / count)
                }
                Function::Ntile(buckets) => {
                    let (size, larger) = (rows.len() / buckets, rows.len() % buckets);
                    let bucket = match place < larger * (size + 1) {
                        true => place / (size + 1),
                        false => larger + (place - larger * (size + 1)) / size,
                    };
                    Value::Int(bucket as i64 + 1)
                }
                Function::Nth(nth) => match frame(place) {
                    Some((first, end)) if first + nth - 1 <= end => value(first + nth - 1),
                    _ => Value::Null,
                },
                Function::Aggregate(kind) => match (frame(place), self.start) {
                    (framed, None) => {
                        let all = all.get_or_insert_with(|| Accumulator::new(kind));
                        while framed.is_some_and(|(_, end)| taken <= end) {
                            all.step(rows[taken].value.as_ref().map(Value::borrowed))?;
                            taken += 1;
                        }
                        all.value()
                    }
                    (Some((first, end)), Some(_)) => aggregate(kind, rows[first..=end].iter().map(|read| &read.value))?,
                    (None, Some(_)) => aggregate(kind, [].iter())?,
                },
            });
        }
        // Puts the values back in the order the rows arrived.
        let places: HashMap<*const Read, usize> = rows
            .iter()
            .enumerate()
            .map(|(place, read)| (*read as *const Read, place))
            .collect();
        Ok(arrived.iter().map(|read| ordered[places[read]].clone()).collect())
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
        for column in std::mem::take(&mut self.columns) {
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
                        descending.push(key.descending);
                    }
                    let resolved = Resolved {
                        function: over.function,
                        of: over.of.map(reader).transpose()?,
                        by: over.by.into_iter().map(reader).collect::<Result<_>>()?,
                        order,
                        descending,
                        start: over.start,
                        end: over.end,
                        partitions: HashMap::new(),
                    };
                    self.streaming &= resolved.streams();
                    (Column::Over(resolved), None)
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
            let mut places: HashMap<&str, usize> = HashMap::new();
            for (row, held) in held.iter().enumerate() {
                let place = *places.entry(&held.over[column].partition).or_insert_with(|| {
                    partitions.push(Vec::new());
                    partitions.len() - 1
                });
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

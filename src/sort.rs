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
        let keys = |place: usize| &values[place * width..(place + 1) * width];
        let mut failure = None;
        let mut places: Vec<usize> = (0..keyed.len()).collect();
        places.sort_by(|a, b| {
            order("sort", keys(*a), keys(*b), &self.descending).unwrap_or_else(|error| {
                failure.get_or_insert(error);
                Ordering::Equal
            })
        });
        if let Some(limit) = self.limit {
            places.truncate(limit);
        }
        failure.map_or(Ok(places), Err)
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

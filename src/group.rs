//! Stages that tell rows apart by the values of some of their columns.
//!
//! Glossary:
//!   key          the values that place a row in a group, e.g. `ann` for `"customer"`
//!   group        the rows that have the same key
//!   aggregate    one value worked out from all the rows of a group, e.g. `sum("qty")`
//!   accumulator  the running state of one aggregate for one group
//!   tally        the total and the count that an aggregate has of one group from batches, e.g.
//!                `(1250, 3)` for `12.50` from three rows. It is kept apart from the
//!                accumulator until `Group::settle()` adds it
//!   part         one value of a key as `Group::batch()` remembers it, e.g. `Int(7)`

use std::borrow::Cow;
use std::cmp::Ordering;
use std::hash::{BuildHasher, Hasher};

use anyhow::{anyhow, bail, Result};

use crate::bits::Bits;
use crate::column::Held;
use crate::decimal::Decimal;
use crate::ints::Ints;
use crate::matching::{expand, Expanding, Matcher};
use crate::native;
use crate::partial::{Of, Partial, Tallied, Tally};
use crate::record::{Layout, Record, Row};
use crate::scalar::{self, Op, Scalar};
use crate::simd;
use crate::stage::{Batch, Coded, Expr, Reader, Slice, Stage};
use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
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
    /// How many different values there are.
    CountDistinct,
    /// The value below which this fraction of the numbers lie, between the two nearest
    /// if it falls between them, e.g. 0.5 is the median.
    Percentile(f64),
    /// The sample standard deviation, which needs two numbers.
    Stddev,
    /// The sample variance, which needs two numbers.
    Variance,
    /// An array of the values.
    Collect,
    /// The text of the values with this between them.
    StringAgg(std::sync::Arc<str>),
    /// Whether every value is true. A value is false if it is false or the untyped text
    /// `false`, as CSV gives it, and true otherwise.
    All,
    /// Whether any value is true.
    Any,
}

impl Kind {
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Count => "count",
            Kind::Sum => "sum",
            Kind::Avg => "avg",
            Kind::Min => "min",
            Kind::Max => "max",
            Kind::First => "first",
            Kind::Last => "last",
            Kind::CountDistinct => "count_distinct",
            Kind::Percentile(_) => "percentile",
            Kind::Stddev => "stddev",
            Kind::Variance => "variance",
            Kind::Collect => "collect",
            Kind::StringAgg(_) => "string_agg",
            Kind::All => "all",
            Kind::Any => "any",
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

impl Expanding for GroupColumn {
    fn pattern(&self) -> Option<(&Matcher, bool)> {
        match &self.expr {
            GroupExpr::Key(Expr::Matching(matcher)) => Some((matcher, false)),
            GroupExpr::Aggregate(_, Some(Expr::Matching(matcher))) => Some((matcher, true)),
            _ => None,
        }
    }

    fn plain(&self) -> Option<&Expr> {
        match &self.expr {
            GroupExpr::Key(expr) => Some(expr),
            GroupExpr::Aggregate(..) => None,
        }
    }

    fn chosen(&self, position: usize, name: String) -> Self {
        let expr = match &self.expr {
            GroupExpr::Key(_) => GroupExpr::Key(Expr::Position(position)),
            GroupExpr::Aggregate(kind, _) => GroupExpr::Aggregate(kind.clone(), Some(Expr::Position(position))),
        };
        GroupColumn { name: Some(name), expr }
    }
}

/// Which sets of the key columns rows are grouped by. Each set gives its own groups, in
/// which the key columns it leaves out are null.
#[derive(Clone, Debug, PartialEq)]
pub enum Sets {
    /// All of the key columns.
    All,
    /// All of them, then all but the last, and so on down to none, e.g. for `region`
    /// and `city`: each city, each region, and everything.
    Rollup,
    /// Every combination of them.
    Cube,
    /// The sets given, each as the output names of its key columns.
    Named(Vec<Vec<String>>),
}

/// Gathers rows into groups by their key columns, and once the input is over passes on
/// one row for each group, in the order the groups were first seen, and with more than
/// one of `Sets` set by set. Without key columns
/// there is one group, which gives a row even when there are no input rows.
///
/// NOTE: this holds every group in memory until the input ends.
pub struct Group {
    columns: Vec<GroupColumn>,
    readers: Vec<Column>,
    layout: Layout,
    /// The keys met with each set, and the place in `groups` of the group of each.
    keys: Vec<(Keys, Vec<usize>)>,
    groups: Vec<Members>,
    /// How many of `groups`, from the first, `keys` has. The others were made from `wholes`,
    /// and `place()` adds them.
    listed: usize,
    sets: Sets,
    /// For each set, whether it has each key column, in column order.
    masks: Vec<Vec<bool>>,
    /// The place in `groups` of each key that a tally has given, found by its parts
    /// without making its values; see `merge()`.
    tallied: hashbrown::HashMap<Box<[Part]>, usize, foldhash::fast::FixedState>,
    /// The keys of whole numbers that batches have had, and the place in `groups` of each,
    /// which finds a group without making the values of its key; see `placed()`.
    wholes: Option<(Ints, Vec<usize>)>,
    /// What each aggregate has from batches that its accumulators do not.
    tallies: Vec<Tallies>,
    next: Box<dyn Stage>,
}

/// A `GroupColumn` resolved against the input layout.
enum Column {
    Key(Reader),
    Aggregate(Kind, Option<Reader>),
}

/// The tallies of one aggregate.
#[derive(Default)]
struct Tallies {
    /// The total, of whole numbers or of mantissas, and the count of each group by its place
    /// in `Group::groups`. It may be shorter than that.
    of: Vec<(i64, i64)>,
    /// The scale of the mantissas.
    scale: Option<u8>,
    /// The sum of the sizes of the values, which no total passes.
    reach: u64,
    /// Whether the accumulators took in values themselves, after which there are no more
    /// tallies. Adding one to them could come to another float than the values would.
    closed: bool,
}

/// The most that whole numbers may come to for a float to hold each sum of them exactly.
const EXACT: u64 = 1 << 53;

impl Tallies {
    /// Takes in a column that has a value for every row, or the rows alone without one, and
    /// gives whether it did. `places` gives the group of each row, of which there are
    /// `groups`.
    fn take(&mut self, kind: &Kind, slice: Option<&Slice<'_>>, places: &[usize], groups: usize) -> bool {
        if self.closed {
            return false;
        }
        let (values, scale) = match (kind, slice) {
            (Kind::Count, _) => (None, None),
            (Kind::Sum | Kind::Avg, Some(Slice::Int64(values))) => (Some(values), None),
            (Kind::Sum | Kind::Avg, Some(Slice::Decimal64(values, scale))) => match u8::try_from(*scale) {
                Ok(scale) => (Some(values), Some(scale)),
                Err(_) => return false,
            },
            _ => return false,
        };
        if self.scale != scale && !self.of.is_empty() {
            return false;
        }
        if let Some(values) = values {
            let most = match (kind, scale) {
                (Kind::Avg, None) => EXACT,
                _ => i64::MAX as u64,
            };
            let size = values
                .iter()
                .map(|value| u128::from(value.unsigned_abs()))
                .sum::<u128>();
            match u64::try_from(size).ok().and_then(|size| self.reach.checked_add(size)) {
                Some(reach) if reach <= most => self.reach = reach,
                _ => return false,
            }
        }
        self.scale = scale;
        if self.of.len() < groups {
            self.of.resize(groups, (0, 0));
        }
        match values {
            None => places.iter().for_each(|place| self.of[*place].1 += 1),
            Some(values) => {
                for (place, value) in places.iter().zip(values.iter()) {
                    let (total, count) = &mut self.of[*place];
                    *total += value;
                    *count += 1;
                }
            }
        }
        true
    }
}

/// One group: its values for the key columns as its first row had them, and an
/// accumulator for each aggregate column.
struct Members {
    /// The place in `Group::masks` of the set the group belongs to.
    set: usize,
    keys: Vec<Value<'static>>,
    accumulators: Vec<Accumulator>,
}

impl Group {
    pub fn new(columns: Vec<GroupColumn>, sets: Sets, next: Box<dyn Stage>) -> Self {
        Group {
            sets,
            masks: Vec::new(),
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            keys: Vec::new(),
            groups: Vec::new(),
            listed: 0,
            tallied: Default::default(),
            wholes: None,
            tallies: Vec::new(),
            next,
        }
    }

    /// The place in `groups` of the group of set `set` with these values for the key
    /// columns, which is made if there is none.
    fn place(&mut self, set: usize, values: &[Value<'_>]) -> usize {
        self.list();
        let (keys, places) = &mut self.keys[set];
        let (number, new) = keys.number(values);
        if !new {
            return places[number];
        }
        places.push(self.groups.len());
        self.listed += 1;
        self.add(set, values)
    }

    /// Adds to `keys` the groups that it does not have.
    fn list(&mut self) {
        for place in self.listed..self.groups.len() {
            let members = &self.groups[place];
            let (keys, places) = &mut self.keys[members.set];
            keys.number(&members.keys);
            places.push(place);
        }
        self.listed = self.groups.len();
    }

    /// Makes a group, and gives its place in `groups`.
    fn add(&mut self, set: usize, values: &[Value<'_>]) -> usize {
        let accumulator = |column: &Column| match column {
            Column::Key(_) => None,
            Column::Aggregate(kind, _) => Some(Accumulator::new(kind.clone())),
        };
        self.groups.push(Members {
            set,
            keys: values.iter().map(Value::owned).collect(),
            accumulators: self.readers.iter().filter_map(accumulator).collect(),
        });
        self.groups.len() - 1
    }
}

impl Stage for Group {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in expand(std::mem::take(&mut self.columns), layout, "select")? {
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
        let keys: Vec<Option<&String>> = self
            .readers
            .iter()
            .zip(&names)
            .filter(|(column, _)| matches!(column, Column::Key(_)))
            .map(|(_, name)| name.as_ref())
            .collect();
        self.masks = match &self.sets {
            Sets::All => vec![vec![true; keys.len()]],
            Sets::Rollup => (0..=keys.len())
                .rev()
                .map(|kept| (0..keys.len()).map(|key| key < kept).collect())
                .collect(),
            Sets::Cube => (0..1usize << keys.len())
                .rev()
                .map(|bits| {
                    (0..keys.len())
                        .map(|key| bits >> (keys.len() - 1 - key) & 1 == 1)
                        .collect()
                })
                .collect(),
            Sets::Named(sets) => {
                let mut masks = Vec::new();
                for set in sets {
                    if let Some(unknown) = set.iter().find(|name| !keys.contains(&Some(name))) {
                        bail!("grouping_sets: \"{unknown}\" is not a key column of the select");
                    }
                    masks.push(
                        keys.iter()
                            .map(|key| key.is_some_and(|key| set.contains(key)))
                            .collect(),
                    );
                }
                masks
            }
        };
        self.keys = self.masks.iter().map(|_| Default::default()).collect();
        let aggregates = self
            .readers
            .iter()
            .filter(|column| matches!(column, Column::Aggregate(..)));
        self.tallies = aggregates.map(|_| Tallies::default()).collect();
        self.layout = layout.clone();
        self.next.start(&Layout::new(names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        // The layout is lent out while the row is read, so that the values read can
        // borrow from it while `find()` changes the groups.
        let layout = std::mem::replace(&mut self.layout, Layout::unknown());
        let pushed = self.push_row(&layout, record);
        self.layout = layout;
        pushed
    }

    fn batches(&self) -> bool {
        true
    }

    fn batch(&mut self, batch: &dyn Batch) -> Result<bool> {
        self.take_batch(batch)
    }

    /// Asks for the tally of a batch when every key is a column as it is, and every
    /// aggregate is a count, sum, average, min or max of a column as it is, of a
    /// native expression, or of none.
    fn partial(&self) -> Option<Partial> {
        if self.masks.len() != 1 {
            return None;
        }
        // Of a stream whose records name their own fields, the names are those of the
        // fields read, and otherwise every column of the input.
        let by_name = self.layout.names_in_records();
        let mut names: Vec<String> = match by_name {
            true => Vec::new(),
            false => self.layout.columns()?.iter().cloned().collect::<Option<_>>()?,
        };
        let place = |reader: &Reader, names: &mut Vec<String>| match by_name {
            false => reader.position(),
            true => {
                let field = reader.field()?;
                Some(names.iter().position(|name| name == field).unwrap_or_else(|| {
                    names.push(field.to_string());
                    names.len() - 1
                }))
            }
        };
        let (mut keys, mut aggregates) = (Vec::new(), Vec::new());
        for column in &self.readers {
            match column {
                Column::Key(reader) => keys.push(place(reader, &mut names)?),
                Column::Aggregate(kind, reader) => {
                    if !matches!(kind, Kind::Count | Kind::Sum | Kind::Avg | Kind::Min | Kind::Max) {
                        return None;
                    }
                    let of = match reader {
                        None => Of::Rows,
                        Some(reader) => match (place(reader, &mut names), reader.native()) {
                            (Some(position), _) => Of::Column(position),
                            (None, Some(native)) => {
                                if by_name {
                                    for name in crate::native::columns(native) {
                                        if !names.contains(&name) {
                                            names.push(name);
                                        }
                                    }
                                }
                                Of::Native(native.clone())
                            }
                            (None, None) => return None,
                        },
                    };
                    aggregates.push((kind.clone(), of));
                }
            }
        }
        Some(Partial {
            tests: Vec::new(),
            names,
            by_name,
            keys,
            aggregates,
        })
    }

    /// Takes in a tally as `take_batch()` would have taken its batch, unless an
    /// accumulator could give another result from it than from the rows one by one;
    /// see `Accumulator::takes()`.
    fn merge(&mut self, tally: &Tally) -> Result<bool> {
        self.settle_all()?;
        let kinds: Vec<Kind> = self
            .readers
            .iter()
            .filter_map(|column| match column {
                Column::Key(_) => None,
                Column::Aggregate(kind, _) => Some(kind.clone()),
            })
            .collect();
        // The place of each group of the tally that there is a group for already.
        let mut found = Vec::with_capacity(tally.groups.len());
        for (parts, tallied) in &tally.groups {
            let place = match self.tallied.get(parts) {
                Some(place) => Some(*place),
                None => {
                    let values: Vec<Value<'_>> = parts.iter().map(Part::value).collect();
                    self.list();
                    let (keys, places) = &self.keys[0];
                    let place = keys.find(&values).map(|number| places[number]);
                    if let Some(place) = place {
                        self.tallied.insert(parts.clone(), place);
                    }
                    place
                }
            };
            found.push(place);
            let members = place.map(|place| &self.groups[place]);
            for (aggregate, tallied) in tallied.iter().enumerate() {
                let takes = match members {
                    Some(members) => members.accumulators[aggregate].takes(tallied),
                    None => Accumulator::new(kinds[aggregate].clone()).takes(tallied),
                };
                if !takes {
                    return Ok(false);
                }
            }
        }
        for ((parts, tallied), place) in tally.groups.iter().zip(found) {
            let place = match place {
                Some(place) => place,
                None => {
                    let key: Vec<Value<'_>> = parts.iter().map(Part::value).collect();
                    let place = self.place(0, &key);
                    self.tallied.insert(parts.clone(), place);
                    place
                }
            };
            for (accumulator, tallied) in self.groups[place].accumulators.iter_mut().zip(tallied) {
                match tallied {
                    Tallied::Count(count) => accumulator.take(*count as usize, None)?,
                    Tallied::Whole(total) => drop(accumulator.add(*total)),
                    Tallied::Decimal(total, scale) => accumulator.add_decimal(*total, *scale)?,
                    Tallied::Bound(bound, scale) => accumulator.step(Some(Tallied::bound(*bound, *scale)))?,
                    Tallied::Average {
                        total, count, scale, ..
                    } => accumulator.average(*total, *count, *scale)?,
                    Tallied::Nothing => {}
                }
            }
        }
        Ok(true)
    }

    fn finish(&mut self) -> Result<()> {
        self.finish_groups()
    }
}

impl Group {
    /// Adds the tallies of an aggregate to its accumulators, which take in values themselves
    /// from then on.
    fn settle(&mut self, aggregate: usize) -> Result<()> {
        let tallies = &mut self.tallies[aggregate];
        if tallies.closed {
            return Ok(());
        }
        let (of, scale) = (std::mem::take(&mut tallies.of), tallies.scale);
        tallies.closed = true;
        for (members, (total, count)) in self.groups.iter_mut().zip(of).filter(|(_, (_, count))| *count > 0) {
            let accumulator = &mut members.accumulators[aggregate];
            match (&accumulator, scale) {
                (Accumulator::Count(_), _) => accumulator.take(count as usize, None)?,
                (Accumulator::Avg { .. }, scale) => accumulator.average(total.into(), count as u64, scale)?,
                (_, None) => drop(accumulator.add(total.into())),
                (_, Some(scale)) => accumulator.add_decimal(total.into(), scale)?,
            }
        }
        Ok(())
    }

    fn settle_all(&mut self) -> Result<()> {
        (0..self.tallies.len()).try_for_each(|aggregate| self.settle(aggregate))
    }

    /// The row path of `Group::push()`, with the layout of the input lent out.
    fn push_row(&mut self, layout: &Layout, record: &dyn Record) -> Result<()> {
        self.settle_all()?;
        let row = Row { layout, record };
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for column in &mut self.readers {
            match column {
                Column::Key(reader) => keys.push(reader.read(row)?),
                Column::Aggregate(_, None) => values.push(None),
                Column::Aggregate(_, Some(reader)) => values.push(Some(reader.read(row)?)),
            }
        }
        for set in 0..self.masks.len() {
            let masked: Vec<Value<'_>> = keys
                .iter()
                .zip(&self.masks[set])
                .map(|(key, kept)| if *kept { key.borrowed() } else { Value::Null })
                .collect();
            let place = self.place(set, &masked);
            for (accumulator, value) in self.groups[place].accumulators.iter_mut().zip(&values) {
                accumulator.step(value.as_ref().map(Value::borrowed))?;
            }
        }
        Ok(())
    }

    /// Takes a batch when every key is a column as it is, and every aggregate is of a
    /// column as it is, of a native expression, or of none. Nothing is changed before
    /// it is known that the batch is taken.
    fn take_batch(&mut self, batch: &dyn Batch) -> Result<bool> {
        if self.masks.len() != 1 {
            return Ok(false);
        }
        let rows = batch.rows();
        let mut keys = Vec::new();
        // For each aggregate, the column it is of or the values of its expression.
        let mut columns = Vec::new();
        let mut vectors = Vec::new();
        for column in &self.readers {
            let (position, vector) = match column {
                Column::Key(reader) => match reader.position() {
                    Some(position) => {
                        keys.push(position);
                        continue;
                    }
                    None => return Ok(false),
                },
                Column::Aggregate(_, None) => (None, None),
                Column::Aggregate(_, Some(reader)) => match (reader.position(), reader.native()) {
                    (Some(position), _) => (Some(position), None),
                    (None, Some(native)) => match native::evaluate(native, batch, &self.layout)? {
                        Some(vector) => (None, Some(vector)),
                        None => return Ok(false),
                    },
                    (None, None) => return Ok(false),
                },
            };
            columns.push(position);
            vectors.push(vector);
        }
        let mut slices = Vec::new();
        for (position, vector) in columns.iter().zip(&vectors) {
            slices.push(match (position, vector) {
                (Some(position), _) => Some(batch.column(*position)?),
                (None, Some(evaluated)) => Some(evaluated.vector.slice()),
                (None, None) => None,
            });
        }
        // The rows of each aggregate that Lua works out, and its values for them in
        // order, found row by row as on the row path, before any group changes.
        let unsure: Vec<Option<&Bits>> = vectors
            .iter()
            .map(|evaluated| evaluated.as_ref().and_then(|evaluated| evaluated.unsure.as_ref()))
            .collect();
        let doubtful = unsure.iter().any(Option::is_some);
        let mut worked: Vec<std::vec::IntoIter<Value<'static>>> = Vec::new();
        if doubtful {
            // A value that is not a number may fail in `step()` of an aggregate that
            // works on values, which the row path would reach in another order.
            let kinds = self.readers.iter().filter_map(|column| match column {
                Column::Key(_) => None,
                Column::Aggregate(kind, _) => Some(kind.clone()),
            });
            let fails = |(kind, slice): (Kind, &Option<Slice<'_>>)| {
                let safe = matches!(
                    kind,
                    Kind::Count
                        | Kind::CountDistinct
                        | Kind::First
                        | Kind::Last
                        | Kind::Collect
                        | Kind::All
                        | Kind::Any
                );
                !safe && matches!(slice, Some(Slice::Other(_)))
            };
            if kinds.zip(&slices).any(fails) {
                return Ok(false);
            }
            let mut found: Vec<Vec<Value<'static>>> = vec![Vec::new(); unsure.len()];
            let (readers, layout) = (&mut self.readers, &self.layout);
            for row in 0..rows {
                if !unsure.iter().any(|unsure| unsure.is_some_and(|unsure| unsure.get(row))) {
                    continue;
                }
                batch.visit(row, &mut |record| {
                    let aggregates = readers.iter_mut().filter_map(|column| match column {
                        Column::Key(_) => None,
                        Column::Aggregate(_, reader) => Some(reader),
                    });
                    for (aggregate, reader) in aggregates.enumerate() {
                        if let (Some(reader), Some(unsure)) = (reader, unsure[aggregate]) {
                            if unsure.get(row) {
                                found[aggregate].push(reader.read(Row { layout, record })?.owned());
                            }
                        }
                    }
                    Ok(())
                })?;
            }
            worked = found.into_iter().map(Vec::into_iter).collect();
        }
        if keys.is_empty() && !doubtful {
            self.settle_all()?;
            let place = self.place(0, &[]);
            for (accumulator, slice) in self.groups[place].accumulators.iter_mut().zip(slices) {
                accumulator.take(rows, slice)?;
            }
            return Ok(true);
        }
        if rows == 0 {
            return Ok(true);
        }
        let mut places = Vec::with_capacity(rows);
        if keys.is_empty() {
            places = vec![self.place(0, &[]); rows];
        }
        // With one key of coded text, the group of each code is found once, as its
        // first row is met.
        let coded = match keys[..] {
            [position] => batch.codes(position),
            _ => None,
        };
        if let Some(coded @ Coded { codes, words, .. }) = &coded {
            let mut found = vec![usize::MAX; words.len() + 1];
            for code in codes.iter() {
                let slot = (*code as usize).min(words.len());
                if found[slot] == usize::MAX {
                    found[slot] = match words.get(slot) {
                        Some(word) => self.place(0, &[coded.word(word)]),
                        None => self.place(0, &[Value::Null]),
                    };
                }
                places.push(found[slot]);
            }
        }
        if !keys.is_empty() && coded.is_none() {
            places = self.placed(batch, &keys)?;
        }
        let kinds = self.readers.iter().filter_map(|column| match column {
            Column::Key(_) => None,
            Column::Aggregate(kind, _) => Some(kind),
        });
        // Whether the tallies of each aggregate took the batch.
        let mut tallied = Vec::with_capacity(slices.len());
        for (aggregate, (kind, slice)) in kinds.zip(&slices).enumerate() {
            let held = match slice {
                Some(Slice::Int64(values) | Slice::Decimal64(values, _)) => values.len() == rows,
                Some(Slice::Double(values)) => values.len() == rows,
                Some(_) => false,
                None => true,
            };
            let evaluated = vectors[aggregate].as_ref();
            let whole =
                held && evaluated.is_none_or(|evaluated| evaluated.nulls.is_none() && evaluated.unsure.is_none());
            let groups = self.groups.len();
            tallied.push(whole && self.tallies[aggregate].take(kind, slice.as_ref(), &places, groups));
        }
        for (aggregate, (slice, position)) in slices.into_iter().zip(&columns).enumerate() {
            if tallied[aggregate] {
                continue;
            }
            self.settle(aggregate)?;
            let held = match &slice {
                Some(Slice::Int64(values) | Slice::Decimal64(values, _)) => values.len(),
                Some(Slice::Double(values)) => values.len(),
                _ => 0,
            };
            let counts = matches!(self.groups[places[0]].accumulators[aggregate], Accumulator::Count(_));
            let sums = matches!(
                self.groups[places[0]].accumulators[aggregate],
                Accumulator::Sum(_) | Accumulator::Total(_)
            );
            let bounds = matches!(
                self.groups[places[0]].accumulators[aggregate],
                Accumulator::Min(_) | Accumulator::Max(_)
            );
            // A sum of whole numbers takes the run of each group at once, unless one
            // could pass 64 bits on the way, and then takes its values row by row.
            let runs = match &slice {
                Some(Slice::Int64(values)) if sums && held == rows => {
                    let runs = group_sums(&places, values, self.groups.len(), None);
                    let fit = self
                        .groups
                        .iter()
                        .zip(&runs)
                        .all(|(members, run)| run.is_none_or(|run| members.accumulators[aggregate].fits(run)));
                    fit.then_some(runs)
                }
                _ => None,
            };
            // An expression with nil or unsure rows takes its values row by row.
            let evaluated = vectors.get(aggregate).and_then(Option::as_ref);
            if let Some(evaluated) =
                evaluated.filter(|evaluated| evaluated.nulls.is_some() || evaluated.unsure.is_some())
            {
                let mut found = worked.get_mut(aggregate).map(std::mem::take).unwrap_or_default();
                for (row, place) in places.iter().enumerate() {
                    let value = match evaluated.is_unsure(row) {
                        true => found.next().unwrap_or(Value::Null),
                        false => evaluated.value(row),
                    };
                    self.groups[*place].accumulators[aggregate].step(Some(value))?;
                }
                continue;
            }
            // Every row has a value, so a count is a count of rows.
            if slice.is_none() || (counts && held == rows) {
                let tally = group_counts(&places, self.groups.len(), None);
                for (members, count) in self.groups.iter_mut().zip(tally) {
                    members.accumulators[aggregate].take(count as usize, None)?;
                }
                continue;
            }
            match slice {
                None => unreachable!("counted above"),
                Some(Slice::Int64(_)) if runs.is_some() => {
                    let runs = runs.expect("checked by the guard");
                    for (members, run) in self.groups.iter_mut().zip(runs) {
                        if let Some(run) = run {
                            members.accumulators[aggregate].add(run);
                        }
                    }
                }
                Some(Slice::Int64(ref values) | Slice::Decimal64(ref values, _)) if bounds && held == rows => {
                    let least = matches!(self.groups[places[0]].accumulators[aggregate], Accumulator::Min(_));
                    let tally = group_bounds(&places, values, self.groups.len(), None, least);
                    let scale = match slice {
                        Some(Slice::Decimal64(_, scale)) => Some(scale),
                        _ => None,
                    };
                    for (members, best) in self.groups.iter_mut().zip(tally) {
                        let value = match (best, scale) {
                            (None, _) => continue,
                            (Some(best), None) => Value::Int(best),
                            (Some(best), Some(scale)) => {
                                Value::Scalar(Scalar::Decimal(Decimal::fit(best.into(), scale)))
                            }
                        };
                        members.accumulators[aggregate].step(Some(value))?;
                    }
                }
                Some(Slice::Decimal64(values, scale)) if sums && held == rows => {
                    let tally = group_sums(&places, &values, self.groups.len(), None);
                    for (members, total) in self.groups.iter_mut().zip(tally) {
                        if let Some(total) = total {
                            let total = Value::Scalar(Scalar::Decimal(Decimal::fit(total, scale)));
                            members.accumulators[aggregate].step(Some(total))?;
                        }
                    }
                }
                Some(slice) => {
                    for (row, place) in places.iter().enumerate() {
                        let value = match (&slice, position) {
                            (Slice::Int64(values), _) if held == rows => Value::Int(values[row]),
                            (Slice::Double(values), _) if held == rows => Value::Float(values[row]),
                            (Slice::Other(value), _) => value(row),
                            (_, Some(position)) => batch.value(*position, row),
                            (Slice::Decimal64(values, scale), None) => {
                                Value::Scalar(Scalar::Decimal(Decimal::fit(values[row].into(), *scale)))
                            }
                            (_, None) => unreachable!("an expression gives one of the kinds above"),
                        };
                        self.groups[*place].accumulators[aggregate].step(Some(value))?;
                    }
                }
            }
        }
        Ok(true)
    }

    /// The place in `groups` of the group of each row of `batch`, by the key columns at
    /// `keys`. A group is made as its first row is met.
    fn placed(&mut self, batch: &dyn Batch, keys: &[usize]) -> Result<Vec<usize>> {
        let rows = batch.rows();
        // Each column as whole numbers that are equal only for equal values: the values, or
        // the codes of text, which say nothing of another batch's.
        let mut columns = Vec::with_capacity(keys.len());
        let mut lasting = true;
        for position in keys {
            let coded = batch.codes(*position);
            columns.push(match (&coded, batch.column(*position)?) {
                (Some(coded), _) => {
                    lasting = false;
                    Cow::Owned(coded.codes.iter().map(|code| i64::from(*code)).collect())
                }
                (None, Slice::Int64(values)) if values.len() == rows => values,
                (None, Slice::Int32(values)) if values.len() == rows => {
                    Cow::Owned(values.iter().map(|value| i64::from(*value)).collect::<Vec<i64>>())
                }
                _ => break,
            });
        }
        let mut places = Vec::with_capacity(rows);
        let mut values = Vec::with_capacity(keys.len());
        // Until a group is listed, `wholes` has every one there is.
        let mut place = |group: &mut Group, row: usize, whole: bool| {
            values.clear();
            values.extend(keys.iter().map(|position| batch.value(*position, row)));
            match whole && group.listed == 0 {
                true => group.add(0, &values),
                false => group.place(0, &values),
            }
        };
        if columns.len() < keys.len() {
            places.extend((0..rows).map(|row| place(self, row, false)));
            return Ok(places);
        }
        let fresh = || (Ints::new(keys.len()), Vec::new());
        let held = self.wholes.take().filter(|_| lasting);
        let (mut ints, mut found) = held.unwrap_or_else(fresh);
        let mut key = vec![0; keys.len()];
        for row in 0..rows {
            key.iter_mut()
                .zip(&columns)
                .for_each(|(key, values)| *key = values[row]);
            let number = ints.number(&key) as usize;
            if number == found.len() {
                found.push(place(self, row, lasting));
            }
            places.push(found[number]);
        }
        self.wholes = lasting.then_some((ints, found));
        Ok(places)
    }

    fn finish_groups(&mut self) -> Result<()> {
        self.settle_all()?;
        let keyed = self.readers.iter().any(|column| matches!(column, Column::Key(_)));
        if self.groups.is_empty() && !keyed {
            self.place(0, &[]);
        }
        let mut groups = std::mem::take(&mut self.groups);
        groups.sort_by_key(|members| members.set);
        let mut held = self.next.batches().then(|| Held::new(self.readers.len()));
        for (count, members) in groups.into_iter().enumerate() {
            crate::io::check_at(count)?;
            let mut keys = members.keys.into_iter();
            let mut accumulators = members.accumulators.into_iter();
            let value = |column: &Column| match column {
                Column::Key(_) => keys.next(),
                Column::Aggregate(..) => accumulators.next().map(|accumulator| accumulator.value()),
            };
            let values: Vec<Value> = self.readers.iter().filter_map(value).collect();
            match &mut held {
                Some(held) => held.push(&values, &mut *self.next)?,
                None => self.next.push(&values)?,
            }
        }
        if let Some(held) = &mut held {
            held.give(&mut *self.next)?;
        }
        self.next.finish()
    }
}

/// How many rows each of `groups` groups has, where `places` gives the group of each
/// row, leaving out the rows that `nulls` says are null.
pub fn group_counts(places: &[usize], groups: usize, nulls: Option<&Bits>) -> Vec<i64> {
    let mut counts = vec![0i64; groups];
    for (row, place) in places.iter().enumerate() {
        if !nulls.is_some_and(|nulls| nulls.get(row)) {
            counts[*place] += 1;
        }
    }
    counts
}

/// The sum of the `values` of each group, as `group_counts()` finds the groups, or
/// `None` for a group with no value.
pub fn group_sums(places: &[usize], values: &[i64], groups: usize, nulls: Option<&Bits>) -> Vec<Option<i128>> {
    let mut sums = vec![None; groups];
    for (row, (place, value)) in places.iter().zip(values).enumerate() {
        if !nulls.is_some_and(|nulls| nulls.get(row)) {
            *sums[*place].get_or_insert(0) += i128::from(*value);
        }
    }
    sums
}

/// The least of the `values` of each group, or with `least` false the greatest, as
/// `group_counts()` finds the groups, or `None` for a group with no value.
pub fn group_bounds(
    places: &[usize],
    values: &[i64],
    groups: usize,
    nulls: Option<&Bits>,
    least: bool,
) -> Vec<Option<i64>> {
    let mut bounds: Vec<Option<i64>> = vec![None; groups];
    for (row, (place, value)) in places.iter().zip(values).enumerate() {
        if nulls.is_some_and(|nulls| nulls.get(row)) {
            continue;
        }
        let bound = &mut bounds[*place];
        if bound.is_none_or(|bound| if least { *value < bound } else { *value > bound }) {
            *bound = Some(*value);
        }
    }
    bounds
}

/// Gathers rows into groups by key columns, as `Group` does, and gives each group a
/// column for each value of the `on` column, holding an aggregate of the rows with that
/// value, e.g. a column per quarter with the sum of the amounts in it.
///
/// The new columns are those in `columns`, or without it every value of `on` in the
/// order first seen. A group with no rows for a column has null there, or 0 for a
/// count.
///
/// NOTE: the output columns are only known once the input has ended, so the next stage
/// is started then.
pub struct Pivot {
    keys: Vec<GroupColumn>,
    on: Option<Expr>,
    kind: Kind,
    of: Option<Expr>,
    columns: Option<Vec<String>>,
    readers: Vec<Reader>,
    names: Vec<Option<String>>,
    on_reader: Option<Reader>,
    of_reader: Option<Reader>,
    layout: Layout,
    known: Keys,
    /// Each group: its key values, and the accumulator of each value of `on` it has, by
    /// the place of that value in `seen`.
    groups: Vec<(Vec<Value<'static>>, Vec<Option<Accumulator>>)>,
    /// Each value of `on`, as text, in the order first seen, and the place of each.
    seen: Vec<String>,
    places: hashbrown::HashMap<String, usize, foldhash::fast::RandomState>,
    next: Box<dyn Stage>,
}

impl Pivot {
    pub fn new(
        keys: Vec<GroupColumn>,
        on: Expr,
        kind: Kind,
        of: Option<Expr>,
        columns: Option<Vec<String>>,
        next: Box<dyn Stage>,
    ) -> Self {
        Pivot {
            keys,
            on: Some(on),
            kind,
            of,
            columns,
            readers: Vec::new(),
            names: Vec::new(),
            on_reader: None,
            of_reader: None,
            layout: Layout::unknown(),
            known: Keys::default(),
            groups: Vec::new(),
            seen: Vec::new(),
            places: Default::default(),
            next,
        }
    }
}

impl Stage for Pivot {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for column in std::mem::take(&mut self.keys) {
            let GroupExpr::Key(expr) = column.expr else {
                unreachable!("the keys of a pivot are key columns");
            };
            let (reader, inherited) = Reader::new(expr, layout)?;
            self.names.push(column.name.or(inherited));
            self.readers.push(reader);
        }
        self.on_reader = self
            .on
            .take()
            .map(|on| Reader::new(on, layout))
            .transpose()?
            .map(|on| on.0);
        self.of_reader = self
            .of
            .take()
            .map(|of| Reader::new(of, layout))
            .transpose()?
            .map(|of| of.0);
        self.layout = layout.clone();
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut keys = Vec::with_capacity(self.readers.len());
        for reader in &mut self.readers {
            keys.push(reader.read(row)?);
        }
        let on = match &mut self.on_reader {
            Some(reader) => reader.read(row)?.infer(),
            None => unreachable!("start() sets the reader"),
        };
        if on == Value::Null {
            return Ok(());
        }
        let on = on.text();
        let column = match self.places.get(&*on) {
            Some(column) => *column,
            None => {
                self.seen.push(on.to_string());
                self.places.insert(on.into_owned(), self.seen.len() - 1);
                self.seen.len() - 1
            }
        };
        let value = match &mut self.of_reader {
            Some(reader) => Some(reader.read(row)?),
            None => None,
        };
        let place = match self.known.number(&keys) {
            (_, true) => {
                self.groups.push((keys.iter().map(Value::owned).collect(), Vec::new()));
                self.groups.len() - 1
            }
            (number, false) => number,
        };
        let accumulators = &mut self.groups[place].1;
        if accumulators.len() <= column {
            accumulators.resize_with(column + 1, || None);
        }
        let kind = &self.kind;
        accumulators[column]
            .get_or_insert_with(|| Accumulator::new(kind.clone()))
            .step(value)
    }

    fn finish(&mut self) -> Result<()> {
        let columns = self.columns.take().unwrap_or_else(|| self.seen.clone());
        let names = self.names.iter().cloned().chain(columns.iter().cloned().map(Some));
        self.next.start(&Layout::new(names.collect()))?;
        if self.groups.is_empty() && self.readers.is_empty() {
            self.groups.push((Vec::new(), Vec::new()));
        }
        for (mut values, accumulators) in std::mem::take(&mut self.groups) {
            for column in &columns {
                let place = self.places.get(column.as_str()).copied();
                match place.and_then(|place| accumulators.get(place)).and_then(Option::as_ref) {
                    Some(accumulator) => values.push(accumulator.value()),
                    None if matches!(self.kind, Kind::Count | Kind::CountDistinct) => values.push(Value::Int(0)),
                    None => values.push(Value::Null),
                }
            }
            self.next.push(&values)?;
        }
        self.next.finish()
    }
}

/// One value of a key in a form that is equal for values that are equal as a program
/// sees them: `7`, `7.0`, `7.00` and the CSV text `7` are one, and `007` and the JSON
/// string `"7"` are text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Canon<'a> {
    Null,
    Bool(bool),
    Int(i64),
    /// A number that is not a whole number of 64 bits, as its text without the zeros
    /// that end its fraction, e.g. `1.5` for `1.50`.
    Number(Cow<'a, str>),
    Str(Cow<'a, str>),
    /// Any other value, by its kind and its canonical text, e.g. a date.
    Other(&'static str, Cow<'a, str>),
}

impl<'v> Canon<'v> {
    fn of(value: &'v Value<'_>) -> Canon<'v> {
        // The text of a number that is not an `i64`, which may still be a whole one.
        let number = |text: String| match text.parse::<i64>() {
            Ok(whole) => Canon::Int(whole),
            Err(_) => Canon::Number(text.into()),
        };
        match value.borrowed().infer() {
            Value::Null => Canon::Null,
            Value::Bool(value) => Canon::Bool(value),
            Value::Int(value) => Canon::Int(value),
            Value::Float(value) if value.fract() == 0.0 && (-9.2e18..9.2e18).contains(&value) => {
                Canon::Int(value as i64)
            }
            Value::Float(value) => number(value.to_string()),
            Value::Str(text) | Value::Text(text) => Canon::Str(text),
            Value::Scalar(Scalar::Decimal(decimal)) => number(decimal.canonical()),
            Value::Scalar(Scalar::Int128(value)) => number(value.to_string()),
            Value::Scalar(scalar) => Canon::Other(scalar.kind().name(), scalar.canonical().into()),
            other => Canon::Other(other.kind(), other.text().into_owned().into()),
        }
    }

    fn owned(&self) -> Canon<'static> {
        match self {
            Canon::Null => Canon::Null,
            Canon::Bool(value) => Canon::Bool(*value),
            Canon::Int(value) => Canon::Int(*value),
            Canon::Number(text) => Canon::Number(text.to_string().into()),
            Canon::Str(text) => Canon::Str(text.to_string().into()),
            Canon::Other(kind, text) => Canon::Other(kind, text.to_string().into()),
        }
    }
}

/// Gives each distinct key, a list of values, a number from 0 in the order the keys are
/// first met. Two keys are the same when their values are equal as `Canon` has them.
#[derive(Default)]
pub struct Keys {
    table: hashbrown::HashTable<(Box<[Canon<'static>]>, usize)>,
    hasher: foldhash::fast::FixedState,
}

impl Keys {
    /// The number of `key`, and whether it is the first time the key is met.
    pub fn number(&mut self, key: &[Value<'_>]) -> (usize, bool) {
        let canon: Vec<Canon<'_>> = key.iter().map(Canon::of).collect();
        let hash = self.hasher.hash_one(&canon[..]);
        if let Some((_, number)) = self.table.find(hash, |(known, _)| **known == canon[..]) {
            return (*number, false);
        }
        let number = self.table.len();
        let owned = canon.iter().map(Canon::owned).collect();
        let hasher = &self.hasher;
        self.table
            .insert_unique(hash, (owned, number), |(known, _)| hasher.hash_one(&known[..]));
        (number, true)
    }

    /// The number of `key` if it has been met.
    pub fn find(&self, key: &[Value<'_>]) -> Option<usize> {
        let canon: Vec<Canon<'_>> = key.iter().map(Canon::of).collect();
        let hash = self.hasher.hash_one(&canon[..]);
        self.table
            .find(hash, |(known, _)| **known == canon[..])
            .map(|(_, number)| *number)
    }

    /// How many keys have been met.
    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A value of a key exactly as it is, for the kinds of value `Group::batch()`
/// remembers. Two values with equal parts have the same number in `Keys`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(Box<str>),
    Text(Box<str>),
    Decimal(i64, u8),
}

impl Part {
    /// The part of `value`, which `feed()` has taken.
    pub fn of(value: &Value<'_>) -> Part {
        match value {
            Value::Null => Part::Null,
            Value::Bool(value) => Part::Bool(*value),
            Value::Int(value) => Part::Int(*value),
            Value::Float(value) => Part::Float(value.to_bits()),
            Value::Str(text) => Part::Str(text.as_ref().into()),
            Value::Text(text) => Part::Text(text.as_ref().into()),
            Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => Part::Decimal(small.mantissa(), small.scale()),
            _ => unreachable!("feed() takes no other value"),
        }
    }

    /// Hashes `value` as `hash()` hashes its part, and gives whether it has one.
    pub fn feed(value: &Value<'_>, hasher: &mut impl Hasher) -> bool {
        match value {
            Value::Null => hasher.write_u8(0),
            Value::Bool(value) => hasher.write_u16(0x100 | u16::from(*value)),
            Value::Int(value) => {
                hasher.write_u8(2);
                hasher.write_i64(*value);
            }
            Value::Float(value) => {
                hasher.write_u8(3);
                hasher.write_u64(value.to_bits());
            }
            Value::Str(text) | Value::Text(text) => {
                hasher.write_u8(if matches!(value, Value::Str(_)) { 4 } else { 5 });
                hasher.write(text.as_bytes());
                hasher.write_u8(0xff);
            }
            Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
                hasher.write_u8(6);
                hasher.write_i64(small.mantissa());
                hasher.write_u8(small.scale());
            }
            _ => return false,
        }
        true
    }

    /// The value the part was taken from.
    pub fn value(&self) -> Value<'_> {
        match self {
            Part::Null => Value::Null,
            Part::Bool(value) => Value::Bool(*value),
            Part::Int(value) => Value::Int(*value),
            Part::Float(bits) => Value::Float(f64::from_bits(*bits)),
            Part::Str(text) => Value::Str(Cow::Borrowed(text)),
            Part::Text(text) => Value::Text(Cow::Borrowed(text)),
            Part::Decimal(mantissa, scale) => {
                Value::Scalar(Scalar::Decimal(Decimal::fit((*mantissa).into(), (*scale).into())))
            }
        }
    }

    /// The hash of a key's parts, as `feed()` gives it for their values.
    pub fn hashed(parts: &[Part], hasher: &impl BuildHasher) -> u64 {
        let mut hashing = hasher.build_hasher();
        parts.iter().for_each(|part| {
            Part::feed(&part.value(), &mut hashing);
        });
        hashing.finish()
    }

    pub fn is(&self, value: &Value<'_>) -> bool {
        match (self, value) {
            (Part::Null, Value::Null) => true,
            (Part::Bool(a), Value::Bool(b)) => a == b,
            (Part::Int(a), Value::Int(b)) => a == b,
            (Part::Float(a), Value::Float(b)) => *a == b.to_bits(),
            (Part::Str(a), Value::Str(b)) | (Part::Text(a), Value::Text(b)) => **a == **b,
            (Part::Decimal(a, s), Value::Scalar(Scalar::Decimal(Decimal::Small(b)))) => (*a, *s) == b.parts(),
            _ => false,
        }
    }
}

/// A sum of whole numbers as a value: an integer where it fits 64 bits, and else a
/// 128-bit one.
fn integer(sum: i128) -> Value<'static> {
    match i64::try_from(sum) {
        Ok(sum) => Value::Int(sum),
        Err(_) => Value::Scalar(Scalar::Int128(sum)),
    }
}

/// The running state of one aggregate for one group.
pub enum Accumulator {
    Count(i64),
    /// The sum is a whole number of up to 128 bits until a value has a fractional part.
    Sum(Number),
    /// A sum that has met a scalar; see `scalar::arithmetic()`.
    Total(Value<'static>),
    Avg {
        sum: f64,
        /// The sum once a value was a scalar, which `sum` is then no part of.
        exact: Option<Value<'static>>,
        count: u64,
    },
    Distinct(Box<Keys>),
    /// The values, for the aggregates that need them all: `Kind::Percentile`,
    /// `Kind::Collect` and `Kind::StringAgg`.
    Values(Kind, Vec<Value<'static>>),
    /// The count, mean and sum of squared distances from the mean of the numbers so far,
    /// and whether the aggregate is the standard deviation.
    Spread {
        count: u64,
        mean: f64,
        squares: f64,
        root: bool,
    },
    /// Whether every value so far was true, and whether any was. `None` before the first.
    Truth(Kind, Option<(bool, bool)>),
    Min(Option<Value<'static>>),
    Max(Option<Value<'static>>),
    First(Option<Value<'static>>),
    Last(Option<Value<'static>>),
}

#[derive(Clone, Copy)]
pub enum Number {
    Int(i128),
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
            Kind::CountDistinct => Accumulator::Distinct(Box::default()),
            Kind::Percentile(_) | Kind::Collect | Kind::StringAgg(_) => Accumulator::Values(kind, Vec::new()),
            Kind::Stddev | Kind::Variance => Accumulator::Spread {
                count: 0,
                mean: 0.0,
                squares: 0.0,
                root: kind == Kind::Stddev,
            },
            Kind::All | Kind::Any => Accumulator::Truth(kind, None),
        }
    }

    /// Takes in the value of one row. `None` is a row of an aggregate that has no
    /// column, which is a `count()`. A null value is skipped.
    pub fn step(&mut self, value: Option<Value<'_>>) -> Result<()> {
        // The untyped text `false`, as CSV gives it, is false to `all()` and `any()`.
        let value = match value {
            Some(Value::Text(text)) if matches!(self, Accumulator::Truth(..)) && text == "false" => {
                Some(Value::Bool(false))
            }
            value => value,
        };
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
                Number::Int(sum) => add("sum", &integer(*sum), &value)?,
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
            Accumulator::Distinct(seen) => {
                seen.number(std::slice::from_ref(&value));
            }
            Accumulator::Values(kind, values) => {
                if matches!(kind, Kind::Percentile(_)) {
                    number("percentile", &value)?;
                }
                values.push(value.owned());
            }
            Accumulator::Spread {
                count, mean, squares, ..
            } => {
                let value = number("stddev", &value)?.float();
                *count += 1;
                let distance = value - *mean;
                *mean += distance / *count as f64;
                *squares += distance * (value - *mean);
            }
            Accumulator::Truth(_, truth) => {
                let (every, some) = truth.unwrap_or((true, false));
                let holds = value != Value::Bool(false);
                *truth = Some((every && holds, some || holds));
            }
        }
        Ok(())
    }

    /// Takes in a column of `rows` rows, or `rows` rows of an aggregate that has no
    /// column. The result is what `step()` gives for the rows one by one, but for a sum
    /// of integers that passes the largest integer on the way and comes back: `step()`
    /// leaves that a float, and this gives the integer.
    pub fn take(&mut self, rows: usize, column: Option<Slice<'_>>) -> Result<()> {
        let Some(column) = column else {
            return match self {
                Accumulator::Count(count) => {
                    *count += rows as i64;
                    Ok(())
                }
                _ => (0..rows).try_for_each(|_| self.step(None)),
            };
        };
        // Whole numbers as 64-bit integers, or one by one.
        fn whole(column: &Slice<'_>, mut each: impl FnMut(i64)) -> bool {
            match column {
                Slice::Int64(values) => values.iter().for_each(|value| each(*value)),
                Slice::Int32(values) => values.iter().for_each(|value| each(i64::from(*value))),
                _ => return false,
            }
            true
        }
        let column = match column {
            Slice::Decimal64(values, scale) => {
                let decimal = |mantissa: i128| Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa, scale)));
                return match (&*self, simd::range(&values)) {
                    (Accumulator::Sum(_) | Accumulator::Total(_), Some(_)) => {
                        self.step(Some(decimal(simd::total(&values))))
                    }
                    (Accumulator::Min(_), Some((least, _))) => self.step(Some(decimal(least.into()))),
                    (Accumulator::Max(_), Some((_, most))) => self.step(Some(decimal(most.into()))),
                    _ => self.take_decimals(values.iter().map(|value| i128::from(*value)), scale),
                };
            }
            Slice::Decimal32(values, scale) => {
                return self.take_decimals(values.iter().map(|value| i128::from(*value)), scale)
            }
            Slice::Decimal128(values, scale) => return self.take_decimals(values.iter().copied(), scale),
            column => column,
        };
        let held = match &column {
            Slice::Int64(values) => values.len(),
            Slice::Int32(values) => values.len(),
            Slice::Double(values) => values.len(),
            _ => 0,
        };
        match (&mut *self, &column) {
            (Accumulator::Count(count), Slice::Int64(_) | Slice::Int32(_) | Slice::Double(_)) => *count += held as i64,
            (Accumulator::Sum(Number::Int(_)), Slice::Int64(values)) => {
                if !self.add(simd::total(values)) {
                    values
                        .iter()
                        .try_for_each(|value| self.step(Some(Value::Int(*value))))?;
                }
            }
            (Accumulator::Min(_), Slice::Int64(values)) if held > 0 => {
                let least = simd::range(values).map_or(0, |(least, _)| least);
                self.step(Some(Value::Int(least)))?;
            }
            (Accumulator::Max(_), Slice::Int64(values)) if held > 0 => {
                let most = simd::range(values).map_or(0, |(_, most)| most);
                self.step(Some(Value::Int(most)))?;
            }
            (Accumulator::Sum(Number::Int(_)), Slice::Int32(values)) => {
                let total = values.iter().map(|value| i128::from(*value)).sum();
                if !self.add(total) {
                    values
                        .iter()
                        .try_for_each(|value| self.step(Some(Value::Int(i64::from(*value)))))?;
                }
            }
            (Accumulator::Sum(Number::Float(sum)), Slice::Double(values)) => {
                values.iter().for_each(|value| *sum += value)
            }
            (
                Accumulator::Avg {
                    sum,
                    exact: None,
                    count,
                },
                Slice::Int64(_) | Slice::Int32(_),
            ) => {
                whole(&column, |value| *sum += value as f64);
                *count += held as u64;
            }
            (
                Accumulator::Avg {
                    sum,
                    exact: None,
                    count,
                },
                Slice::Double(values),
            ) => {
                values.iter().for_each(|value| *sum += value);
                *count += held as u64;
            }
            (Accumulator::Min(_) | Accumulator::Max(_), Slice::Int64(_) | Slice::Int32(_)) if held > 0 => {
                let least = matches!(self, Accumulator::Min(_));
                let mut found = if least { i64::MAX } else { i64::MIN };
                whole(&column, |value| {
                    found = if least { found.min(value) } else { found.max(value) }
                });
                self.step(Some(Value::Int(found)))?;
            }
            (_, Slice::Int64(values)) => values
                .iter()
                .try_for_each(|value| self.step(Some(Value::Int(*value))))?,
            (_, Slice::Int32(values)) => values
                .iter()
                .try_for_each(|value| self.step(Some(Value::Int(i64::from(*value)))))?,
            (_, Slice::Double(values)) => values
                .iter()
                .try_for_each(|value| self.step(Some(Value::Float(*value))))?,
            (_, Slice::Other(value)) => (0..rows).try_for_each(|row| self.step(Some(value(row))))?,
            (_, Slice::Decimal64(..) | Slice::Decimal32(..) | Slice::Decimal128(..)) => unreachable!("taken above"),
        }
        Ok(())
    }

    /// Whether this can take in `tallied` and come to what it would from the values
    /// one by one. An average of whole numbers adds them as floats, which keeps
    /// them exactly while every sum is below 2^53, so no order of adding them can
    /// change it.
    pub fn takes(&self, tallied: &Tallied) -> bool {
        match (self, tallied) {
            (_, Tallied::Whole(total)) => self.fits(*total),
            (Accumulator::Avg { sum, exact: None, .. }, Tallied::Average { reach, scale: None, .. }) => {
                sum.fract() == 0.0 && sum.abs() + *reach as f64 <= EXACT as f64
            }
            (Accumulator::Avg { exact, count, .. }, Tallied::Average { scale: Some(_), .. }) => {
                exact.is_some() || *count == 0
            }
            (_, Tallied::Average { .. }) => false,
            _ => true,
        }
    }

    /// Takes in the total and count of some whole numbers, or of decimal mantissas of
    /// `scale`, for an average that `takes()` them.
    pub fn average(&mut self, total: i128, more: u64, scale: Option<u8>) -> Result<()> {
        let Accumulator::Avg { sum, exact, count } = self else {
            return Ok(());
        };
        match scale {
            None => *sum += total as f64,
            Some(scale) => {
                let total = Value::Scalar(Scalar::Decimal(Decimal::fit(total, i64::from(scale))));
                *exact = Some(match exact.take() {
                    Some(exact) => {
                        scalar::arithmetic(Op::Add, &exact, &total).map_err(|error| anyhow!("avg: {error}"))?
                    }
                    None => total,
                });
            }
        }
        *count += more;
        Ok(())
    }

    /// Whether this is a sum of whole numbers that can take in `total` exactly, as
    /// `step()` would take its values one by one.
    pub fn fits(&self, total: i128) -> bool {
        matches!(self, Accumulator::Sum(Number::Int(sum)) if sum.checked_add(total).is_some())
    }

    /// Takes in the total of some decimals of `scale`, given as a mantissa, as `step()`
    /// would take it as one value. A total that is a small decimal of the same scale
    /// adds the mantissas, which is what decimal addition gives.
    pub fn add_decimal(&mut self, total: i128, scale: u8) -> Result<()> {
        if let Accumulator::Total(Value::Scalar(Scalar::Decimal(Decimal::Small(held)))) = self {
            if held.scale() == scale {
                let sum = Decimal::fit(i128::from(held.mantissa()) + total, i64::from(scale));
                *self = Accumulator::Total(Value::Scalar(Scalar::Decimal(sum)));
                return Ok(());
            }
        }
        self.step(Some(Value::Scalar(Scalar::Decimal(Decimal::fit(
            total,
            i64::from(scale),
        )))))
    }

    /// Takes in the total of some whole numbers, for a sum, and gives whether it did;
    /// see `fits()`. A caller that is refused steps through the values.
    pub fn add(&mut self, total: i128) -> bool {
        if !self.fits(total) {
            return false;
        }
        if let Accumulator::Sum(Number::Int(sum)) = self {
            *sum += total;
        }
        true
    }

    /// Takes in decimals of one scale, given as their mantissas. A sum takes their total
    /// as one value, and a least or greatest the one they have.
    fn take_decimals(&mut self, mut mantissas: impl ExactSizeIterator<Item = i128> + Clone, scale: i64) -> Result<()> {
        let decimal = |mantissa: i128| Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa, scale)));
        if mantissas.len() == 0 {
            return Ok(());
        }
        let total = || {
            mantissas
                .clone()
                .try_fold(0i128, |total, mantissa| total.checked_add(mantissa))
        };
        match (&mut *self, total()) {
            (Accumulator::Count(count), _) => *count += mantissas.len() as i64,
            (Accumulator::Sum(_) | Accumulator::Total(_), Some(total)) => self.step(Some(decimal(total)))?,
            (Accumulator::Min(_), _) => self.step(Some(decimal(mantissas.min().unwrap_or_default())))?,
            (Accumulator::Max(_), _) => self.step(Some(decimal(mantissas.max().unwrap_or_default())))?,
            _ => mantissas.try_for_each(|mantissa| self.step(Some(decimal(mantissa))))?,
        }
        Ok(())
    }

    /// The aggregate of the values taken in. With no values a count or sum is 0, and
    /// any other aggregate is null.
    pub fn value(&self) -> Value<'static> {
        match self {
            Accumulator::Count(count) => Value::Int(*count),
            Accumulator::Sum(Number::Int(sum)) => integer(*sum),
            Accumulator::Sum(Number::Float(sum)) => Value::Float(*sum),
            Accumulator::Total(total) => total.clone(),
            Accumulator::Distinct(seen) => Value::Int(seen.len() as i64),
            Accumulator::Values(Kind::Collect, values) => Value::Array(values.clone().into()),
            Accumulator::Values(Kind::StringAgg(between), values) => {
                let texts: Vec<_> = values.iter().map(Value::text).collect();
                Value::Str(texts.join(between).into())
            }
            Accumulator::Values(Kind::Percentile(fraction), values) => {
                let mut numbers: Vec<f64> = values
                    .iter()
                    .filter_map(|value| number("", value).ok())
                    .map(Number::float)
                    .collect();
                numbers.sort_by(f64::total_cmp);
                match numbers.len() {
                    0 => Value::Null,
                    count => {
                        let place = fraction * (count - 1) as f64;
                        let (below, above) = (numbers[place.floor() as usize], numbers[place.ceil() as usize]);
                        Value::Float(below + (above - below) * place.fract())
                    }
                }
            }
            Accumulator::Values(..) => unreachable!("only three kinds keep their values"),
            Accumulator::Spread { count, .. } if *count < 2 => Value::Null,
            Accumulator::Spread {
                count, squares, root, ..
            } => {
                let variance = squares / (*count - 1) as f64;
                Value::Float(if *root { variance.sqrt() } else { variance })
            }
            Accumulator::Truth(_, None) => Value::Null,
            Accumulator::Truth(kind, Some((every, some))) => {
                Value::Bool(if *kind == Kind::All { *every } else { *some })
            }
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
        Value::Int(value) => Ok(Number::Int(i128::from(*value))),
        Value::Float(value) => Ok(Number::Float(*value)),
        exact if scalar::float(exact).is_some() => Ok(Number::Float(scalar::float(exact).unwrap_or(f64::NAN))),
        other => bail!("{aggregate}: \"{}\" is not a number", other.text()),
    }
}

/// `int` against `float` exactly, with floats in the order of `f64::total_cmp()`: -0.0
/// before 0, and NaN at the ends. `sort::bytes` orders a whole number of at most 53 bits
/// against a float the same way.
pub(crate) fn int_float(int: i64, float: f64) -> Ordering {
    if int.unsigned_abs() <= 1 << 53 || float.is_nan() {
        return (int as f64).total_cmp(&float);
    }
    if float >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    if float < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    // A float of a whole number past 2^53 has no fraction, and a smaller one is on the
    // same side of `int` as its whole part.
    int.cmp(&(float as i64))
}

/// Orders two inferred values, for the stage or aggregate called `user`. Numbers are
/// ordered by value, text by its bytes, false before true, and scalars as
/// `scalar::compare()` orders them.
/// A number comes before text, so a column such as `007, 10, 9` sorts as `9, 10, 007`.
/// Nothing else can be ordered.
pub fn compare(user: &str, a: &Value<'_>, b: &Value<'_>) -> Result<Ordering> {
    Ok(match (a, b) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Int(a), Value::Float(b)) => int_float(*a, *b),
        (Value::Float(a), Value::Int(b)) => int_float(*b, *a).reverse(),
        (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
        (Value::Str(a), Value::Str(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Int(_) | Value::Float(_), Value::Str(_)) => Ordering::Less,
        (Value::Str(_), Value::Int(_) | Value::Float(_)) => Ordering::Greater,
        (Value::Scalar(Scalar::Int128(_) | Scalar::Decimal(_)), Value::Str(_)) => Ordering::Less,
        (Value::Str(_), Value::Scalar(Scalar::Int128(_) | Scalar::Decimal(_))) => Ordering::Greater,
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
    seen: Keys,
    next: Box<dyn Stage>,
}

impl Distinct {
    pub fn new(columns: Vec<Expr>, next: Box<dyn Stage>) -> Self {
        Distinct {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            seen: Keys::default(),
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
        // Without columns the key is the whole row. Where the layout names the columns,
        // every row has the same names, so its values alone are its key.
        match (self.readers.is_empty(), self.layout.columns()) {
            (true, Some(_)) => values.extend((0..record.len()).map(|position| row.at(position))),
            (true, None) => values.push(row.fields()),
            (false, _) => {}
        }
        match self.seen.number(&values) {
            (_, true) => self.next.push(record),
            (_, false) => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::testing::{give, rows, Gather, Given};
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(3000))]

        /// A grouping gives the same from batches as from each row, and fails on the same.
        #[test]
        fn a_grouping_gives_the_same_from_batches(rows in rows(), keys in 0usize..3) {
            let gathered = |given: Given| {
                let gather = Gather::new(matches!(given, Given::Batched));
                let found = gather.rows.clone();
                let column = |name: String, expr| GroupColumn { name: Some(name), expr };
                let of = |kind: Kind| GroupExpr::Aggregate(kind, Some(Expr::Position(2)));
                let columns = (0..keys)
                    .map(|key| column(format!("k{key}"), GroupExpr::Key(Expr::Position(key))))
                    .chain([column("n".into(), GroupExpr::Aggregate(Kind::Count, None))])
                    .chain(
                        [Kind::Count, Kind::Sum, Kind::Avg, Kind::Min, Kind::Max]
                            .into_iter()
                            .enumerate()
                            .map(|(at, kind)| column(format!("a{at}"), of(kind))),
                    );
                let group = Group::new(columns.collect(), Sets::All, Box::new(gather));
                let given = give(&rows, ["a", "b", "c"], given, Box::new(group));
                let rows = found.borrow().clone();
                given.ok().map(|()| rows)
            };
            prop_assert_eq!(gathered(Given::Pushed), gathered(Given::Batched));
        }
    }

    #[test]
    fn whole_numbers_and_floats_order_exactly() {
        let (above, float, below) = (
            Value::Int((1 << 53) + 1),
            Value::Float(9007199254740992.0),
            Value::Int(1 << 53),
        );
        assert_eq!(compare("t", &above, &float).unwrap(), Ordering::Greater);
        assert_eq!(compare("t", &float, &below).unwrap(), Ordering::Equal);
        assert_eq!(compare("t", &above, &below).unwrap(), Ordering::Greater);
        assert_eq!(
            compare("t", &Value::Int(i64::MAX), &Value::Float(i64::MAX as f64)).unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare("t", &Value::Int(0), &Value::Float(-0.0)).unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare("t", &Value::Float(-0.0), &Value::Float(0.0)).unwrap(),
            Ordering::Less
        );
    }

    /// `add_decimal()` gives what `step()` gives with the same total as a decimal, from
    /// a small total, across the largest small mantissa, and from a big one.
    #[test]
    fn decimal_totals_add_as_steps_do() {
        let decimal =
            |mantissa: i128, scale: u8| Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa, i64::from(scale))));
        let limit = i128::from(crate::decimal::MANTISSA);
        for (start, scale) in [
            (0, 2),
            (12_345, 2),
            (limit - 10, 2),
            (-limit + 3, 4),
            (limit * 4, 2),
            (999, 3),
        ] {
            for (total, other) in [(7, 2), (-12_345, 2), (20, 2), (-30, 4), (5, 3), (1, 0)] {
                let mut stepped = Accumulator::new(Kind::Sum);
                stepped.step(Some(decimal(start, scale))).unwrap();
                let mut added = Accumulator::new(Kind::Sum);
                added.step(Some(decimal(start, scale))).unwrap();
                stepped.step(Some(decimal(total, other))).unwrap();
                added.add_decimal(total, other).unwrap();
                assert_eq!(
                    format!("{:?}", stepped.value()),
                    format!("{:?}", added.value()),
                    "{start}/{scale} + {total}/{other}"
                );
            }
        }
    }
}

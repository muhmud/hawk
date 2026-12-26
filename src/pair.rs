//! Stages that take the rows of two streams.
//!
//! Glossary:
//!   side     one of the two streams, `left` or `right`. In `a:join(b)` the left is `a`.
//!   port     the stage that one side pushes its rows into
//!   named    a side whose every row is an object, so its columns are known by name. A
//!            join of two named sides gives objects, and any other gives arrays of the
//!            left row's values followed by the right's.
//!
//! NOTE: both sides are held in memory until the last of them ends, but for a `Combine`
//! that `passes_left()`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{bail, Result};

use crate::group::Keys;
use crate::record::{Layout, Record, Row};
use crate::rows::{Held, Rows};
use crate::stage::{self, Expr, Named, Reader, Stage};
use crate::value::Value;

/// The rows of one side, as they arrived.
#[derive(Default)]
pub struct Side {
    pub layout: Layout,
    pub rows: Rows,
}

impl Side {
    /// The names of the columns if the side is named, in the order they are first seen.
    fn names(&self) -> Option<Vec<String>> {
        if let Some(columns) = self.layout.columns() {
            return columns.iter().cloned().collect();
        }
        if !self.layout.names_in_records() {
            return None;
        }
        let (mut names, mut seen) = (Vec::new(), HashSet::new());
        let mut last = None;
        for row in self.rows.iter() {
            let found = row.names()?;
            if last.is_some() && last == row.names_number() {
                continue;
            }
            last = row.names_number();
            for name in found.iter() {
                if seen.insert(name.as_str()) {
                    names.push(name.clone());
                }
            }
        }
        Some(names)
    }

    fn width(&self) -> usize {
        self.rows.iter().map(|row| row.len()).max().unwrap_or(0)
    }

    /// The number in `known` of the key of each row by `columns`, or `None` for a row
    /// where one of them is null.
    pub(crate) fn keys(&self, columns: Vec<Expr>, known: &mut Keys) -> Result<Vec<Option<usize>>> {
        let mut readers = Vec::new();
        for column in columns {
            readers.push(Reader::new(column, &self.layout)?.0);
        }
        let mut keys = Vec::with_capacity(self.rows.len());
        for record in self.rows.iter() {
            let row = Row {
                layout: &self.layout,
                record: &record,
            };
            let mut values = Vec::with_capacity(readers.len());
            for reader in &mut readers {
                values.push(reader.read(row)?.infer());
            }
            keys.push((!values.contains(&Value::Null)).then(|| known.number(&values).0));
        }
        Ok(keys)
    }

    /// The number in `known` of the key of each row by all of its values, and for a row
    /// with names by those too, in any order, so that `{"a":1}` and `{"b":1}` differ and
    /// `{"a":1,"b":2}` and `{"b":2,"a":1}` do not.
    ///
    /// `names` numbers the lists of names, which a row's key holds by their number.
    fn whole_keys(&self, known: &mut Keys, names: &mut Keys) -> Vec<usize> {
        // The places of `listed` in the order that sorts them, and the number of the
        // names in that order.
        let mut sorted = |listed: &[String]| {
            let mut order: Vec<usize> = (0..listed.len()).collect();
            order.sort_by(|a, b| listed[*a].cmp(&listed[*b]));
            let ordered: Vec<Value<'_>> = order
                .iter()
                .map(|place| Value::Str(listed[*place].as_str().into()))
                .collect();
            (order, names.number(&ordered).0)
        };
        // The names of a row that does not name its own fields, from the layout.
        let given = stage::names(&self.layout).map(|listed| {
            let (order, number) = sorted(&listed);
            (listed, order, number)
        });
        // The names of the last row that named its own, their order and their number.
        let mut last: Option<(usize, Vec<usize>, usize)> = None;
        let mut whole = |row: Held<'_>| {
            let named = match (row.names(), row.names_number()) {
                (Some(listed), Some(names)) => {
                    if !last.as_ref().is_some_and(|(last, ..)| *last == names) {
                        let (order, number) = sorted(listed);
                        last = Some((names, order, number));
                    }
                    last.as_ref()
                        .map(|(_, order, number)| (listed.len(), &order[..], *number))
                }
                _ => given
                    .as_ref()
                    .map(|(listed, order, number)| (listed.len(), &order[..], *number)),
            };
            match named.filter(|(width, ..)| *width == row.len()) {
                Some((_, order, number)) => {
                    // The mark keeps a row with names apart from one without and the
                    // same values.
                    let mut parts = Vec::with_capacity(2 + order.len());
                    parts.push(Value::Str(NAMED.into()));
                    parts.push(Value::Int(number as i64));
                    parts.extend(order.iter().map(|place| row.get(*place)));
                    known.number(&parts).0
                }
                None => {
                    known
                        .number(&(0..row.len()).map(|place| row.get(place)).collect::<Vec<_>>())
                        .0
                }
            }
        };
        self.rows.iter().map(&mut whole).collect()
    }
}

/// The first part of the key of a row with names; see `Side::whole_keys()`.
const NAMED: &str = "\u{0}named";

/// Pushes the rows of one side on, each with names if the side's layout gives them.
struct Emitter {
    /// The names a row that does not name its own fields is given; see `stage::names()`.
    names: Option<Vec<String>>,
}

impl Emitter {
    fn new(side: &Side) -> Self {
        Emitter {
            names: stage::names(&side.layout),
        }
    }

    fn push(&self, row: &Held<'_>, next: &mut dyn Stage) -> Result<()> {
        match (&self.names, row.named()) {
            (Some(names), false) => next.push(&Named { names, record: row }),
            _ => next.push(row),
        }
    }
}

/// The place of each of some names in a row, if it has it.
type Places = Vec<Option<usize>>;

/// Finds the fields that have the names `wanted` in the rows of one side. The places
/// are found once for a side whose layout names its columns, and once for each run of
/// rows that share their names.
struct Finder {
    wanted: Vec<String>,
    /// The place of each wanted name in a row that does not name its own fields.
    fixed: Vec<Option<usize>>,
    /// The places for the names of the last row that named its own, and the number of
    /// those names; see `Held::names_number()`.
    last: Option<(usize, Places)>,
}

impl Finder {
    fn new(side: &Side, wanted: Vec<String>) -> Self {
        Finder {
            fixed: wanted.iter().map(|name| side.layout.position(name)).collect(),
            wanted,
            last: None,
        }
    }

    /// The place in `row` of each wanted name, if it has it.
    fn places(&mut self, row: &Held<'_>) -> &[Option<usize>] {
        let (Some(names), Some(number)) = (row.names(), row.names_number()) else {
            return &self.fixed;
        };
        if !self.last.as_ref().is_some_and(|(last, _)| *last == number) {
            let places = self
                .wanted
                .iter()
                .map(|name| names.iter().position(|field| field == name))
                .collect();
            self.last = Some((number, places));
        }
        &self.last.as_ref().expect("set above").1
    }
}

/// What a `Pair` does with its two sides once both have ended.
pub trait Combine {
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()>;

    /// Whether the rows pass on unchanged as they come, the left's first, so that only
    /// the right's that come before the left ends are held.
    fn passes_left(&self) -> bool {
        false
    }
}

/// Holds the rows of two sides and combines them when both have ended.
pub struct Pair {
    sides: [Side; 2],
    ended: [bool; 2],
    combine: Box<dyn Combine>,
    next: Box<dyn Stage>,
    /// Whether `next` has started, which a `Combine` that `passes_left()` does at the
    /// first row it passes on.
    started: bool,
    /// The names that each side's rows are passed on with; see `Emitter`.
    names: [Option<Vec<String>>; 2],
}

impl Pair {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            self.started = true;
            self.next.start(&Layout::in_records())?;
        }
        Ok(())
    }

    /// Passes on `record`, a row of `side`, for a `Combine` that `passes_left()`.
    fn pass(&mut self, side: usize, record: &dyn Record) -> Result<()> {
        self.start()?;
        match (&self.names[side], record.named()) {
            (Some(names), false) => self.next.push(&Named { names, record }),
            _ => self.next.push(record),
        }
    }

    /// Passes on the rows that the right side gave before the left ended.
    fn pass_held(&mut self) -> Result<()> {
        let held = std::mem::take(&mut self.sides[1].rows);
        for row in held.iter() {
            self.pass(1, &row)?;
        }
        Ok(())
    }
}

impl Pair {
    pub fn new(combine: Box<dyn Combine>, next: Box<dyn Stage>) -> Rc<RefCell<Pair>> {
        Rc::new(RefCell::new(Pair {
            sides: [Side::default(), Side::default()],
            ended: [false, false],
            combine,
            next,
            started: false,
            names: [None, None],
        }))
    }
}

/// The port of one side of a `Pair`.
pub struct Port {
    pair: Rc<RefCell<Pair>>,
    side: usize,
}

impl Port {
    pub fn left(pair: &Rc<RefCell<Pair>>) -> Self {
        Port {
            pair: pair.clone(),
            side: 0,
        }
    }

    pub fn right(pair: &Rc<RefCell<Pair>>) -> Self {
        Port {
            pair: pair.clone(),
            side: 1,
        }
    }
}

impl Stage for Port {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let pair = &mut *self.pair.borrow_mut();
        pair.names[self.side] = stage::names(layout);
        pair.sides[self.side].layout = layout.clone();
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let pair = &mut *self.pair.borrow_mut();
        if pair.combine.passes_left() && (self.side == 0 || pair.ended[0]) {
            return pair.pass(self.side, record);
        }
        pair.sides[self.side].rows.push(record);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let pair = &mut *self.pair.borrow_mut();
        pair.ended[self.side] = true;
        if pair.combine.passes_left() {
            if self.side == 0 {
                pair.pass_held()?;
            }
            if pair.ended != [true, true] {
                return Ok(());
            }
            pair.start()?;
            return pair.next.finish();
        }
        if pair.ended != [true, true] {
            return Ok(());
        }
        let [left, right] = std::mem::take(&mut pair.sides);
        pair.next.start(&Layout::in_records())?;
        pair.combine.combine(left, right, &mut *pair.next)?;
        pair.next.finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JoinKind {
    /// Pairs of rows whose keys are equal.
    Inner,
    /// As `Inner`, with each left row that has no pair.
    Left,
    /// As `Inner`, with each right row that has no pair.
    Right,
    /// As `Inner`, with each row of either side that has no pair.
    Full,
    /// The left rows that have a pair, once each.
    Semi,
    /// The left rows that have no pair.
    Anti,
    /// Every left row with every right row. It takes no keys.
    Cross,
}

/// A test of a joined row: the left row's values and then the right's.
pub type Rest = std::rc::Rc<dyn Fn(&dyn Record) -> Result<bool>>;

/// A test of a pair of rows, the left's and the right's, which a program gives, e.g.
/// `|o, c => o.at >= c.since|`.
pub type Test = std::rc::Rc<dyn Fn(Row<'_>, Row<'_>) -> Result<bool>>;

/// Joins the rows of two sides whose keys are equal. A null key equals nothing.
///
/// The pairs of a left row are in the order of the right side, and rows of the right
/// with no pair come last.
pub struct Join {
    pub kind: JoinKind,
    pub left: Vec<Expr>,
    pub right: Vec<Expr>,
    /// The key columns that are named on both sides, as the left's name and the right's,
    /// e.g. `("customer_id", "id")`. A join of named sides gives each of them once, by the
    /// left's name, with the value of whichever side has a row.
    pub shared: Vec<(String, String)>,
    /// The function that made the join, e.g. `left_join`, for its errors.
    pub function: &'static str,
    /// New names for columns of the right side, or `None` to drop one, e.g.
    /// `[("name", Some("customer_name")), ("qty", None)]`. A join with them fails where a
    /// column of the right that is not shared keeps a name the left has. Without them,
    /// as for SQL, every column keeps its name.
    pub renames: Option<Vec<(String, Option<String>)>>,
    /// What a pair has to pass besides, for a join that keeps a row with no pair. It takes
    /// no shared columns.
    pub rest: Option<Rest>,
    /// What a pair has to pass besides the keys. Without keys every pair is tried.
    pub test: Option<Test>,
}

impl Combine for Join {
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()> {
        let mut known = Keys::default();
        let every = self.kind == JoinKind::Cross || self.left.is_empty();
        let right_keys = right.keys(std::mem::take(&mut self.right), &mut known)?;
        let left_keys = left.keys(std::mem::take(&mut self.left), &mut known)?;
        // The places of the right rows with each key, by its number.
        let mut matches: Vec<Vec<usize>> = vec![Vec::new(); known.len()];
        for (place, key) in right_keys.iter().enumerate() {
            if let Some(key) = key {
                matches[*key].push(place);
            }
        }
        let everything: Vec<usize> = (0..right.rows.len()).collect();
        let mut joiner = Joiner::new(self, &left, &right)?;
        let mut paired = vec![false; right.rows.len()];
        let left_rows = Emitter::new(&left);
        let (rest, test) = (self.rest.take(), self.test.take());
        let passes = |row: &Held<'_>, place: usize| -> Result<bool> {
            let right_row = right.rows.get(place);
            if let Some(rest) = &rest {
                let values: Vec<Value<'_>> = (0..left.width())
                    .map(|at| row.get(at))
                    .chain((0..right.width()).map(|at| right_row.get(at)))
                    .collect();
                if !rest(&values)? {
                    return Ok(false);
                }
            }
            match &test {
                None => Ok(true),
                Some(test) => test(
                    Row {
                        layout: &left.layout,
                        record: row,
                    },
                    Row {
                        layout: &right.layout,
                        record: &right_row,
                    },
                ),
            }
        };
        let mut tried = 0;
        for (row, key) in left.rows.iter().zip(&left_keys) {
            let row = &row;
            let pairs: &[usize] = match (every, key) {
                (true, _) => &everything,
                (_, Some(key)) => matches.get(*key).map_or(&[], Vec::as_slice),
                (_, None) => &[],
            };
            match self.kind {
                JoinKind::Semi | JoinKind::Anti => {
                    let mut paired = false;
                    for place in pairs {
                        tried += 1;
                        crate::io::check_at(tried)?;
                        if passes(row, *place)? {
                            paired = true;
                            break;
                        }
                    }
                    if paired == (self.kind == JoinKind::Semi) {
                        left_rows.push(row, next)?;
                    }
                }
                JoinKind::Left | JoinKind::Full if pairs.is_empty() => joiner.push(Some(row), None, next)?,
                _ => {
                    let mut alone = true;
                    for place in pairs {
                        tried += 1;
                        crate::io::check_at(tried)?;
                        if passes(row, *place)? {
                            alone = false;
                            paired[*place] = true;
                            joiner.push(Some(row), Some(&right.rows.get(*place)), next)?;
                        }
                    }
                    if alone && matches!(self.kind, JoinKind::Left | JoinKind::Full) {
                        joiner.push(Some(row), None, next)?;
                    }
                }
            }
        }
        if matches!(self.kind, JoinKind::Right | JoinKind::Full) {
            for (row, _) in right.rows.iter().zip(&paired).filter(|(_, paired)| !**paired) {
                joiner.push(None, Some(&row), next)?;
            }
        }
        Ok(())
    }
}

/// Where the value of a column of a joined row is found: the place among the left
/// side's names, and among the right side's.
type Sources = (Option<usize>, Option<usize>);

/// Makes the row of a pair of rows, either of which may be missing. A join of two
/// named sides gives the left's columns and then the right's, and any other join the
/// left row's values and then the right's.
struct Joiner {
    /// The names of the output columns and, for each, where its value is found.
    named: Option<(Vec<String>, Vec<Sources>)>,
    left: Option<Finder>,
    right: Option<Finder>,
    widths: (usize, usize),
}

impl Joiner {
    fn new(join: &Join, left: &Side, right: &Side) -> Result<Self> {
        let widths = (left.width(), right.width());
        let Some((left_names, right_names)) = left.names().zip(right.names()) else {
            if join.renames.as_ref().is_some_and(|renames| !renames.is_empty()) {
                bail!("{}: columns are renamed by name, and a side has none", join.function);
            }
            return Ok(Joiner {
                named: None,
                left: None,
                right: None,
                widths,
            });
        };
        let mut columns = Vec::new();
        let mut sources = Vec::new();
        for (place, name) in left_names.iter().enumerate() {
            columns.push(name.clone());
            let other = join
                .shared
                .iter()
                .find(|(left, _)| left == name)
                .and_then(|(_, right)| right_names.iter().position(|other| other == right));
            sources.push((Some(place), other));
        }
        let keyed = |name: &String| join.shared.iter().any(|(_, right)| right == name);
        let renames = join.renames.as_deref().unwrap_or_default();
        for (name, _) in renames {
            if keyed(name) {
                bail!(
                    "{}: {name} is a key of both sides, which is given once and cannot be renamed",
                    join.function
                );
            }
            if !right_names.contains(name) {
                bail!("{}: the right side has no column {name} to rename", join.function);
            }
        }
        let mut clashes = Vec::new();
        for (place, name) in right_names.iter().enumerate() {
            if keyed(name) {
                continue;
            }
            let name = match renames.iter().find(|(old, _)| old == name) {
                Some((_, None)) => continue,
                Some((_, Some(new))) => new,
                None => name,
            };
            if join.renames.is_some() && columns.contains(name) {
                clashes.push(name.clone());
            }
            columns.push(name.clone());
            sources.push((None, Some(place)));
        }
        if let Some(first) = clashes
            .first()
            .filter(|_| !matches!(join.kind, JoinKind::Semi | JoinKind::Anti))
        {
            let keys = match join.kind {
                JoinKind::Cross => "",
                _ => "keys, ",
            };
            bail!(
                "{0}: both sides have {1}; rename the right one, as {0}(other, {keys}{{ {first} = \"{first}_2\" }}), or drop it with false",
                join.function,
                clashes.join(", ")
            );
        }
        Ok(Joiner {
            named: Some((columns, sources)),
            left: Some(Finder::new(left, left_names)),
            right: Some(Finder::new(right, right_names)),
            widths,
        })
    }

    fn push(&mut self, l: Option<&Held<'_>>, r: Option<&Held<'_>>, next: &mut dyn Stage) -> Result<()> {
        let Some((columns, sources)) = &self.named else {
            let mut values = Vec::with_capacity(self.widths.0 + self.widths.1);
            for (row, width) in [(l, self.widths.0), (r, self.widths.1)] {
                values.extend((0..width).map(|position| row.map_or(Value::Null, |row| row.get(position))));
            }
            return next.push(&values);
        };
        let (finders, rows) = ((self.left.as_mut(), self.right.as_mut()), (l, r));
        let lefts = match (finders.0, rows.0) {
            (Some(finder), Some(row)) => finder.places(row),
            _ => &[],
        };
        let rights = match (finders.1, rows.1) {
            (Some(finder), Some(row)) => finder.places(row),
            _ => &[],
        };
        // A shared key column takes the right row's value where the left row has none.
        fn value<'r>(row: Option<&'r Held<'_>>, places: &[Option<usize>], place: Option<usize>) -> Option<Value<'r>> {
            let found = places.get(place?).copied().flatten()?;
            Some(row?.get(found))
        }
        let values: Vec<Value<'_>> = sources
            .iter()
            .map(|(left, right)| {
                value(l, lefts, *left)
                    .or_else(|| value(r, rights, *right))
                    .unwrap_or(Value::Null)
            })
            .collect();
        next.push(&Named {
            names: columns,
            record: &values,
        })
    }
}

/// Combines two sides as sets of rows, where rows are equal if all their values are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SetOp {
    /// The left rows, then the right rows.
    Concat,
    /// The rows of either side, once each.
    Union,
    /// The left rows that the right has too, once each.
    Intersect,
    /// The left rows that the right does not have, once each.
    Except,
}

impl Combine for SetOp {
    fn passes_left(&self) -> bool {
        *self == SetOp::Concat
    }

    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()> {
        let (mut known, mut names) = (Keys::default(), Keys::default());
        let right_keys = right.whole_keys(&mut known, &mut names);
        let left_keys = left.whole_keys(&mut known, &mut names);
        // Whether the right side has each key, and whether a row with it was passed on.
        let mut theirs = vec![false; known.len()];
        right_keys.iter().for_each(|key| theirs[*key] = true);
        let mut seen = vec![false; known.len()];
        let mut first = |key: usize| !std::mem::replace(&mut seen[key], true);
        let emitter = Emitter::new(&left);
        for (row, key) in left.rows.iter().zip(left_keys) {
            let passes = match self {
                SetOp::Concat | SetOp::Union => first(key),
                SetOp::Intersect => theirs[key] && first(key),
                SetOp::Except => !theirs[key] && first(key),
            };
            if passes {
                emitter.push(&row, next)?;
            }
        }
        let emitter = Emitter::new(&right);
        for (row, key) in right.rows.iter().zip(right_keys) {
            let passes = match self {
                SetOp::Concat | SetOp::Union => first(key),
                SetOp::Intersect | SetOp::Except => false,
            };
            if passes {
                emitter.push(&row, next)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keeps the first field of each row it is given.
    struct Firsts(Rc<RefCell<Vec<Value<'static>>>>);

    impl Stage for Firsts {
        fn start(&mut self, _: &Layout) -> Result<()> {
            Ok(())
        }

        fn push(&mut self, record: &dyn Record) -> Result<()> {
            self.0.borrow_mut().push(record.get(0).owned());
            Ok(())
        }

        fn finish(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// Gives `steps` to a concat, each a side and a row or, without one, its end, and
    /// gives the first field of each row it passes on.
    fn concat(steps: &[(usize, Option<i64>)]) -> Result<Vec<Value<'static>>> {
        let firsts = Rc::default();
        let pair = Pair::new(Box::new(SetOp::Concat), Box::new(Firsts(Rc::clone(&firsts))));
        let mut ports = [Port::left(&pair), Port::right(&pair)];
        for port in &mut ports {
            port.start(&Layout::named(["x"]))?;
        }
        for (side, row) in steps {
            match row {
                Some(value) => ports[*side].push(&vec![Value::Int(*value)])?,
                None => ports[*side].finish()?,
            }
        }
        Ok(firsts.take())
    }

    #[test]
    fn concat_gives_the_left_rows_before_the_right_ones() -> Result<()> {
        let ints = |values: &[i64]| values.iter().map(|value| Value::Int(*value)).collect::<Vec<_>>();
        // The right's 3 comes before the left ends, so it waits for the end.
        let steps = [(1, Some(3)), (0, Some(1)), (0, None), (1, Some(4)), (1, None)];
        assert_eq!(concat(&steps)?, ints(&[1, 3, 4]));
        let steps = [(1, Some(3)), (1, None), (0, Some(1)), (0, Some(2)), (0, None)];
        assert_eq!(concat(&steps)?, ints(&[1, 2, 3]));
        Ok(())
    }
}

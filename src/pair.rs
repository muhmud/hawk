//! Stages that take the rows of two streams.
//!
//! Glossary:
//!   side     one of the two streams, `left` or `right`. In `a:join(b)` the left is `a`.
//!   port     the stage that one side pushes its rows into
//!   named    a side whose every row is an object, so its columns are known by name. A
//!            join of two named sides gives objects, and any other gives arrays of the
//!            left row's values followed by the right's.
//!
//! NOTE: both sides are held in memory until the last of them ends.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use anyhow::Result;

use crate::group::key;
use crate::record::{Layout, Record, Row};
use crate::stage::{Expr, Reader, Stage};
use crate::value::Value;

/// The rows of one side, each as `Row::fields()` gives it.
#[derive(Default)]
pub struct Side {
    pub layout: Layout,
    pub rows: Vec<Value<'static>>,
}

impl Side {
    /// The names of the columns if the side is named, in the order they are first seen.
    fn names(&self) -> Option<Vec<String>> {
        let mut names: Vec<String> = self.layout.columns().into_iter().flatten().flatten().cloned().collect();
        if self
            .layout
            .columns()
            .is_some_and(|columns| columns.len() != names.len())
        {
            return None;
        }
        for row in &self.rows {
            let Value::Object(fields) = row else {
                return None;
            };
            for (name, _) in fields.iter() {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        Some(names)
    }

    fn width(&self) -> usize {
        self.rows.iter().map(Record::len).max().unwrap_or(0)
    }

    /// The key of each row by `columns`, or `None` for a row where one of them is null.
    fn keys(&self, columns: Vec<Expr>) -> Result<Vec<Option<String>>> {
        let mut readers = Vec::new();
        for column in columns {
            readers.push(Reader::new(column, &self.layout)?.0);
        }
        let mut keys = Vec::with_capacity(self.rows.len());
        for record in &self.rows {
            let row = Row {
                layout: &self.layout,
                record,
            };
            let mut values = Vec::with_capacity(readers.len());
            for reader in &mut readers {
                values.push(reader.read(row)?.infer());
            }
            keys.push((!values.contains(&Value::Null)).then(|| key(&values)));
        }
        Ok(keys)
    }

    /// The key of each row by all of its values.
    fn whole_keys(&self) -> Vec<String> {
        let whole = |row: &Value<'static>| key(&(0..row.len()).map(|position| row.get(position)).collect::<Vec<_>>());
        self.rows.iter().map(whole).collect()
    }
}

/// What a `Pair` does with its two sides once both have ended.
pub trait Combine {
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()>;
}

/// Holds the rows of two sides and combines them when both have ended.
pub struct Pair {
    sides: [Side; 2],
    ended: [bool; 2],
    combine: Box<dyn Combine>,
    next: Box<dyn Stage>,
}

impl Pair {
    pub fn new(combine: Box<dyn Combine>, next: Box<dyn Stage>) -> Rc<RefCell<Pair>> {
        Rc::new(RefCell::new(Pair {
            sides: [Side::default(), Side::default()],
            ended: [false, false],
            combine,
            next,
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
        self.pair.borrow_mut().sides[self.side].layout = layout.clone();
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let side = &mut self.pair.borrow_mut().sides[self.side];
        let row = Row {
            layout: &side.layout,
            record,
        };
        side.rows.push(row.fields());
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let pair = &mut *self.pair.borrow_mut();
        pair.ended[self.side] = true;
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

/// Joins the rows of two sides whose keys are equal. A null key equals nothing.
///
/// The pairs of a left row are in the order of the right side, and rows of the right
/// with no pair come last.
pub struct Join {
    pub kind: JoinKind,
    pub left: Vec<Expr>,
    pub right: Vec<Expr>,
    /// The key columns that have one name on both sides. A join of named sides gives
    /// each of them once, with the value of whichever side has a row.
    pub shared: Vec<String>,
    /// What is added to the name of a right column that the left has too.
    pub suffix: String,
}

impl Combine for Join {
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()> {
        let left_keys = left.keys(std::mem::take(&mut self.left))?;
        let right_keys = right.keys(std::mem::take(&mut self.right))?;
        let mut matches: HashMap<&str, Vec<usize>> = HashMap::new();
        for (place, key) in right_keys.iter().enumerate() {
            if let Some(key) = key {
                matches.entry(key).or_default().push(place);
            }
        }
        let everything: Vec<usize> = (0..right.rows.len()).collect();
        let named = left.names().zip(right.names());
        let widths = (left.width(), right.width());
        let field = |row: Option<&Value<'static>>, name: &str| {
            row.and_then(|row| row.borrowed().field(name))
                .map(|value| value.owned())
        };
        let joined = |l: Option<&Value<'static>>, r: Option<&Value<'static>>| -> Value<'static> {
            let Some((left_names, right_names)) = &named else {
                let mut values = Vec::with_capacity(widths.0 + widths.1);
                for (row, width) in [(l, widths.0), (r, widths.1)] {
                    values.extend((0..width).map(|position| row.map_or(Value::Null, |row| row.get(position).owned())));
                }
                return Value::Array(values.into());
            };
            let mut fields = Vec::with_capacity(left_names.len() + right_names.len());
            for name in left_names {
                let value = field(l, name).or_else(|| self.shared.contains(name).then(|| field(r, name)).flatten());
                fields.push((name.clone(), value.unwrap_or(Value::Null)));
            }
            for name in right_names.iter().filter(|name| !self.shared.contains(name)) {
                let shown = match left_names.contains(name) {
                    true => format!("{name}{}", self.suffix),
                    false => name.clone(),
                };
                fields.push((shown, field(r, name).unwrap_or(Value::Null)));
            }
            Value::Object(fields.into())
        };
        let mut paired = vec![false; right.rows.len()];
        for (row, key) in left.rows.iter().zip(&left_keys) {
            let pairs: &[usize] = match (self.kind, key) {
                (JoinKind::Cross, _) => &everything,
                (_, Some(key)) => matches.get(key.as_str()).map_or(&[], Vec::as_slice),
                (_, None) => &[],
            };
            match self.kind {
                JoinKind::Semi if !pairs.is_empty() => next.push(row)?,
                JoinKind::Anti if pairs.is_empty() => next.push(row)?,
                JoinKind::Semi | JoinKind::Anti => {}
                JoinKind::Left | JoinKind::Full if pairs.is_empty() => next.push(&joined(Some(row), None))?,
                _ => {
                    for place in pairs {
                        paired[*place] = true;
                        next.push(&joined(Some(row), Some(&right.rows[*place])))?;
                    }
                }
            }
        }
        if matches!(self.kind, JoinKind::Right | JoinKind::Full) {
            for (row, _) in right.rows.iter().zip(&paired).filter(|(_, paired)| !**paired) {
                next.push(&joined(None, Some(row)))?;
            }
        }
        Ok(())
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
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()> {
        let right_keys = right.whole_keys();
        let theirs: HashSet<&str> = right_keys.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        for (row, key) in left.rows.iter().zip(left.whole_keys()) {
            let passes = match self {
                SetOp::Concat => true,
                SetOp::Union => seen.insert(key),
                SetOp::Intersect => theirs.contains(key.as_str()) && seen.insert(key),
                SetOp::Except => !theirs.contains(key.as_str()) && seen.insert(key),
            };
            if passes {
                next.push(row)?;
            }
        }
        for (row, key) in right.rows.iter().zip(&right_keys) {
            let passes = match self {
                SetOp::Concat => true,
                SetOp::Union => seen.insert(key.clone()),
                SetOp::Intersect | SetOp::Except => false,
            };
            if passes {
                next.push(row)?;
            }
        }
        Ok(())
    }
}

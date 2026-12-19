//! Column tables: rows of one schema that are appended and read in order, and held by
//! column once there are enough of them, so that reads take them as batches.
//!
//! Glossary:
//!   delta    the rows appended since the last freeze, held as rows
//!   freeze   sorting the delta by the table's `order` field, if it has one, and
//!            moving it into blocks, which do not change after
//!   frozen   the blocks of a table, oldest first
//!   newest   the greatest `order` value among the frozen rows. A row appended with a
//!            lesser one is refused, so that every frozen block follows the one before,
//!            e.g. with `order = "ts"`, rows of 10:00 cannot follow a block up to 11:00
//!   adding   the rows of one append, which are moved into blocks as they come once they
//!            fill one, and are the table's only when all have come
//!   version  the frozen blocks and the delta as a read began, which appends do not
//!            change
//!
//! NOTE: a column table lives only in a store in memory. Its rows are not logged, and a
//! store on disk refuses one.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::Rc;

use anyhow::{bail, Result};

use super::Row;
use crate::blocks::{Blocks, BLOCK};
use crate::record::Layout;
use crate::record::Record;
use crate::schema::{Kind, Schema};
use crate::sort::{Direction, Sort, SortKey};
use crate::stage::{Expr, Stage};
use crate::value::Value;

/// A table that rows are appended to; see the module's glossary.
pub struct Appended {
    pub name: String,
    pub schema: Rc<Schema>,
    /// The place of the `order` field among the schema's.
    order: Option<usize>,
    version: RefCell<Version>,
    /// How many rows are held before they are moved into blocks, which is `BLOCK` but in tests.
    full: Cell<usize>,
}

/// Puts the rows it is given into blocks.
struct Into(Rc<RefCell<Blocks>>);

impl Stage for Into {
    fn start(&mut self, _layout: &Layout) -> Result<()> {
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.0.borrow_mut().push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.0.borrow_mut().finish()
    }
}

/// See the glossary.
pub struct Adding {
    table: Rc<Appended>,
    /// The rows so far, while they are few.
    rows: Vec<Row>,
    packed: Option<Packed>,
    count: usize,
}

/// Rows in blocks, in the order they came.
#[derive(Default)]
struct Packed {
    blocks: Blocks,
    /// Their least and greatest `order` values, in a table that has an order.
    bounds: Option<(Value<'static>, Value<'static>)>,
    /// Whether a row came after one with a greater `order` value.
    unsorted: bool,
}

impl Packed {
    fn push(&mut self, table: &Appended, row: &Row) -> Result<()> {
        if let Some(at) = table.order {
            let value = &row[at];
            match &mut self.bounds {
                None => self.bounds = Some((value.clone(), value.clone())),
                Some((least, greatest)) => {
                    if table.compare(value, greatest)? != Ordering::Less {
                        *greatest = value.clone();
                    } else {
                        self.unsorted = true;
                        if table.compare(value, least)? == Ordering::Less {
                            *least = value.clone();
                        }
                    }
                }
            }
        }
        self.blocks.push(row)
    }
}

impl Adding {
    /// Adds `row`, which fits the schema. Fails if its `order` value is before the newest.
    pub fn push(&mut self, row: Row) -> Result<()> {
        self.count += 1;
        if let Some(packed) = &mut self.packed {
            self.table.follows(&row)?;
            return packed.push(&self.table, &row);
        }
        self.rows.push(row);
        if self.rows.len() >= self.table.full.get() {
            let mut packed = Packed::default();
            for row in self.rows.drain(..) {
                self.table.follows(&row)?;
                packed.push(&self.table, &row)?;
            }
            self.packed = Some(packed);
        }
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Makes the rows the table's, after those that it has now.
    pub(super) fn finish(self) -> Result<()> {
        let Some(packed) = self.packed else {
            return self.table.append(self.rows);
        };
        self.table.append_packed(packed)
    }

    pub(super) fn table(&self) -> &Rc<Appended> {
        &self.table
    }
}

/// A table's rows as a read began; see the glossary.
#[derive(Clone, Default)]
pub struct Version {
    frozen: Rc<Vec<Rc<Blocks>>>,
    delta: Rc<Vec<Row>>,
    newest: Option<Value<'static>>,
}

impl Version {
    /// How many rows there are.
    pub fn len(&self) -> usize {
        self.frozen.iter().map(|blocks| blocks.len()).sum::<usize>() + self.delta.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Appended {
    /// The table `name` of rows of `schema`, ordered by the field `order` names.
    pub(super) fn new(name: &str, schema: Rc<Schema>, order: Option<&str>) -> Result<Appended> {
        if !schema.key.is_empty() || !schema.indexes.is_empty() {
            bail!("{name}: a column table has no key or index, so its schema names none");
        }
        let order = match order {
            None => None,
            Some(field) => {
                let Some(at) = schema.fields.iter().position(|(known, _)| known == field) else {
                    bail!("{name}: order names {field}, which is not a field of the schema");
                };
                let kind = &schema.fields[at].1;
                if kind.optional {
                    bail!("{name}: order names {field}, which may be missing, so a row could not be placed");
                }
                if matches!(kind.kind, Kind::Any | Kind::List(_) | Kind::Object(_) | Kind::Enum(_)) {
                    bail!(
                        "{name}: order names {field}, a field of {}, whose values have no order",
                        kind.name()
                    );
                }
                Some(at)
            }
        };
        Ok(Appended {
            name: name.to_string(),
            schema,
            order,
            version: RefCell::default(),
            full: Cell::new(BLOCK),
        })
    }

    /// The rows as they are now, which later appends do not change.
    pub fn version(&self) -> Version {
        self.version.borrow().clone()
    }

    /// Puts back `version`, as a transaction that fails does.
    pub(super) fn restore(&self, version: Version) {
        *self.version.borrow_mut() = version;
    }

    /// Adds `rows`, which fit the schema, after those there are, and freezes the delta
    /// once it holds a block. Adds none if a row's `order` value is before the newest.
    fn append(&self, rows: Vec<Row>) -> Result<()> {
        rows.iter().try_for_each(|row| self.follows(row))?;
        let mut version = self.version.borrow_mut();
        Rc::make_mut(&mut version.delta).extend(rows);
        let full = version.delta.len() >= self.full.get();
        drop(version);
        if full {
            self.freeze()?;
        }
        Ok(())
    }

    /// Begins an append.
    pub fn adding(self: &Rc<Self>) -> Adding {
        Adding {
            table: self.clone(),
            rows: Vec::new(),
            packed: None,
            count: 0,
        }
    }

    /// Fails if `row` would have to be before a frozen row.
    fn follows(&self, row: &Row) -> Result<()> {
        match self.order {
            Some(at) => self.not_late(&row[at]),
            None => Ok(()),
        }
    }

    /// `follows()` for a row whose `order` value is `value`.
    fn not_late(&self, value: &Value<'_>) -> Result<()> {
        let version = self.version.borrow();
        let (Some(at), Some(newest)) = (self.order, &version.newest) else {
            return Ok(());
        };
        if self.compare(value, newest)? == Ordering::Less {
            bail!(
                "{}: a row's {} of {} is before {}, of rows held in blocks already",
                self.name,
                self.schema.fields[at].0,
                value.text(),
                newest.text()
            );
        }
        Ok(())
    }

    /// Adds `packed` after the rows there are, and freezes the delta. Adds none if a row of
    /// either would have to be before a frozen one.
    fn append_packed(&self, mut packed: Packed) -> Result<()> {
        packed.blocks.finish()?;
        if let (Some(at), Some((least, greatest))) = (self.order, packed.bounds.take()) {
            // The table may have been appended to since the rows were checked.
            self.not_late(&least)?;
            let delta = self.version.borrow().delta.clone();
            let mut newest = greatest;
            let mut mixed = packed.unsorted;
            for row in delta.iter() {
                mixed |= self.compare(&row[at], &least)? == Ordering::Greater;
                if self.compare(&row[at], &newest)? == Ordering::Greater {
                    newest = row[at].clone();
                }
            }
            let blocks = match mixed {
                true => self.sorted_blocks(at, &delta, &packed.blocks)?,
                false => {
                    self.freeze()?;
                    packed.blocks
                }
            };
            let mut version = self.version.borrow_mut();
            Rc::make_mut(&mut version.frozen).push(Rc::new(blocks));
            version.delta = Rc::default();
            version.newest = Some(newest);
            return Ok(());
        }
        self.freeze()?;
        Rc::make_mut(&mut self.version.borrow_mut().frozen).push(Rc::new(packed.blocks));
        Ok(())
    }

    /// The rows of `delta` and then those of `blocks`, in blocks sorted by the field at `at`,
    /// as `sorted()` sorts them.
    fn sorted_blocks(&self, at: usize, delta: &[Row], blocks: &Blocks) -> Result<Blocks> {
        let made = Rc::new(RefCell::new(Blocks::default()));
        let key = SortKey {
            expr: Expr::Position(at),
            direction: Direction::default(),
        };
        let layout = Layout::named(self.fields());
        let mut sort = Sort::new(vec![key], None, Box::new(Into(made.clone())));
        sort.start(&layout)?;
        delta.iter().try_for_each(|row| sort.push(row))?;
        blocks.replay(&mut sort, &layout)?;
        sort.finish()?;
        drop(sort);
        Ok(made.take())
    }

    /// Moves the delta into blocks; see the glossary.
    pub fn freeze(&self) -> Result<()> {
        let mut version = self.version.borrow_mut();
        if version.delta.is_empty() {
            return Ok(());
        }
        let rows = self.sorted(&version.delta)?;
        let mut blocks = Blocks::default();
        for row in &rows {
            blocks.push(row)?;
        }
        blocks.finish()?;
        if let Some(at) = self.order {
            version.newest = rows.last().map(|row| row[at].clone());
        }
        Rc::make_mut(&mut version.frozen).push(Rc::new(blocks));
        version.delta = Rc::default();
        Ok(())
    }

    /// The names of the fields, in the schema's order.
    pub fn fields(&self) -> Vec<String> {
        self.schema.fields.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Gives the rows of `version` to `stage`, ordered by the `order` field if there is
    /// one, and otherwise as they were appended: the frozen blocks as batches, then the
    /// delta row by row. Calls neither `start()` nor `finish()`.
    pub fn read(&self, version: &Version, stage: &mut dyn Stage) -> Result<()> {
        let layout = Layout::named(self.fields());
        for blocks in version.frozen.iter() {
            if stage.done() {
                return Ok(());
            }
            blocks.replay(stage, &layout)?;
        }
        for row in self.sorted(&version.delta)? {
            if stage.done() {
                break;
            }
            stage.push(&row)?;
        }
        Ok(())
    }

    /// `rows`, sorted by the `order` field if there is one. A sort keeps the order rows
    /// were appended in among those with the same value.
    fn sorted(&self, rows: &[Row]) -> Result<Vec<Row>> {
        let mut rows = rows.to_vec();
        if let Some(at) = self.order {
            let mut failed = None;
            rows.sort_by(|a, b| {
                self.compare(&a[at], &b[at]).unwrap_or_else(|error| {
                    failed.get_or_insert(error);
                    Ordering::Equal
                })
            });
            if let Some(error) = failed {
                return Err(error);
            }
        }
        Ok(rows)
    }

    fn compare(&self, a: &Value<'_>, b: &Value<'_>) -> Result<Ordering> {
        crate::group::compare(&self.name, a, b)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::schema::Type;
    use crate::stage::testing::Gather;

    /// A table of `value` and `n`, ordered by `value` if `ordered`, that moves 8 rows into blocks.
    fn table(ordered: bool, text: bool) -> Rc<Appended> {
        let kind = if text { Kind::Text } else { Kind::Integer };
        let schema = Schema {
            fields: vec![
                ("value".to_string(), Type::new(kind)),
                ("n".to_string(), Type::new(Kind::Integer)),
            ],
            ..Schema::default()
        };
        let table = Appended::new("t", Rc::new(schema), ordered.then_some("value")).unwrap();
        table.full.set(8);
        Rc::new(table)
    }

    fn read(table: &Appended, version: &Version) -> Vec<Vec<Value<'static>>> {
        let gather = Gather::new(true);
        let read = gather.rows.clone();
        let mut stage: Box<dyn Stage> = Box::new(gather);
        stage.start(&Layout::named(table.fields())).unwrap();
        table.read(version, &mut *stage).unwrap();
        stage.finish().unwrap();
        drop(stage);
        read.take()
    }

    proptest! {
        /// Whatever the sizes of the appends and the order of their rows, a table gives every row
        /// of those it took, sorted by its order and then as they came. It refuses an append with
        /// a row before its newest whole, and a version read later is as it was.
        #[test]
        fn appends_of_any_size_are_read_as_if_sorted_at_once(
            ordered: bool,
            text: bool,
            appends in prop::collection::vec((0i64..60, prop::collection::vec(0i64..40, 0..40), 0u8..6), 1..12),
        ) {
            let table = table(ordered, text);
            let value = |value: i64| match text {
                true => Value::Str(value.to_string().into()),
                false => Value::Int(value),
            };
            let order = |a: &Value<'static>, b: &Value<'static>| crate::group::compare("t", a, b).unwrap();
            let mut expected: Vec<Vec<Value<'static>>> = Vec::new();
            let mut n = 0;
            let mut before = None;
            for (from, values, then) in appends {
                let newest = table.version.borrow().newest.clone();
                let given: Vec<Vec<Value<'static>>> = values
                    .iter()
                    .map(|of| {
                        n += 1;
                        vec![value(from + of), Value::Int(n)]
                    })
                    .collect();
                let late = newest.is_some_and(|newest| given.iter().any(|row| order(&row[0], &newest) == Ordering::Less));
                let mut adding = table.adding();
                let added = given.iter().try_for_each(|row| adding.push(row.clone().into()));
                prop_assert_eq!(added.and_then(|()| adding.finish()).is_err(), late);
                if !late {
                    expected.extend(given);
                    if ordered {
                        expected.sort_by(|a, b| order(&a[0], &b[0]));
                    }
                }
                if then == 0 {
                    table.freeze().unwrap();
                }
                prop_assert_eq!(read(&table, &table.version()), expected.clone());
                prop_assert_eq!(table.version().len(), expected.len());
                if then == 1 {
                    before = Some((table.version(), expected.clone()));
                }
            }
            if let Some((version, expected)) = before {
                prop_assert_eq!(read(&table, &version), expected);
            }
        }
    }
}

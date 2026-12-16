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
//!   version  the frozen blocks and the delta as a read began, which appends do not
//!            change
//!
//! NOTE: a column table lives only in a store in memory. Its rows are not logged, and a
//! store on disk refuses one.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;

use anyhow::{bail, Result};

use super::Row;
use crate::blocks::{Blocks, BLOCK};
use crate::record::Layout;
use crate::schema::{Kind, Schema};
use crate::stage::Stage;
use crate::value::Value;

/// A table that rows are appended to; see the module's glossary.
pub struct Appended {
    pub name: String,
    pub schema: Rc<Schema>,
    /// The place of the `order` field among the schema's.
    order: Option<usize>,
    version: RefCell<Version>,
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
    pub(super) fn append(&self, rows: Vec<Row>) -> Result<()> {
        let mut version = self.version.borrow_mut();
        if let (Some(at), Some(newest)) = (self.order, &version.newest) {
            for row in &rows {
                if self.compare(&row[at], newest)? == Ordering::Less {
                    bail!(
                        "{}: a row's {} of {} is before {}, of rows held in blocks already",
                        self.name,
                        self.schema.fields[at].0,
                        row[at].text(),
                        newest.text()
                    );
                }
            }
        }
        Rc::make_mut(&mut version.delta).extend(rows);
        let full = version.delta.len() >= BLOCK;
        drop(version);
        if full {
            self.freeze()?;
        }
        Ok(())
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

//! Stages that depend on the order of rows.

use std::cmp::Ordering;

use anyhow::Result;

use crate::group::compare;
use crate::record::{Kept, Layout, Record, Row};
use crate::stage::{Expr, Reader, Stage};
use crate::value::Value;

/// One column that a `Sort` orders by.
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
}

/// Passes on every row once the input is over, ordered by the key columns: by the first,
/// then among rows that are equal in it by the second, and so on. Rows that are equal in
/// every key keep their input order. A null is after every other value.
///
/// NOTE: this holds every row in memory until the input ends.
pub struct Sort {
    keys: Vec<SortKey>,
    readers: Vec<Reader>,
    /// Whether each key is descending.
    descending: Vec<bool>,
    layout: Layout,
    rows: Vec<(Vec<Value<'static>>, Kept)>,
    next: Box<dyn Stage>,
}

impl Sort {
    pub fn new(keys: Vec<SortKey>, next: Box<dyn Stage>) -> Self {
        Sort {
            keys,
            readers: Vec::new(),
            descending: Vec::new(),
            layout: Layout::unknown(),
            rows: Vec::new(),
            next,
        }
    }
}

impl Stage for Sort {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for key in std::mem::take(&mut self.keys) {
            self.readers.push(Reader::new(key.expr, layout)?.0);
            self.descending.push(key.descending);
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
            values.push(reader.read(row)?.infer().owned());
        }
        self.rows.push((values, row.kept()));
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let mut failure = None;
        let mut rows = std::mem::take(&mut self.rows);
        rows.sort_by(|(a, _), (b, _)| {
            order("sort", a, b, &self.descending).unwrap_or_else(|error| {
                failure.get_or_insert(error);
                Ordering::Equal
            })
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        for (_, row) in &rows {
            self.next.push(row)?;
        }
        self.next.finish()
    }
}

/// Orders two rows by their key values, which must be inferred, for the stage called
/// `user`. `descending` says which keys are ordered from high to low. A null is after
/// every other value in either direction.
pub fn order(user: &str, a: &[Value<'_>], b: &[Value<'_>], descending: &[bool]) -> Result<Ordering> {
    for ((a, b), descending) in a.iter().zip(b).zip(descending) {
        let order = match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => return Ok(Ordering::Greater),
            (_, Value::Null) => return Ok(Ordering::Less),
            _ => compare(user, a, b)?,
        };
        match (order, descending) {
            (Ordering::Equal, _) => {}
            (order, true) => return Ok(order.reverse()),
            (order, false) => return Ok(order),
        }
    }
    Ok(Ordering::Equal)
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
}

//! The turns of a store's partitions, by which several Luas write it at once.
//!
//! Glossary:
//!   portion  partition N of every divided table of the store, which share one turn. The rows of
//!            one customer are in one portion, whichever tables they are in
//!   whole    to have the store's turn, with that of every portion; see `Store::turn()`
//!
//! A transaction starts with no turn. It takes that of a portion as it first reads or writes a
//! row of it, and keeps it until it ends. So transactions have the effect they would have if
//! they ran one after another. Anything but the rows of a divided table needs the whole: other
//! tables, declarations, checkpoints, prepared transactions, the handlers of readers.
//!
//! NOTE: a transaction that asks for the whole while it has portions may be in a deadlock, as may
//! two that take the same portions in different orders. What takes several takes them in order.

use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};

use super::shared::{Having, Portion};
use super::{checkpoint, codec, turn, Row, Store, Table, Undo};
use crate::value::Value;

impl Table {
    /// The partition that holds `row`.
    fn part_of_row(&self, row: &Row) -> Result<usize> {
        let name = &self.schema.key[self.divider];
        let place = self.schema.fields.iter().position(|(field, _)| field == name);
        let mut bytes = Vec::new();
        codec::key(&mut bytes, &row[place.expect("a schema's key names its fields")])?;
        Ok(self.part_for(&bytes))
    }
}

impl Store {
    /// Makes the turns of `count` portions, as this Lua declares a divided table.
    pub(super) fn divide_turn(&self, count: usize) {
        if !self.options.shared || !self.sharing.portions.borrow().is_empty() {
            return;
        }
        let store = self.sharing.called();
        let turns = (0..count).map(|at| turn::Turn::new(format!("partition {at} of {store}")));
        self.sharing.portions.set(Arc::new(turns.collect()));
    }

    /// Whether this Lua may commit with the turns of portions alone.
    fn may_divide(&self) -> bool {
        self.options.shared
            && !self.sharing.portions.borrow().is_empty()
            && !self.is_mirror()
            && !matches!(*self.running.borrow(), Some((_, Some(_))))
    }

    /// Whether this Lua has started a transaction or a write, and not the whole.
    pub(super) fn in_portions(&self) -> bool {
        self.options.shared && self.turns.get() > 0 && !self.holding.borrow().whole
    }

    /// Whether the rows of `table` can be had by portions.
    fn is_divided(&self, table: &Table) -> bool {
        table.schema.partition.is_some()
            && self.may_divide()
            && !self.holding.borrow().whole
            && !self.is_bare(table)
            && self.others(table).is_empty()
    }

    /// The turn of a transaction, which takes portions as it goes.
    pub(super) fn turn_as_it_goes(&self) -> Result<Having<'_>> {
        match self.may_divide() {
            true => Ok(self.holds_on()),
            false => self.turn(),
        }
    }

    /// The turn to write rows of `table`, of which those of `keys` are known.
    pub fn turn_on(&self, table: &Table, keys: &[Vec<u8>]) -> Result<Having<'_>> {
        if !self.is_divided(table) {
            return self.turn();
        }
        self.turn_at(keys.iter().map(|key| table.part_of(key)))
    }

    /// The turn to write `rows` into `table`.
    pub fn turn_for(&self, table: &Table, rows: &[Row]) -> Result<Having<'_>> {
        if !self.is_divided(table) {
            return self.turn();
        }
        self.turn_at(rows.iter().map(|row| table.part_of_row(row)))
    }

    fn turn_at(&self, places: impl Iterator<Item = Result<usize>>) -> Result<Having<'_>> {
        let mut places = places.collect::<Result<Vec<_>>>()?;
        places.sort_unstable();
        places.dedup();
        let having = self.holds_on();
        self.touch(places)?;
        Ok(having)
    }

    /// Takes the turns of the portions `places`, which are in order, but for those that this
    /// Lua has.
    fn touch(&self, places: impl IntoIterator<Item = usize>) -> Result<()> {
        let places: Vec<usize> = {
            let holding = self.holding.borrow();
            places.into_iter().filter(|at| !holding.portions.contains(at)).collect()
        };
        if places.is_empty() {
            return Ok(());
        }
        let portions = self.sharing.portions.borrow().clone();
        let had = self.take_turns(&places.iter().map(|at| &portions[*at]).collect::<Vec<_>>())?;
        self.holding.borrow_mut().portions.extend(&places);
        // Tables are declared with the whole alone, so while this Lua has a portion, nothing
        // changes but the rows of others.
        match had {
            0 => self.pull(),
            _ => places.into_iter().for_each(|at| self.pull_portion(at)),
        }
        Ok(())
    }

    /// Takes the turns of the rows that have any of `values` in the field that divides their
    /// table, for the transaction that runs, which can then be in no deadlock over those.
    pub fn touch_values(&self, values: &[Value<'_>]) -> Result<()> {
        let mut places = Vec::new();
        let tables = self.declared();
        let mut divided = tables
            .iter()
            .filter(|table| table.schema.partition.is_some())
            .peekable();
        ensure!(divided.peek().is_some(), "the store has no table with partitions");
        for table in divided {
            let name = &table.schema.key[table.divider];
            let field = table.schema.fields.iter().find(|(field, _)| field == name);
            let (_, kind) = field.expect("a schema's key names its fields");
            for value in values {
                let value = kind.converted(value.borrowed());
                let value = value.map_err(|error| anyhow!("{}: {name}: {error}", table.name))?;
                let mut bytes = Vec::new();
                codec::key(&mut bytes, &value)?;
                places.push(table.part_for(&bytes));
            }
        }
        places.sort_unstable();
        places.dedup();
        match self.in_portions() {
            true => self.touch(places),
            false => Ok(()),
        }
    }

    /// Has `table` hold the last commit before its rows are read, those of partition `only` or
    /// all. Within a transaction it takes the turns that the read needs.
    pub fn reads(&self, table: &Table, only: Option<usize>) -> Result<()> {
        if !self.in_portions() {
            self.refresh();
            return Ok(());
        }
        if !self.is_divided(table) {
            // It is kept until the transaction ends.
            return self.turn().map(drop);
        }
        match only {
            Some(at) => self.touch([at]),
            None => self.touch(0..table.parts.len()),
        }
    }

    /// `reads()` of the row with `key`.
    pub(super) fn reads_row(&self, table: &Table, key: &[u8]) -> Result<()> {
        let only = match self.in_portions() {
            true => Some(table.part_of(key)?),
            false => None,
        };
        self.reads(table, only)
    }

    /// The pages of each partition that the changes `undo` can undo are in.
    pub(super) fn changed_portions(&self, undo: &[Undo]) -> Result<Vec<Portion>> {
        let mut changed: Vec<(&Arc<Table>, usize)> = Vec::new();
        for undone in undo {
            let Undo::Row(table, key, _) = undone else {
                unreachable!("only writes of rows are made with the turns of portions");
            };
            let at = table.part_of(key)?;
            if !changed
                .iter()
                .any(|(known, place)| *place == at && known.id == table.id)
            {
                changed.push((table, at));
            }
        }
        let portions = changed.into_iter().map(|(table, at)| Portion {
            table: table.clone(),
            at,
            held: Arc::new(table.parts[at].held()),
        });
        Ok(portions.collect())
    }

    /// Does what a commit made with the turns of portions alone left to be done with the whole;
    /// see `keep_up()`.
    pub(super) fn catch_up(&self) {
        let Some(measured) = self.late.replace(None) else {
            return;
        };
        // This Lua may have the turn of another store, for which one that has this waits. A
        // later commit then tries again.
        let Ok(_turn) = self.turn() else {
            return;
        };
        if let (Err(error), Some(files)) = (self.keep_up(measured), &self.files) {
            checkpoint::warn(files, &error);
        }
    }
}

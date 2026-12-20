//! The turns of a store's partitions and tables, by which several Luas write it at once.
//!
//! Glossary:
//!   portion  partition N of every divided table of the store, which share one turn. The rows of
//!            one customer are in one portion, whichever tables they are in
//!   shared   a table that is not divided, in a store that has divided ones. It has a turn of its
//!            own, which those that read it have together
//!   whole    to have the store's turn alone, and so all of it; see `Store::turn()`. One that has
//!            the turn of a portion or a table has the store's together with others like it
//!
//! A transaction starts with no turn. It takes that of a portion as it first reads or writes a
//! row of it, and keeps it until it ends. It does the same with the turn of a shared table, which
//! it has together with others until it writes it. So transactions have the effect they would
//! have if they ran one after another. The rest needs the whole: declarations, checkpoints,
//! column tables, tables with versions, prepared transactions, the handlers of readers.
//!
//! NOTE: a portion is had alone even to read it. Most transactions that read a row go on to write
//! it, and two that had it together would then be in a deadlock.
//!
//! NOTE: a transaction that asks for the whole while it has another turn may be in a deadlock, as
//! may two that take the same turns in different orders. What takes several takes the portions in
//! order, and then the tables by name.

use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};

use super::shared::{Having, Holding, Portion};
use super::turn::{held, Deadlock, Mode, Turn};
use super::{checkpoint, codec, Row, Store, Table, Undo};
use crate::value::Value;

/// What has a turn of its own.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    Portion(usize),
    /// A shared table.
    Table(String, Mode),
}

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
    /// Makes the turns of `count` portions that the store lacks, as this Lua declares a table
    /// divided into as many.
    ///
    /// NOTE: the caller has the whole, so no Lua has a turn of the portions there were.
    pub(super) fn divide_turn(&self, count: usize) {
        let had = self.sharing.portions.borrow().clone();
        if !self.options.shared || had.len() >= count {
            return;
        }
        let store = self.sharing.turn.name();
        let more = (had.len()..count).map(|at| Turn::new(format!("partition {at} of {store}")));
        self.sharing
            .portions
            .set(Arc::new(had.iter().cloned().chain(more).collect()));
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

    /// Whether the rows of `table` can be had without the whole.
    fn is_apart(&self, table: &Table) -> bool {
        self.may_divide() && !self.holding.borrow().whole && !self.is_bare(table) && self.others(table).is_empty()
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
        self.turn_at(table, keys.iter().map(|key| table.part_of(key)))
    }

    /// The turn to write `rows` into `table`.
    pub fn turn_for(&self, table: &Table, rows: &[Row]) -> Result<Having<'_>> {
        self.turn_at(table, rows.iter().map(|row| table.part_of_row(row)))
    }

    fn turn_at(&self, table: &Table, parts: impl Iterator<Item = Result<usize>>) -> Result<Having<'_>> {
        if !self.is_apart(table) {
            return self.turn();
        }
        let places = match table.schema.partition {
            Some(_) => parts.map(|at| at.map(Place::Portion)).collect::<Result<_>>()?,
            None => vec![Place::Table(table.name.clone(), Mode::Alone)],
        };
        let having = self.holds_on();
        self.touch(places)?;
        Ok(having)
    }

    /// Takes the turns of `places` that this Lua lacks.
    fn touch(&self, mut places: Vec<Place>) -> Result<()> {
        let kept = self.holding.borrow().clone();
        places.retain(|place| match place {
            Place::Portion(at) => !kept.portions.contains(at),
            Place::Table(name, mode) => !kept
                .tables
                .iter()
                .any(|(known, had)| known == name && (had == mode || *had == Mode::Alone)),
        });
        if places.is_empty() {
            return Ok(());
        }
        places.sort_by(|a, b| match (a, b) {
            (Place::Portion(a), Place::Portion(b)) => a.cmp(b),
            (Place::Table(a, _), Place::Table(b, _)) => a.cmp(b),
            (Place::Portion(_), _) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        });
        places.dedup();
        let turns: Vec<(Arc<Turn>, Mode)> = places.iter().map(|place| self.turn_of(place)).collect();
        let first = kept.taken.is_empty();
        self.take_turns(&turns, first)?;
        let mut wanted = Holding::default();
        for place in places {
            match place {
                Place::Portion(at) => wanted.portions.push(at),
                // One whose turn is raised is as it was.
                Place::Table(name, _) if kept.tables.iter().any(|(known, _)| *known == name) => {
                    let mut holding = self.holding.borrow_mut();
                    let table = holding.tables.iter_mut().find(|(known, _)| *known == name);
                    table.expect("it was there").1 = Mode::Alone;
                }
                Place::Table(name, mode) => wanted.tables.push((name, mode)),
            }
        }
        // Tables are declared with the whole, so while this Lua has any turn, nothing changes but
        // the rows of others.
        match first {
            true => self.pull(),
            false => self.pull_some(&wanted),
        }
        let mut holding = self.holding.borrow_mut();
        holding.portions.append(&mut wanted.portions);
        holding.tables.append(&mut wanted.tables);
        Ok(())
    }

    fn turn_of(&self, place: &Place) -> (Arc<Turn>, Mode) {
        match place {
            Place::Portion(at) => (self.sharing.portions.borrow()[*at].clone(), Mode::Alone),
            Place::Table(name, mode) => {
                let known = self.sharing.tables.borrow().get(name).cloned();
                let turn = known.unwrap_or_else(|| {
                    let mut tables = self.sharing.tables.borrow_mut();
                    let made = || Turn::new(format!("{name} of {}", self.sharing.turn.name()));
                    tables.entry(name.clone()).or_insert_with(made).clone()
                });
                (turn, *mode)
            }
        }
    }

    /// Takes `turns`, all or none, and the store's together with others if this is the `first`
    /// that this Lua takes.
    ///
    /// The first are taken before anything is read. So if they would be in a deadlock, it passes on
    /// those it has and begins again, with the turn that it has to wait for.
    fn take_turns(&self, turns: &[(Arc<Turn>, Mode)], first: bool) -> Result<()> {
        let store = (self.sharing.turn.clone(), Mode::Together);
        let mut waited = None;
        loop {
            let mut order: Vec<&(Arc<Turn>, Mode)> = turns.iter().collect();
            if let Some(at) = waited {
                let next = order.remove(at);
                order.insert(0, next);
            }
            if first {
                order.insert(0, &store);
            }
            let had: Vec<Arc<Turn>> = self.holding.borrow().taken.clone();
            let is_new = |turn: &Arc<Turn>| !had.iter().any(|had| Arc::ptr_eq(had, turn));
            let mut taken: Vec<Arc<Turn>> = Vec::new();
            let failed = order.into_iter().find_map(|(turn, mode)| match turn.take(*mode) {
                Ok(()) if is_new(turn) => {
                    taken.push(turn.clone());
                    None
                }
                Ok(()) => None,
                Err(error) => Some((turn, error)),
            });
            let Some((turn, error)) = failed else {
                self.holding.borrow_mut().taken.append(&mut taken);
                return Ok(());
            };
            taken.iter().for_each(|turn| turn.pass());
            // A thread that has no turn is in no cycle.
            if !first || held() > 0 || !error.is::<Deadlock>() {
                return Err(error);
            }
            waited = turns.iter().position(|(known, _)| Arc::ptr_eq(known, turn));
        }
    }

    /// Takes the turns of the rows that have any of `values` in the field that divides their
    /// table, and those to write `tables`, for the transaction that runs. It can then be in no
    /// deadlock over those.
    pub fn touch_first(&self, values: &[Value<'_>], tables: &[Arc<Table>]) -> Result<()> {
        let mut places = Vec::new();
        let declared = self.declared();
        let divided: Vec<_> = declared
            .iter()
            .filter(|table| table.schema.partition.is_some())
            .collect();
        ensure!(
            values.is_empty() || !divided.is_empty(),
            "the store has no table with partitions"
        );
        for table in divided {
            let name = &table.schema.key[table.divider];
            let field = table.schema.fields.iter().find(|(field, _)| field == name);
            let (_, kind) = field.expect("a schema's key names its fields");
            for value in values {
                let value = kind.converted(value.borrowed());
                let value = value.map_err(|error| anyhow!("{}: {name}: {error}", table.name))?;
                let mut bytes = Vec::new();
                codec::key(&mut bytes, &value)?;
                places.push(Place::Portion(table.part_for(&bytes)));
            }
        }
        for table in tables {
            match table.schema.partition {
                _ if !self.in_portions() => {}
                _ if !self.is_apart(table) => return self.turn().map(drop),
                Some(_) => places.extend((0..table.parts.len()).map(Place::Portion)),
                None => places.push(Place::Table(table.name.clone(), Mode::Alone)),
            }
        }
        match self.in_portions() {
            true => self.touch(places),
            false => Ok(()),
        }
    }

    /// Has `table` hold the last commit before its rows are read, those of partition `only` or
    /// all. Within a transaction it takes the turns that the read needs, which are kept until the
    /// transaction ends.
    pub fn reads(&self, table: &Table, only: Option<usize>) -> Result<()> {
        if !self.in_portions() {
            self.refresh();
            return Ok(());
        }
        if !self.is_apart(table) {
            return self.turn().map(drop);
        }
        self.touch(match (&table.schema.partition, only) {
            (None, _) => vec![Place::Table(table.name.clone(), Mode::Together)],
            (Some(_), Some(at)) => vec![Place::Portion(at)],
            (Some(_), None) => (0..table.parts.len()).map(Place::Portion).collect(),
        })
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

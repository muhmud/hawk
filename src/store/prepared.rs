//! Transactions that a store has prepared: done, logged, and not yet to be seen, until a
//! later `commit_prepared()` or `rollback_prepared()`. With them a store takes part in one
//! transaction with other stores and databases; see `script::transactions`.
//!
//! Glossary:
//!   prepared  a transaction that has run and will be committed or rolled back by its id,
//!             e.g. `"shop:42"`, at any later time and after any restart
//!   held      what no other write may touch while a transaction is prepared: the rows it
//!             writes, and the values that its rows take in a unique index. So it can always
//!             be committed
//!
//! NOTE: what a prepared transaction only read is not held.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{bail, ensure, Result};

use super::locked::Locked;
use super::log::{Before, Op};
use super::{net, undo, Put, Row, Store, Table, Transaction, Undo};
use crate::value::Value;

/// The store's prepared transactions, by their ids.
pub(super) type Held = Arc<Locked<BTreeMap<String, Arc<Prepared>>>>;

/// See the glossary.
#[derive(Clone)]
pub struct Prepared {
    pub id: String,
    /// The time it was prepared, as `log::Record::at` is.
    pub at: i64,
    /// The tag that its commit will have.
    pub tag: Option<String>,
    /// The rows it puts and deletes, as `Op::Put` and `Op::Delete`.
    pub ops: Vec<Op>,
    /// What it holds of each table, by the table's id, once a write has asked.
    holds: Locked<HashMap<u64, Arc<Holds>>>,
}

/// What a prepared transaction holds of one table; see `held` in the glossary.
#[derive(Default)]
struct Holds {
    keys: HashSet<Vec<u8>>,
    /// The values its rows take in each unique index, by the index's place.
    taken: HashSet<(usize, Vec<u8>)>,
}

impl Prepared {
    pub fn new(id: String, at: i64, tag: Option<String>, ops: Vec<Op>) -> Prepared {
        Prepared {
            id,
            at,
            tag,
            ops,
            holds: Locked::default(),
        }
    }

    /// The ids of the tables it writes.
    fn tables(&self) -> BTreeSet<u64> {
        let ids = self.ops.iter().map(|op| match op {
            Op::Put { id, .. } | Op::Delete { id, .. } => *id,
            _ => unreachable!("only rows are prepared"),
        });
        ids.collect()
    }

    fn holds(&self, table: &Table) -> Result<Arc<Holds>> {
        if let Some(holds) = self.holds.borrow().get(&table.id) {
            return Ok(holds.clone());
        }
        let mut holds = Holds::default();
        for op in &self.ops {
            let Some((key, row)) = table.changed_by(op)? else {
                continue;
            };
            if let Some(row) = row {
                holds.taken.extend(table.takes(&row)?);
            }
            holds.keys.insert(key);
        }
        let holds = Arc::new(holds);
        self.holds.borrow_mut().insert(table.id, holds.clone());
        Ok(holds)
    }
}

impl Table {
    /// The key and the row that `op`, as the log holds it, puts in this table, or the key
    /// that it deletes from it. None if it is of another table.
    pub(super) fn changed_by(&self, op: &Op) -> Result<Option<(Vec<u8>, Option<Row>)>> {
        match op {
            Op::Put { id, values, .. } if *id == self.id => {
                ensure!(
                    values.len() == self.schema.fields.len(),
                    "a row of {} has {} values",
                    self.name,
                    values.len()
                );
                Ok(Some((self.key(values)?, Some(values.clone().into()))))
            }
            Op::Delete { id, key, .. } if *id == self.id => {
                let names = &self.schema.key;
                let key = self.key_of(|at| {
                    let place = names.iter().position(|key| *key == self.schema.fields[at].0);
                    place
                        .and_then(|place| key.get(place))
                        .map_or(Value::Null, Value::borrowed)
                })?;
                Ok(Some((key, None)))
            }
            _ => Ok(None),
        }
    }

    /// The values that `row` takes in each unique index, with the index's place.
    fn takes(&self, row: &Row) -> Result<Vec<(usize, Vec<u8>)>> {
        let values: Vec<Value<'_>> = row.iter().map(Value::borrowed).collect();
        let mut taken = Vec::new();
        for (at, indexed) in self.indexes.iter().enumerate() {
            if indexed.index.unique {
                taken.extend(self.index_key(indexed, &values)?.map(|key| (at, key)));
            }
        }
        Ok(taken)
    }
}

impl Store {
    /// Runs `body` as a transaction and prepares it as `id`. Its writes are not seen until
    /// `commit_prepared()`. The tables keep their rows if anything fails.
    pub fn prepare<T>(&self, id: &str, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let _turn = self.turn()?;
        ensure!(!id.is_empty(), "a prepared transaction needs an id");
        ensure!(
            self.transaction.borrow().is_none(),
            "a transaction is prepared by itself, and not within another"
        );
        ensure!(
            !self.prepared.borrow().contains_key(id),
            "a transaction is already prepared as \"{id}\""
        );
        self.stands()?;
        *self.transaction.borrow_mut() = Some(Transaction::default());
        let result = body();
        let transaction = self.transaction.borrow_mut().take();
        let mut transaction = transaction.expect("the transaction is running");
        let result = result.and_then(|value| {
            let ops = net(std::mem::take(&mut transaction.ops), &transaction.undo, false)?;
            Ok((value, self.preparable(ops, &transaction.undo)?))
        });
        undo(transaction.undo);
        let (value, ops) = result?;
        let prepared = Prepared::new(id.to_string(), super::now(), transaction.tag, ops);
        self.transaction(|| {
            self.keep(id, Some(Arc::new(prepared.clone())), Op::Prepare(Box::new(prepared)));
            Ok(())
        })?;
        Ok(value)
    }

    /// `ops` as the log holds them, if they can be prepared.
    fn preparable(&self, ops: Vec<Op>, undo: &[Undo]) -> Result<Vec<Op>> {
        ensure!(
            !undo.iter().any(|undone| matches!(undone, Undo::Columns(..))),
            "an append to a column table cannot be prepared"
        );
        let versioned = |name: &str| {
            self.families.borrow().get(name).is_some_and(|(family, _)| {
                self.versions
                    .borrow()
                    .get(family)
                    .is_some_and(|versions| versions.len() > 1)
            })
        };
        ops.into_iter()
            .map(|op| {
                let (table, op) = match op {
                    Op::Row { table, row, .. } => {
                        let values = row.to_vec();
                        let (id, before) = (table.id, Before::Unlogged);
                        (table.name.clone(), Op::Put { id, values, before })
                    }
                    Op::Delete { id, key, .. } => {
                        let name = self.of_id(id).map_or(String::new(), |table| table.name.clone());
                        let before = Before::Unlogged;
                        (name, Op::Delete { id, key, before })
                    }
                    _ => bail!("only writes of rows can be prepared"),
                };
                ensure!(
                    !versioned(&table),
                    "{table}: a write to a table with versions cannot be prepared"
                );
                Ok(op)
            })
            .collect()
    }

    /// Has the transaction running put `to` in the place of the transaction prepared as
    /// `id`, and log `op`.
    fn keep(&self, id: &str, to: Option<Arc<Prepared>>, op: Op) {
        let mut held = self.prepared.borrow_mut();
        let was = match to {
            Some(prepared) => held.insert(id.to_string(), prepared),
            None => held.remove(id),
        };
        drop(held);
        let mut transaction = self.transaction.borrow_mut();
        let transaction = transaction.as_mut().expect("a transaction is running");
        transaction.ops.push(op);
        transaction
            .undo
            .push(Undo::Prepared(self.prepared.clone(), id.to_string(), was));
    }

    /// Commits the transaction prepared as `id`, and gives whether there was one, so that it
    /// can be asked again when the answer was lost. Within a transaction it is a part of it.
    pub fn commit_prepared(&self, id: &str) -> Result<bool> {
        let _turn = self.turn()?;
        let Some(prepared) = self.prepared.borrow().get(id).cloned() else {
            return Ok(false);
        };
        self.transaction(|| {
            if let Some(tag) = &prepared.tag {
                self.tag(tag)?;
            }
            self.keep(id, None, Op::Ended { id: id.to_string() });
            for op in &prepared.ops {
                let (Op::Put { id: table, .. } | Op::Delete { id: table, .. }) = op else {
                    unreachable!("only rows are prepared");
                };
                let Some(table) = self.of_id(*table) else {
                    bail!(
                        "the program has not declared {}, which the transaction writes",
                        self.called(*table)
                    );
                };
                let (key, row) = table.changed_by(op)?.expect("the change is of the table");
                match row {
                    Some(row) => self.put_in(&table, row, Put::Replay)?,
                    None => self.delete_in(&table, key).map(|_| ())?,
                }
            }
            Ok(true)
        })
    }

    /// Drops the transaction prepared as `id`, and gives whether there was one.
    pub fn rollback_prepared(&self, id: &str) -> Result<bool> {
        let _turn = self.turn()?;
        if !self.prepared.borrow().contains_key(id) {
            return Ok(false);
        }
        self.transaction(|| {
            self.keep(id, None, Op::Ended { id: id.to_string() });
            Ok(true)
        })
    }

    /// The transactions that are prepared, in the order of their ids.
    pub fn prepared(&self) -> Vec<Arc<Prepared>> {
        self.prepared.borrow().values().cloned().collect()
    }

    /// Fails if `ops`, about to be committed, touch what a prepared transaction holds.
    pub(super) fn held(&self, ops: &[Op]) -> Result<()> {
        let prepared = self.prepared.borrow();
        if prepared.is_empty() {
            return Ok(());
        }
        let touched = |table: &Table, key: &[u8], row: Option<&Row>, but: &str| -> Result<()> {
            let taken = row.map(|row| table.takes(row)).transpose()?.unwrap_or_default();
            for held in prepared.values().filter(|held| held.id != but) {
                let holds = held.holds(table)?;
                ensure!(
                    !holds.keys.contains(key),
                    "{}: the row is held by the transaction prepared as \"{}\" until that is committed or rolled back",
                    table.name,
                    held.id
                );
                ensure!(
                    taken.iter().all(|taken| !holds.taken.contains(taken)),
                    "{}: the transaction prepared as \"{}\" has a row with the same values",
                    table.name,
                    held.id
                );
            }
            Ok(())
        };
        for op in ops {
            match op {
                Op::Row { table, row, .. } => touched(table, &table.key(row)?, Some(row), "")?,
                Op::Put { id, .. } | Op::Delete { id, .. } => {
                    if let Some(table) = self.of_id(*id) {
                        if let Some((key, row)) = table.changed_by(op)? {
                            touched(&table, &key, row.as_ref(), "")?;
                        }
                    }
                }
                Op::Prepare(prepared) => {
                    for op in &prepared.ops {
                        for id in prepared.tables() {
                            let table = self.of_id(id).expect("a table that was written is declared");
                            if let Some((key, row)) = table.changed_by(op)? {
                                touched(&table, &key, row.as_ref(), &prepared.id)?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Fails if a prepared transaction writes the table `id`, which is about to change its
    /// schema, as the rows prepared fit the one it has.
    pub(super) fn unheld(&self, id: u64) -> Result<()> {
        let prepared = self.prepared.borrow();
        if let Some(held) = prepared.values().find(|held| held.tables().contains(&id)) {
            bail!(
                "{}: the table cannot change until the transaction prepared as \"{}\" is committed or rolled back",
                self.called(id),
                held.id
            );
        }
        Ok(())
    }

    fn called(&self, id: u64) -> String {
        let catalog = self.catalog.borrow();
        let named = catalog.iter().find(|(_, known)| known.id == id);
        named.map_or_else(|| format!("table {id}"), |(name, _)| name.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::super::crash::{generator, runs};
    use super::super::disk::{Disk, Sim};
    use super::super::{Durability, Options};
    use super::*;
    use crate::schema::{Index, Kind, Schema, Type};

    fn open(sim: &Arc<Sim>) -> (Store, Arc<Table>) {
        let disk: Arc<dyn Disk> = Arc::new(sim.clone());
        let store = Store::open_on(disk, Some(Path::new("/store")), Options::new(Durability::Commit)).unwrap();
        let schema = Schema {
            fields: vec![
                ("id".to_string(), Type::new(Kind::Integer)),
                ("v".to_string(), Type::new(Kind::Integer)),
            ],
            key: vec!["id".to_string()],
            indexes: vec![Index {
                fields: vec!["v".to_string()],
                unique: true,
                filter: None,
            }],
            ..Schema::default()
        };
        let table = store.table("t", Arc::new(schema)).unwrap();
        (store, table)
    }

    fn row(id: i64, v: i64) -> Row {
        vec![Value::Int(id), Value::Int(v)].into()
    }

    fn rows(table: &Table) -> BTreeMap<i64, i64> {
        let mut rows = BTreeMap::new();
        table.check_indexes().unwrap();
        table
            .scan(|_, row| {
                let [Value::Int(id), Value::Int(v)] = row else {
                    panic!("a row of two numbers");
                };
                rows.insert(*id, *v);
                Ok(true)
            })
            .unwrap();
        rows
    }

    #[test]
    fn a_prepared_transaction_holds_its_rows_and_is_seen_once_it_is_committed() {
        let sim = Sim::new();
        let (store, t) = open(&sim);
        store.put(&t, row(1, 10), Put::Insert).unwrap();
        store.put(&t, row(2, 20), Put::Insert).unwrap();
        store
            .prepare("a", || {
                store.put(&t, row(1, 11), Put::Update)?;
                store.put(&t, row(3, 30), Put::Insert)?;
                store.delete(&t, t.key(&row(2, 0))?).map(|_| ())
            })
            .unwrap();
        assert_eq!(rows(&t), BTreeMap::from([(1, 10), (2, 20)]));
        let refused = |id, v| format!("{:#}", store.put(&t, row(id, v), Put::Upsert).unwrap_err());
        assert!(refused(1, 12).contains("held by the transaction prepared as \"a\""));
        assert!(refused(2, 21).contains("held by"));
        assert!(refused(3, 31).contains("held by"));
        assert!(refused(4, 30).contains("has a row with the same values"));
        assert!(store.delete(&t, t.key(&row(1, 0)).unwrap()).is_err());
        assert!(store.prepare("b", || store.put(&t, row(3, 33), Put::Insert)).is_err());
        assert!(store.prepare("a", || Ok(())).is_err());
        store.put(&t, row(4, 40), Put::Insert).unwrap();
        assert_eq!(rows(&t), BTreeMap::from([(1, 10), (2, 20), (4, 40)]));
        assert!(store.commit_prepared("a").unwrap());
        assert!(!store.commit_prepared("a").unwrap());
        assert_eq!(rows(&t), BTreeMap::from([(1, 11), (3, 30), (4, 40)]));
        store.prepare("c", || store.put(&t, row(1, 12), Put::Update)).unwrap();
        assert!(store.rollback_prepared("c").unwrap());
        store.put(&t, row(1, 13), Put::Update).unwrap();
        assert_eq!(rows(&t)[&1], 13);
    }

    /// Transactions prepared, ended, checkpointed and crashed at random leave what a map
    /// that does the same holds.
    #[test]
    fn prepared_transactions_outlive_crashes() {
        for seed in runs(150) {
            let mut random = generator(seed);
            let mut sim = Sim::new();
            let (mut store, mut t) = open(&sim);
            let mut held: BTreeMap<String, BTreeMap<i64, Option<i64>>> = BTreeMap::new();
            let mut expected = BTreeMap::new();
            for step in 0..60 {
                let context = format!("seed {seed}, step {step}");
                let write = |t: &Arc<Table>, id: i64, v: Option<i64>| match v {
                    Some(v) => store.put(t, row(id, v), Put::Upsert),
                    None => store.delete(t, t.key(&row(id, 0))?).map(|_| ()),
                };
                let mut change = || {
                    let id = random(12) as i64;
                    // Each value belongs to one id, so that the unique index refuses none.
                    (id, (random(4) > 0).then(|| id + 100 * (1 + random(50) as i64)))
                };
                let (one, two) = (change(), change());
                let free = |held: &BTreeMap<String, BTreeMap<i64, Option<i64>>>, id: i64| {
                    !held.values().any(|writes| writes.contains_key(&id))
                };
                match random(9) {
                    0..=2 => {
                        let done = write(&t, one.0, one.1);
                        // A delete of a row that is not there changes nothing.
                        let nothing = one.1.is_none() && !expected.contains_key(&one.0);
                        assert_eq!(done.is_ok(), free(&held, one.0) || nothing, "{context}");
                        if done.is_ok() {
                            apply(&mut expected, one);
                        }
                    }
                    3..=4 => {
                        let id = format!("tx{step}");
                        let done = store.prepare(&id, || {
                            write(&t, one.0, one.1)?;
                            write(&t, two.0, two.1)
                        });
                        let mut after = expected.clone();
                        apply(&mut after, one);
                        apply(&mut after, two);
                        let writes: BTreeMap<_, _> = [one.0, two.0]
                            .into_iter()
                            .filter(|id| after.contains_key(id) || expected.contains_key(id))
                            .map(|id| (id, after.get(&id).copied()))
                            .collect();
                        let allowed = writes.keys().all(|id| free(&held, *id));
                        assert_eq!(done.is_ok(), allowed, "{context}: {done:?}");
                        if allowed {
                            held.insert(id, writes);
                        }
                    }
                    5..=6 if !held.is_empty() => {
                        let at = random(held.len() as u64) as usize;
                        let id = held.keys().nth(at).unwrap().clone();
                        let writes = held.remove(&id).unwrap();
                        if random(3) > 0 {
                            assert!(store.commit_prepared(&id).unwrap(), "{context}");
                            writes.into_iter().for_each(|write| apply(&mut expected, write));
                        } else {
                            assert!(store.rollback_prepared(&id).unwrap(), "{context}");
                        }
                    }
                    7 => store.checkpoint().unwrap(),
                    _ => {
                        sim = sim.crashed(&mut random);
                        (store, t) = open(&sim);
                    }
                }
                assert_eq!(rows(&t), expected, "{context}");
                let names: Vec<String> = store.prepared().iter().map(|held| held.id.clone()).collect();
                assert_eq!(names, held.keys().cloned().collect::<Vec<_>>(), "{context}");
            }
        }
    }

    fn apply(rows: &mut BTreeMap<i64, i64>, (id, v): (i64, Option<i64>)) {
        match v {
            Some(v) => rows.insert(id, v),
            None => rows.remove(&id),
        };
    }
}

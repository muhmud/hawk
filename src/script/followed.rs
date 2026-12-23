//! Followers that write another store: `reader:follow(fn, { into = olap, tables = {...} })`.
//! `fn` is given each transaction inside a transaction of `into`, which commits the
//! reader's position with what `fn` wrote. So a crash between the commit of the source
//! and that of `into` neither loses a transaction nor gives one twice.
//!
//! Glossary:
//!   into      the store a follower writes, e.g. `olap`
//!   source    the store followed, by its id; see `store` in `store::log`
//!   position  the LSN of the last transaction of the source that a follower applied, a
//!             row of `FOLLOWED` in `into` by the reader's name, with the source's id
//!             and the time of that transaction's commit
//!   base      the first transaction a follower with no position is given when it names
//!             `tables`: their rows as inserts, as of one LSN; see `Store::base_record()`

use std::sync::Arc;

use anyhow::{bail, Result};
use mlua::Value;

use super::store::LuaStore;
use crate::scalar;
use crate::schema::{Kind, Schema, Type};
use crate::store::{self, crash_point, Put, Store};
use crate::value::Value as Field;

/// The table of positions in `into`. Readers of its log are not shown it; see
/// `store::hidden()`.
pub(super) const FOLLOWED: &str = ":followed";

/// The `into` and `tables` options of a `follow()`.
#[derive(Default)]
pub(super) struct Target {
    pub(super) store: Option<Arc<Store>>,
    pub(super) tables: Vec<String>,
}

impl Target {
    /// Takes the option `name` if it is `into` or `tables`, and gives whether it did.
    pub(super) fn take(&mut self, name: &str, value: &Value) -> mlua::Result<bool> {
        let failed = |error: &str| Err(mlua::Error::runtime(format!("follow: {error}")));
        match (name, value) {
            ("into", Value::UserData(data)) if data.is::<LuaStore>() => {
                let store = data.borrow::<LuaStore>()?.store.clone();
                if store.is_mirror() {
                    return failed("into is a mirror, which takes no writes but its primary's");
                }
                self.store = Some(store);
            }
            ("into", _) => return failed("into is a store, e.g. store(\"olap\")"),
            ("tables", Value::Table(list)) => {
                let names = list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>();
                match names {
                    Ok(names) if !names.is_empty() => self.tables = names,
                    _ => return failed("tables is a list of names of tables, e.g. { \"orders\" }"),
                }
            }
            ("tables", _) => return failed("tables is a list of names of tables, e.g. { \"orders\" }"),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Fails if `tables` was given with no `into`, as a base is only taken once into a
    /// store that keeps the position.
    pub(super) fn check(&self) -> mlua::Result<()> {
        match self.store.is_none() && !self.tables.is_empty() {
            true => Err(mlua::Error::runtime(
                "follow: tables names what the base of a follower with into holds; give into too",
            )),
            false => Ok(()),
        }
    }
}

/// The table of positions in `into`, which is declared the first time it is needed.
fn table(into: &Store) -> Result<Arc<store::Table>> {
    if let Some(table) = into.find(FOLLOWED).filter(|table| !into.is_bare(table)) {
        return Ok(table);
    }
    let schema = Schema {
        fields: vec![
            ("reader".to_string(), Type::new(Kind::Text)),
            ("store".to_string(), Type::new(Kind::Text)),
            ("lsn".to_string(), Type::new(Kind::Integer)),
            ("at".to_string(), Type::new(Kind::Scalar(scalar::Kind::Timestamp))),
        ],
        key: vec!["reader".to_string()],
        ..Schema::default()
    };
    into.table(FOLLOWED, Arc::new(schema))
}

/// The position a follower keeps in `into`; see the glossary.
pub(super) struct Position {
    pub(super) lsn: u64,
    /// The id of the source, as 32 hex digits.
    source: String,
}

impl Position {
    /// Fails unless the position is of `source`, as LSNs mean nothing in another store.
    pub(super) fn of(&self, reader: &str, source: u128) -> Result<()> {
        if self.source != format!("{source:032x}") {
            bail!(
                "the reader {reader:?} has applied the transactions of the store {} into this one, not those of {source:032x}",
                self.source
            );
        }
        Ok(())
    }
}

/// The position of the reader `reader` in `into`, if it has one.
pub(super) fn position(into: &Store, reader: &str) -> Result<Option<Position>> {
    let table = table(into)?;
    let key = table.key_of(|at| match at {
        0 => Field::Str(reader.into()),
        _ => Field::Null,
    })?;
    let Some(row) = into.get(&table, &key)? else {
        return Ok(None);
    };
    let [_, Field::Str(source), Field::Int(lsn), _] = &row[..] else {
        bail!("{FOLLOWED}: a position is a reader, a store, an LSN and a time");
    };
    Ok(Some(Position {
        lsn: *lsn as u64,
        source: source.to_string(),
    }))
}

/// The handler that gives `handle` each transaction inside a transaction of `into`, and
/// writes the position of `reader` there in the same commit.
pub(super) fn handler(handle: store::Handler, into: Arc<Store>, reader: String, source: u128) -> store::Handler {
    Arc::new(move |tx| {
        let table = table(&into)?;
        into.transaction(|| {
            handle(tx)?;
            let row = [
                Field::Str(reader.clone().into()),
                Field::Str(format!("{source:032x}").into()),
                Field::Int(tx.lsn as i64),
                super::store::timestamp(tx.at),
            ];
            into.put(&table, row.into(), Put::Upsert)?;
            crash_point("applying");
            Ok(())
        })?;
        crash_point("applied");
        into.dispatch()
    })
}

/// The positions kept in `into`, each with `reader`, `store`, `lsn` and `at`, as
/// `olap:positions()` gives them.
pub(super) fn positions(into: &Store) -> Result<Vec<Field<'static>>> {
    if !into.holds(FOLLOWED) {
        return Ok(Vec::new());
    }
    let table = table(into)?;
    let mut positions = Vec::new();
    table.scan(|_, row| {
        let names = ["reader", "store", "lsn", "at"].map(str::to_string);
        let fields: Vec<_> = names.into_iter().zip(row.iter().map(Field::owned)).collect();
        positions.push(Field::Object(fields.into()));
        Ok(true)
    })?;
    Ok(positions)
}

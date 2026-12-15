//! `merge()` of two streams: the rows of the left changed by the rows of the right
//! with the same key, and then the rows of the right whose keys the left lacks.
//!
//! Glossary:
//!   old        a row of the left side, e.g. of `orders` in `orders:merge(changes)`
//!   new        a row of the right side
//!   matched    what a new row with an old row's key does to it; see `Policy`
//!   unmatched  what a new row whose key no old row has does
//!
//! New rows apply in their order, so two with one key both change the row: the first
//! new row of an unmatched key is the row added, and the next ones change it. A null
//! key matches nothing.

use anyhow::{bail, Result};
use mlua::{Function, Lua};

use super::row::{from_lua, to_lua};
use crate::group::Keys;
use crate::pair::{Combine, Side};
use crate::record::Row;
use crate::stage::{Expr, Stage};
use crate::value::Value;

/// What `matched` or `unmatched` does.
#[derive(Clone)]
pub enum Policy {
    /// Takes the new row: its fields replace those of the old row, which keeps the
    /// fields the new row lacks.
    Take,
    /// Leaves the old row as it is, or adds nothing.
    Skip,
    /// Calls the function with the old and the new row, or with the new row alone, for
    /// the fields to change or the row to add. Nil or false changes or adds nothing.
    Function(Lua, Function),
}

/// What `matched` or `unmatched` of a `merge()` says to do: true, false or a function.
pub(super) fn policy(lua: &Lua, name: &str, value: mlua::Value) -> mlua::Result<Policy> {
    match value {
        mlua::Value::Boolean(true) => Ok(Policy::Take),
        mlua::Value::Boolean(false) => Ok(Policy::Skip),
        mlua::Value::Function(function) => Ok(Policy::Function(lua.clone(), function)),
        other => Err(mlua::Error::runtime(format!(
            "merge: {name} is true, false or a function, got {}",
            other.type_name()
        ))),
    }
}

pub struct Merge {
    /// The key columns, read from the left side and from the right.
    key: Option<[Vec<Expr>; 2]>,
    matched: Policy,
    unmatched: Policy,
}

impl Merge {
    pub fn new(key: [Vec<Expr>; 2], matched: Policy, unmatched: Policy) -> Self {
        Merge {
            key: Some(key),
            matched,
            unmatched,
        }
    }

    /// `old` changed by `new`, both rows with names.
    fn matched(&self, old: Value<'static>, new: Value<'static>) -> Result<Value<'static>> {
        match &self.matched {
            Policy::Take => overlaid(old, new),
            Policy::Skip => Ok(old),
            Policy::Function(lua, function) => {
                let given = (to_lua(lua, old.borrowed())?, to_lua(lua, new)?);
                match function.call::<mlua::Value>(given)? {
                    mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(old),
                    changes @ mlua::Value::Table(_) => overlaid(old, from_lua(changes, 0)?),
                    other => bail!(
                        "merge: expected matched to return a table, false or nothing, got {}",
                        other.type_name()
                    ),
                }
            }
        }
    }

    /// The row that `new`, whose key no old row has, adds, if any.
    fn unmatched(&self, new: Value<'static>) -> Result<Option<Value<'static>>> {
        match &self.unmatched {
            Policy::Take => Ok(Some(new)),
            Policy::Skip => Ok(None),
            Policy::Function(lua, function) => match function.call::<mlua::Value>(to_lua(lua, new)?)? {
                mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(None),
                row @ mlua::Value::Table(_) => Ok(Some(from_lua(row, 0)?)),
                other => bail!(
                    "merge: expected unmatched to return a table, false or nothing, got {}",
                    other.type_name()
                ),
            },
        }
    }
}

/// `old` with the fields of `new` in place of its own, and those it lacks added.
fn overlaid(old: Value<'static>, new: Value<'static>) -> Result<Value<'static>> {
    let (Value::Object(old), Value::Object(new)) = (old, new) else {
        bail!("merge: the rows need names for their fields, as CSV with a header and JSON have");
    };
    let mut fields = old.into_owned();
    for (name, value) in new.into_owned() {
        match fields.iter_mut().find(|(known, _)| *known == name) {
            Some((_, old)) => *old = value,
            None => fields.push((name, value)),
        }
    }
    Ok(Value::Object(fields.into()))
}

/// The rows of `side`, each as an object if its names are known.
fn rows(side: &Side) -> Vec<Value<'static>> {
    side.rows
        .iter()
        .map(|record| {
            Row {
                layout: &side.layout,
                record: &record,
            }
            .fields()
        })
        .collect()
}

impl Combine for Merge {
    fn combine(&mut self, left: Side, right: Side, next: &mut dyn Stage) -> Result<()> {
        let [left_key, right_key] = self.key.take().expect("a merge combines once");
        let mut known = Keys::default();
        let new_keys = right.keys(right_key, &mut known)?;
        let old_keys = left.keys(left_key, &mut known)?;
        let mut news: Vec<Option<Value<'static>>> = rows(&right).into_iter().map(Some).collect();
        // The places of the new rows with each key, by its number, in their order.
        let mut by_key: Vec<Vec<usize>> = vec![Vec::new(); known.len()];
        for (place, key) in new_keys.iter().enumerate() {
            if let Some(key) = key {
                by_key[*key].push(place);
            }
        }
        let mut matched = vec![false; known.len()];
        for (old, key) in rows(&left).into_iter().zip(&old_keys) {
            let mut row = old;
            if let Some(key) = key {
                for place in &by_key[*key] {
                    matched[*key] = true;
                    let new = news[*place].clone().expect("new rows are taken only once unmatched");
                    row = self.matched(row, new)?;
                }
            }
            next.push(&row)?;
        }
        for (place, key) in new_keys.iter().enumerate() {
            let places = match key {
                Some(key) if matched[*key] || by_key[*key].first() != Some(&place) => continue,
                Some(key) => std::mem::take(&mut by_key[*key]),
                None => vec![place],
            };
            let mut places = places.into_iter();
            let first = places.next().expect("a key has a new row");
            let Some(mut row) = self.unmatched(news[first].take().expect("taken once"))? else {
                continue;
            };
            for place in places {
                row = self.matched(row, news[place].take().expect("taken once"))?;
            }
            next.push(&row)?;
        }
        Ok(())
    }
}

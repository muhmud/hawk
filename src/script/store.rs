//! The Lua side of stores: `store()`, a store's `table()` and `transaction()`, and the
//! writes and reads of a table.
//!
//! Glossary:
//!   shop    a store, as `local shop = store("data/shop")` names it in examples
//!   key     the value of a table's key field, or a list of the values of its key
//!           fields in the schema's order, or a row that has them, e.g. `5`,
//!           `{ "eu", 5 }` or `{ region = "eu", id = 5 }`

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};

use super::plan::Session;
use super::row::{from_lua, to_lua};
use super::stream::Stream;
use crate::schema::Invalid;
use crate::store::{self, Durability, Put, Row, Store};
use crate::value::Value as Field;

struct LuaStore {
    store: Rc<Store>,
    /// The session whose streams read the store's tables.
    session: Rc<Session>,
}

struct LuaTable {
    store: Rc<Store>,
    table: Rc<store::Table>,
    session: Rc<Session>,
}

fn failed(name: &str) -> impl Fn(anyhow::Error) -> mlua::Error + '_ {
    move |error| mlua::Error::runtime(format!("{name}: {error:#}"))
}

pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>) -> mlua::Result<()> {
    let session = session.clone();
    env.set(
        "store",
        lua.create_function(move |_, (directory, options): (Option<String>, Option<Table>)| {
            let mut sync = Durability::Commit;
            if let Some(options) = options {
                for pair in options.pairs::<String, Value>() {
                    let (name, value) = pair?;
                    match (name.as_str(), &value) {
                        ("sync", Value::String(mode)) if mode.to_str()? == "commit" => sync = Durability::Commit,
                        ("sync", Value::String(mode)) if mode.to_str()? == "none" => sync = Durability::None,
                        ("sync", _) => return Err(mlua::Error::runtime("store: \"sync\" is \"commit\" or \"none\"")),
                        (name, _) => {
                            return Err(mlua::Error::runtime(format!("store: no option is called \"{name}\"")))
                        }
                    }
                }
            }
            let store = Store::open(directory.as_deref().map(Path::new), sync).map_err(failed("store"))?;
            Ok(LuaStore {
                store: Rc::new(store),
                session: session.clone(),
            })
        })?,
    )?;
    Ok(())
}

impl UserData for LuaStore {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `shop:table(name, schema)`: the table `name`, whose rows fit `schema`.
        methods.add_method("table", |_, this, (name, schema): (String, AnyUserData)| {
            let schema = super::schema::schema_of(&schema)
                .ok_or_else(|| mlua::Error::runtime("table: expected a schema, as schema() makes"))?;
            let table = this.store.table(&name, schema).map_err(failed("table"))?;
            Ok(LuaTable {
                store: this.store.clone(),
                table,
                session: this.session.clone(),
            })
        });
        // `shop:transaction(fn)`: calls `fn`, whose writes are one commit if it returns
        // and are undone if it fails. Gives what `fn` gives.
        methods.add_method("transaction", |_, this, body: Function| {
            let raised = RefCell::new(None);
            let result = this.store.transaction(|| {
                body.call::<MultiValue>(()).map_err(|error| {
                    *raised.borrow_mut() = Some(error);
                    anyhow::anyhow!("the transaction failed")
                })
            });
            match (result, raised.into_inner()) {
                (Ok(values), _) => Ok(values),
                (Err(_), Some(error)) => Err(error),
                (Err(error), None) => Err(failed("transaction")(error)),
            }
        });
        methods.add_method("checkpoint", |_, this, ()| {
            this.store.checkpoint().map_err(failed("checkpoint"))
        });
    }
}

impl LuaTable {
    /// `value`, a row of Lua, converted by the table's schema. With `stored`, fields
    /// that `value` lacks keep the values of `stored`.
    fn row(&self, value: Value, stored: Option<&Row>) -> mlua::Result<Row> {
        let given =
            from_lua(value, 0).map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.table.name)))?;
        let given = match given {
            Field::Object(fields) => fields.into_owned(),
            Field::Array(items) if items.is_empty() => Vec::new(),
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "{}: a row is a table of fields",
                    self.table.name
                )))
            }
        };
        let mut fields = given;
        if let Some(stored) = stored {
            for ((name, kind), value) in self.table.schema.fields.iter().zip(stored.iter()) {
                if kind.generated.is_none() && !fields.iter().any(|(known, _)| known == name) {
                    fields.push((name.clone(), value.clone()));
                }
            }
        }
        let checked = self
            .table
            .schema
            .check(&Field::Object(Cow::Owned(fields)))
            .map_err(|problems| mlua::Error::external(Invalid(problems)))?;
        let Field::Object(fields) = checked else {
            unreachable!("a schema checks a row into an object")
        };
        Ok(fields.into_owned().into_iter().map(|(_, value)| value).collect())
    }

    /// The key that `value` gives; see the glossary.
    fn key(&self, value: Value) -> mlua::Result<Vec<u8>> {
        let schema = &self.table.schema;
        let fail = |message: String| mlua::Error::runtime(format!("{}: {message}", self.table.name));
        let given = from_lua(value, 0).map_err(|error| fail(error.to_string()))?;
        let values: Vec<Field<'static>> = match given {
            Field::Object(fields) => schema
                .key
                .iter()
                .map(|name| {
                    fields
                        .iter()
                        .find(|(known, _)| known == name)
                        .map(|(_, value)| value.clone())
                        .ok_or_else(|| fail(format!("the key has no \"{name}\"")))
                })
                .collect::<mlua::Result<_>>()?,
            Field::Array(items) => items.into_owned(),
            value => vec![value],
        };
        if values.len() != schema.key.len() {
            return Err(fail(format!(
                "the key is {} value(s), of {}",
                schema.key.len(),
                schema.key.join(", ")
            )));
        }
        let mut key = Vec::new();
        for (name, value) in schema.key.iter().zip(values) {
            let (_, kind) = schema
                .fields
                .iter()
                .find(|(field, _)| field == name)
                .expect("a schema's key names its fields");
            let value = kind
                .converted(value)
                .map_err(|message| fail(format!("{name} {message}")))?;
            store::codec::key(&mut key, &value).map_err(|error| fail(format!("{name}: {error}")))?;
        }
        Ok(key)
    }

    fn put(&self, lua: &Lua, row: Row, put: Put) -> mlua::Result<Value> {
        self.store
            .put(&self.table, row.clone(), put)
            .map_err(failed(&self.table.name))?;
        to_lua(lua, store::object(&self.table, &row))
    }
}

impl UserData for LuaTable {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `t:insert(row)`: adds the row, which fails if its key is there, and gives it
        // as stored, with its defaults and generated fields.
        methods.add_method("insert", |lua, this, row: Value| {
            let row = this.row(row, None)?;
            this.put(lua, row, Put::Insert)
        });
        // `t:upsert(row)`: adds the row, or replaces the one with its key.
        methods.add_method("upsert", |lua, this, row: Value| {
            let row = this.row(row, None)?;
            this.put(lua, row, Put::Upsert)
        });
        // `t:update(row)`: changes the fields that `row` gives of the row with its key,
        // and fails if there is none.
        methods.add_method("update", |lua, this, row: Value| {
            let key = this.key(row.clone())?;
            let Some(stored) = this.table.get(&key).map_err(failed(&this.table.name))? else {
                return Err(mlua::Error::runtime(format!(
                    "{}: no row has this key",
                    this.table.name
                )));
            };
            let row = this.row(row, Some(&stored))?;
            if this.table.key(&row).map_err(failed(&this.table.name))? != key {
                return Err(mlua::Error::runtime(format!(
                    "{}: update cannot change a key",
                    this.table.name
                )));
            }
            this.put(lua, row, Put::Update)
        });
        // `t:delete(key)`: removes the row with `key`, and gives whether there was one.
        methods.add_method("delete", |_, this, key: Value| {
            let key = this.key(key)?;
            this.store.delete(&this.table, key).map_err(failed(&this.table.name))
        });
        // `t:get(key)`: the row with `key`, or nil.
        methods.add_method("get", |lua, this, key: Value| {
            let key = this.key(key)?;
            match this.table.get(&key).map_err(failed(&this.table.name))? {
                Some(row) => to_lua(lua, store::object(&this.table, &row)),
                None => Ok(Value::Nil),
            }
        });
        // `t:rows()`: a stream of the rows in key order, as the table is when the
        // stream runs.
        methods.add_method("rows", |_, this, ()| {
            Ok(Stream::stored(&this.session, this.table.clone()))
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("table {}", this.table.name))
        });
    }
}

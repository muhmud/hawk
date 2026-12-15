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

use mlua::{AnyUserData, Function, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value};

use super::merge::{policy, Policy};
use super::plan::Session;
use super::row::{from_lua, present, to_lua};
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
        self.filled(given, stored)
    }

    /// `given`, a row as an object, converted as `row()` converts a row of Lua.
    fn filled(&self, given: Field<'static>, stored: Option<&Row>) -> mlua::Result<Row> {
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
        let given =
            from_lua(value, 0).map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.table.name)))?;
        self.key_of(given, &self.table.schema.key)
    }

    /// The bytes of the fields `names` of `given`, a key or a row as the glossary says,
    /// each converted to the type of its field.
    fn key_of(&self, given: Field<'static>, names: &[String]) -> mlua::Result<Vec<u8>> {
        let schema = &self.table.schema;
        let fail = |message: String| mlua::Error::runtime(format!("{}: {message}", self.table.name));
        let values: Vec<Field<'static>> = match given {
            Field::Object(fields) => names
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
        if values.len() != names.len() {
            return Err(fail(format!(
                "the key is {} value(s), of {}",
                names.len(),
                names.join(", ")
            )));
        }
        let mut key = Vec::new();
        for (name, value) in names.iter().zip(values) {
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

    /// Runs `body` as one transaction of the store; see `Store::transaction()`.
    fn atomically<T>(&self, body: impl FnOnce() -> mlua::Result<T>) -> mlua::Result<T> {
        let raised = RefCell::new(None);
        let result = self.store.transaction(|| {
            body().map_err(|error| {
                *raised.borrow_mut() = Some(error);
                anyhow::anyhow!("the transaction failed")
            })
        });
        match (result, raised.into_inner()) {
            (Ok(value), _) => Ok(value),
            (Err(_), Some(error)) => Err(error),
            (Err(error), None) => Err(failed(&self.table.name)(error)),
        }
    }

    /// Adds each row of `rows`, a stream or a list of rows, as `put` says, in one
    /// transaction, and gives how many there were.
    fn put_all(&self, rows: Value, put: Put) -> mlua::Result<usize> {
        let rows = incoming(rows)?;
        let count = rows.len();
        self.atomically(|| {
            for row in rows {
                let row = self.filled(row, None)?;
                self.store
                    .put(&self.table, row, put)
                    .map_err(failed(&self.table.name))?;
            }
            Ok(count)
        })
    }

    /// `t:merge(rows, options)`; see `merge()` of the guide.
    fn merge(&self, lua: &Lua, rows: Value, options: Option<Table>) -> mlua::Result<usize> {
        let (mut names, mut matched, mut unmatched) = (self.table.schema.key.clone(), Policy::Take, Policy::Take);
        let options = options.map_or_else(|| lua.create_table(), Ok)?;
        for pair in options.pairs::<String, Value>() {
            let (name, value) = pair?;
            match name.as_str() {
                "key" => {
                    names = match value {
                        Value::String(name) => vec![name.to_str()?.to_string()],
                        Value::Table(names) => names.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "merge: key is a field or a list of fields, got {}",
                                other.type_name()
                            )))
                        }
                    }
                }
                "matched" => matched = policy(lua, &name, value)?,
                "unmatched" => unmatched = policy(lua, &name, value)?,
                _ => return Err(mlua::Error::runtime(format!("merge: unknown option \"{name}\""))),
            }
        }
        for name in &names {
            if !self.table.schema.fields.iter().any(|(field, _)| field == name) {
                return Err(mlua::Error::runtime(format!(
                    "merge: {} has no field \"{name}\"",
                    self.table.name
                )));
            }
        }
        let rows = incoming(rows)?;
        // The new rows by their key, in the order each key first comes.
        let mut order: Vec<Vec<u8>> = Vec::new();
        let mut by_key: std::collections::HashMap<Vec<u8>, Vec<Field<'static>>> = Default::default();
        for row in rows {
            let key = self.key_of(row.clone(), &names)?;
            let news = by_key.entry(key.clone()).or_default();
            if news.is_empty() {
                order.push(key);
            }
            news.push(row);
        }
        self.atomically(|| {
            let mut written = 0;
            if names == self.table.schema.key {
                for key in &order {
                    let stored = self.table.get(key).map_err(failed(&self.table.name))?;
                    let news = by_key.remove(key).expect("each key has its rows");
                    written += self.merged(lua, stored, news, &matched, &unmatched)?;
                }
                return Ok(written);
            }
            let positions: Vec<usize> = names
                .iter()
                .map(|name| {
                    self.table
                        .schema
                        .fields
                        .iter()
                        .position(|(field, _)| field == name)
                        .expect("checked above")
                })
                .collect();
            let mut found = Vec::new();
            self.table
                .scan(|_, row| {
                    let mut key = Vec::new();
                    for position in &positions {
                        if store::codec::key(&mut key, &row[*position]).is_err() {
                            return Ok(true);
                        }
                    }
                    if by_key.contains_key(&key) {
                        found.push((key, row.clone()));
                    }
                    Ok(true)
                })
                .map_err(failed(&self.table.name))?;
            let mut matched_keys = std::collections::HashSet::new();
            for (key, stored) in found {
                let news = by_key[&key].clone();
                matched_keys.insert(key);
                written += self.merged(lua, Some(stored), news, &matched, &unmatched)?;
            }
            for key in order.iter().filter(|key| !matched_keys.contains(*key)) {
                let news = by_key.remove(key).expect("each key has its rows");
                written += self.merged(lua, None, news, &matched, &unmatched)?;
            }
            Ok(written)
        })
    }

    /// Applies `news`, in turn, to `stored` or, without it, to the row the first of
    /// them adds, and writes the result. Gives 1 if a row was written.
    fn merged(
        &self,
        lua: &Lua,
        stored: Option<Row>,
        news: Vec<Field<'static>>,
        matched: &Policy,
        unmatched: &Policy,
    ) -> mlua::Result<usize> {
        let existed = stored
            .as_ref()
            .map(|row| self.table.key(row))
            .transpose()
            .map_err(failed(&self.table.name))?;
        let mut current = stored;
        let mut changed = false;
        for new in news {
            let next = match (&current, matched, unmatched) {
                (Some(_), Policy::Skip, _) | (None, _, Policy::Skip) => None,
                (Some(row), Policy::Take, _) => Some(self.filled(new, Some(row))?),
                (None, _, Policy::Take) => Some(self.filled(new, None)?),
                (Some(row), Policy::Function(_, function), _) => {
                    let old = to_lua(lua, store::object(&self.table, row))?;
                    match function.call::<Value>((old, to_lua(lua, new)?))? {
                        Value::Nil | Value::Boolean(false) => None,
                        changes @ Value::Table(_) => Some(self.row(changes, Some(row))?),
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "merge: expected matched to return a table, false or nothing, got {}",
                                other.type_name()
                            )))
                        }
                    }
                }
                (None, _, Policy::Function(_, function)) => match function.call::<Value>(to_lua(lua, new)?)? {
                    Value::Nil | Value::Boolean(false) => None,
                    row @ Value::Table(_) => Some(self.row(row, None)?),
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "merge: expected unmatched to return a table, false or nothing, got {}",
                            other.type_name()
                        )))
                    }
                },
            };
            if let Some(next) = next {
                current = Some(next);
                changed = true;
            }
        }
        let (Some(row), true) = (current, changed) else {
            return Ok(0);
        };
        let put = match existed {
            Some(key) if self.table.key(&row).map_err(failed(&self.table.name))? != key => {
                return Err(mlua::Error::runtime(format!(
                    "{}: merge cannot change a row's key",
                    self.table.name
                )))
            }
            Some(_) => Put::Update,
            None => Put::Insert,
        };
        self.store
            .put(&self.table, row, put)
            .map_err(failed(&self.table.name))?;
        Ok(1)
    }

    /// The keys of the rows that pass `filter`, as `where` takes it, as the table is
    /// now.
    fn passing(&self, lua: &Lua, filter: Value) -> mlua::Result<Vec<Vec<u8>>> {
        let passed = Stream::stored(&self.session, self.table.clone()).filter(lua, filter)?;
        let rows = incoming(Value::UserData(lua.create_userdata(passed)?))?;
        rows.into_iter()
            .map(|row| self.key_of(row, &self.table.schema.key))
            .collect()
    }

    fn delete_where(&self, lua: &Lua, filter: Value) -> mlua::Result<usize> {
        let keys = self.passing(lua, filter)?;
        self.atomically(|| {
            let mut deleted = 0;
            for key in keys {
                deleted += self.store.delete(&self.table, key).map_err(failed(&self.table.name))? as usize;
            }
            Ok(deleted)
        })
    }

    fn update_where(&self, lua: &Lua, filter: Value, changes: Value) -> mlua::Result<usize> {
        let keys = self.passing(lua, filter)?;
        self.atomically(|| {
            let mut updated = 0;
            for key in keys {
                let Some(stored) = self.table.get(&key).map_err(failed(&self.table.name))? else {
                    continue;
                };
                let row = self.changed(lua, &stored, &changes)?;
                if self.table.key(&row).map_err(failed(&self.table.name))? != key {
                    return Err(mlua::Error::runtime(format!(
                        "{}: update cannot change a key",
                        self.table.name
                    )));
                }
                self.store
                    .put(&self.table, row, Put::Update)
                    .map_err(failed(&self.table.name))?;
                updated += 1;
            }
            Ok(updated)
        })
    }

    /// `stored` with `changes` made; see `update` of a table.
    fn changed(&self, lua: &Lua, stored: &Row, changes: &Value) -> mlua::Result<Row> {
        let fields = to_lua(lua, store::object(&self.table, stored))?;
        let Value::Table(fields) = fields else {
            unreachable!("a row is an object")
        };
        // A lambda without parameters sees the row's fields by name, and the program's
        // other names.
        let scope = lua.create_table()?;
        for pair in fields.pairs::<Value, Value>() {
            let (name, value) = pair?;
            scope.raw_set(name, value)?;
        }
        let meta = lua.create_table()?;
        meta.set("__index", self.session.env.clone())?;
        scope.set_metatable(Some(meta))?;
        let call = |function: &Function| -> mlua::Result<Value> {
            match super::row::scoped(lua, function)? {
                true => function.call(&scope),
                false => function.call(&fields),
            }
        };
        let given = match changes {
            Value::Function(function) => match call(function)? {
                Value::Nil => Value::Table(fields.clone()),
                changes @ Value::Table(_) => changes,
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "update: expected the function to return a table or nothing, got {}",
                        other.type_name()
                    )))
                }
            },
            Value::Table(changes) => {
                let given = lua.create_table()?;
                for pair in changes.pairs::<Value, Value>() {
                    let (name, value) = pair?;
                    let value = match &value {
                        Value::Function(function) => call(function)?,
                        _ => value,
                    };
                    given.raw_set(name, value)?;
                }
                Value::Table(given)
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "update: expected a table of changes or a function, got {}",
                    other.type_name()
                )))
            }
        };
        let given =
            from_lua(given, 0).map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.table.name)))?;
        let given = match given {
            Field::Object(fields) => Field::Object(
                fields
                    .into_owned()
                    .into_iter()
                    .filter(|(name, _)| {
                        !self
                            .table
                            .schema
                            .fields
                            .iter()
                            .any(|(field, kind)| field == name && kind.generated.is_some())
                    })
                    .collect::<Vec<_>>()
                    .into(),
            ),
            given => given,
        };
        self.filled(given, Some(stored))
    }

    fn put(&self, lua: &Lua, row: Row, put: Put) -> mlua::Result<Value> {
        self.store
            .put(&self.table, row.clone(), put)
            .map_err(failed(&self.table.name))?;
        to_lua(lua, store::object(&self.table, &row))
    }
}

/// Whether `rows` is a stream or a list of rows, and not one row.
fn many(rows: &Value) -> bool {
    match rows {
        Value::UserData(data) => data.is::<Stream>(),
        Value::Table(table) => {
            table.raw_len() > 0 && matches!(table.raw_get::<Value>(1), Ok(Value::Table(_) | Value::UserData(_)))
        }
        _ => false,
    }
}

/// The rows of `rows`, a stream or a list of rows, each as an object. A stream is run
/// now, and its null fields are left out, so that defaults fill them in.
fn incoming(rows: Value) -> mlua::Result<Vec<Field<'static>>> {
    match rows {
        Value::UserData(data) if data.is::<Stream>() => {
            let stream = data.borrow::<Stream>()?;
            let read = Rc::new(RefCell::new(Vec::new()));
            let kept = read.clone();
            let each: super::plan::Each = Rc::new(RefCell::new(move |row: crate::record::Row<'_>| {
                kept.borrow_mut().push(present(row.fields()));
                Ok(())
            }));
            stream
                .each(each)
                .map_err(|error| match crate::schema::invalid(&error) {
                    Some(invalid) => mlua::Error::external(Invalid(invalid.0.clone())),
                    None => mlua::Error::runtime(format!("{error:#}")),
                })?;
            Ok(read.take())
        }
        Value::Table(rows) => rows
            .sequence_values::<Value>()
            .map(|row| from_lua(row?, 0).map_err(|error| mlua::Error::runtime(error.to_string())))
            .collect(),
        other => Err(mlua::Error::runtime(format!(
            "expected a stream or a list of rows, got {}",
            other.type_name()
        ))),
    }
}

impl UserData for LuaTable {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `t:insert(row)`: adds the row, which fails if its key is there, and gives it
        // as stored, with its defaults and generated fields.
        // `t:insert(stream)` or `t:insert { row, ... }` adds each row, in one
        // transaction, and gives how many.
        methods.add_method("insert", |lua, this, row: Value| {
            if many(&row) {
                return this.put_all(row, Put::Insert).map(|count| Value::Integer(count as i64));
            }
            let row = this.row(row, None)?;
            this.put(lua, row, Put::Insert)
        });
        // `t:upsert(row)`: adds the row, or replaces the one with its key.
        methods.add_method("upsert", |lua, this, row: Value| {
            if many(&row) {
                return this.put_all(row, Put::Upsert).map(|count| Value::Integer(count as i64));
            }
            let row = this.row(row, None)?;
            this.put(lua, row, Put::Upsert)
        });
        // `t:merge(rows, { key, matched, unmatched })` updates the rows whose keys the
        // new rows have, and adds the rest, in one transaction. Gives how many rows it
        // wrote.
        methods.add_method("merge", |lua, this, (rows, options): (Value, Option<Table>)| {
            this.merge(lua, rows, options)
        });
        // `t:update(row)`: changes the fields that `row` gives of the row with its key,
        // and fails if there is none.
        // `t:update(filter, changes)` changes the rows that pass `filter`, as `where`
        // takes it, in one transaction, and gives how many. `changes` is a table of
        // fields, whose functions are called with the row, or a function that changes
        // a copy of the row or returns the fields to change.
        methods.add_method("update", |lua, this, (row, changes): (Value, Option<Value>)| {
            if let Some(changes) = changes {
                return this
                    .update_where(lua, row, changes)
                    .map(|count| Value::Integer(count as i64));
            }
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
        // `t:delete(function)` removes the rows the function passes, as `where` takes
        // it, in one transaction, and gives how many.
        methods.add_method("delete", |lua, this, key: Value| {
            if let Value::Function(_) = key {
                return this.delete_where(lua, key).map(|count| Value::Integer(count as i64));
            }
            let key = this.key(key)?;
            let deleted = this.store.delete(&this.table, key).map_err(failed(&this.table.name))?;
            Ok(Value::Boolean(deleted))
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

/// A route of `crud()`: its method, whether its path has the key, and its handler.
pub(super) type Crud = (&'static str, bool, Function);

/// The routes that `server:crud()` adds for `table`, a table of a store: the names of
/// its key fields, which follow the path in that order, and its routes.
///
/// | route             | does                                                     |
/// | ----------------- | -------------------------------------------------------- |
/// | `GET path`        | the rows, with `limit` and `offset` in the query          |
/// | `GET path/key`    | the row, or 404                                           |
/// | `POST path`       | adds the rows of the body in one transaction: 201, or 409 |
/// | `PUT path/key`    | adds or replaces the row                                  |
/// | `PATCH path/key`  | changes the fields the body gives, or 404                 |
/// | `DELETE path/key` | removes the row: 204, or 404                              |
///
/// A row that does not fit the schema is answered with 422, as any handler's is.
pub(super) fn crud(lua: &Lua, table: &AnyUserData) -> mlua::Result<(Vec<String>, Vec<Crud>)> {
    let key = table
        .borrow::<LuaTable>()
        .map_err(|_| mlua::Error::runtime("crud: expected a table of a store, as shop:table() makes"))?
        .table
        .schema
        .key
        .clone();
    let mut handlers = Vec::new();
    let this = table.clone();
    handlers.push((
        "GET",
        false,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let mut stream = Stream::stored(&this.session, this.table.clone());
            let query: Table = req.get("query")?;
            for pair in query.pairs::<String, Value>() {
                let (name, value) = pair?;
                let count = match &value {
                    Value::Integer(count) if *count >= 0 => *count as u64,
                    _ if name == "limit" || name == "offset" => {
                        return super::serve::refused(lua, 400, &format!("{name} is a count, e.g. {name}=10"))
                    }
                    _ => {
                        return super::serve::refused(
                            lua,
                            400,
                            &format!("a table's rows take only limit and offset, not \"{name}\""),
                        )
                    }
                };
                stream = match name.as_str() {
                    "offset" => stream.skip(count),
                    _ => stream,
                };
            }
            if let Ok(Value::Integer(limit)) = query.get::<Value>("limit") {
                stream = stream.head(limit as u64);
            }
            Ok(Value::UserData(lua.create_userdata(stream)?))
        })?,
    ));
    let this = table.clone();
    handlers.push((
        "GET",
        true,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let key = this.key(Value::Table(req.get("params")?))?;
            match this.table.get(&key).map_err(failed(&this.table.name))? {
                Some(row) => to_lua(lua, store::object(&this.table, &row)),
                None => super::serve::refused(lua, 404, "no row has this key"),
            }
        })?,
    ));
    let this = table.clone();
    handlers.push((
        "POST",
        false,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let rows: Value = req.call_method("rows", ())?;
            let rows = incoming(rows)?;
            let many = rows.len() != 1;
            let mut made = Vec::with_capacity(rows.len());
            let conflict = this.atomically(|| {
                for row in rows {
                    let row = this.filled(row, None)?;
                    let key = this.table.key(&row).map_err(failed(&this.table.name))?;
                    if this.table.get(&key).map_err(failed(&this.table.name))?.is_some() {
                        return Err(mlua::Error::runtime(CONFLICT));
                    }
                    this.store
                        .put(&this.table, row.clone(), Put::Insert)
                        .map_err(failed(&this.table.name))?;
                    made.push(row);
                }
                Ok(())
            });
            match conflict {
                Err(mlua::Error::RuntimeError(message)) if message == CONFLICT => {
                    return super::serve::refused(lua, 409, "a row has this key")
                }
                result => result?,
            }
            let made: Vec<Value> = made
                .iter()
                .map(|row| to_lua(lua, store::object(&this.table, row)))
                .collect::<mlua::Result<_>>()?;
            let body = match many {
                true => Value::Table(lua.create_sequence_from(made)?),
                false => made.into_iter().next().unwrap_or(Value::Nil),
            };
            super::serve::respond(lua, 201, body)
        })?,
    ));
    for (method, put) in [("PUT", Put::Upsert), ("PATCH", Put::Update)] {
        let this = table.clone();
        handlers.push((
            method,
            true,
            lua.create_function(move |lua, req: Table| {
                let this = this.borrow::<LuaTable>()?;
                let params: Table = req.get("params")?;
                let key = this.key(Value::Table(params.clone()))?;
                let rows = incoming(req.call_method("rows", ())?)?;
                let [given] = <[Field<'static>; 1]>::try_from(rows)
                    .map_err(|_| mlua::Error::runtime(format!("{method}: the body is one row")))?;
                let Field::Object(mut fields) = given else {
                    return Err(mlua::Error::runtime(format!("{method}: the body is an object")));
                };
                let named = this
                    .table
                    .schema
                    .key
                    .iter()
                    .all(|name| fields.iter().any(|(field, _)| field == name));
                if named && this.key_of(Field::Object(fields.clone()), &this.table.schema.key)? != key {
                    return super::serve::refused(lua, 400, "the body's key differs from the path's");
                }
                for name in &this.table.schema.key {
                    let value: String = params.get(name.as_str())?;
                    let value = Field::Text(value.into());
                    let fields = fields.to_mut();
                    fields.retain(|(field, _)| field != name);
                    fields.push((name.clone(), value));
                }
                let stored = this.table.get(&key).map_err(failed(&this.table.name))?;
                let row = match (put, &stored) {
                    (Put::Update, None) => return super::serve::refused(lua, 404, "no row has this key"),
                    (Put::Update, Some(stored)) => this.filled(Field::Object(fields), Some(stored))?,
                    _ => this.filled(Field::Object(fields), None)?,
                };
                this.put(lua, row, Put::Upsert)
            })?,
        ));
    }
    let this = table.clone();
    handlers.push((
        "DELETE",
        true,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let key = this.key(Value::Table(req.get("params")?))?;
            match this.store.delete(&this.table, key).map_err(failed(&this.table.name))? {
                true => super::serve::respond(lua, 204, Value::Nil),
                false => super::serve::refused(lua, 404, "no row has this key"),
            }
        })?,
    ));
    Ok((key, handlers))
}

/// The error that a crud `POST` fails its transaction with when a key is taken.
const CONFLICT: &str = "hawk: a row has this key";

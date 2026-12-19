//! hawk's own protocol in Lua: `serve("hawk://:7070"):store("shop", shop)` answers the
//! requests of peers, and `connect("hawk://:7070/shop")` is a peer; see `wire`.
//!
//! Glossary:
//!   offered  a store that a server lets peers use, with the limits of their programs
//!   remote   a store or a table of the server, as its peer sees it
//!
//! NOTE: a program from a peer runs in the sandbox of a model's query, whose names here
//! are the store's tables; see `model::Query`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value, Variadic};

use super::model::{Limits, Query};
use super::plan::Session;
use super::row::{from_lua, portable, to_lua};
use super::store::{failed, incoming, many, LuaStore, LuaTable};
use super::stream::Stream;
use crate::record::{Layout, Row};
use crate::store::{Put, Store};
use crate::value::Value as Field;
use crate::wire::client::{self, Client};
use crate::wire::server::{Frames, Token};
use crate::wire::{Param, Program, Request};

/// A server of hawk's own protocol.
pub(super) struct Serving {
    pub token: Token,
    /// The stores it offers, by the name peers open them with.
    pub stores: HashMap<String, Rc<Offered>>,
}

impl Serving {
    pub fn new(token: Option<String>) -> Serving {
        Serving {
            token: Arc::new(Mutex::new(token)),
            stores: HashMap::new(),
        }
    }
}

/// The `token` of `options`, the only option that the function called `function` takes.
pub(super) fn token(function: &str, options: Option<Table>) -> mlua::Result<Option<String>> {
    let mut token = None;
    for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
        match pair? {
            (name, Value::String(text)) if name == "token" => token = Some(text.to_str()?.to_string()),
            (name, _) if name == "token" => return Err(mlua::Error::runtime(format!("{function}: token is text"))),
            (name, _) => {
                return Err(mlua::Error::runtime(format!(
                    "{function}: no option is called \"{name}\""
                )))
            }
        }
    }
    Ok(token)
}

pub(super) struct Offered {
    pub store: Rc<Store>,
    limits: Limits,
}

impl Offered {
    /// `server:store(name, store, { timeout, memory })`.
    pub fn new(store: &AnyUserData, options: Option<Table>) -> mlua::Result<Offered> {
        let store = match store.borrow::<LuaStore>() {
            Ok(store) => store.store.clone(),
            Err(_) => return Err(mlua::Error::runtime("store: expected a store, as store() makes")),
        };
        let mut limits = Limits::default();
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (name, value) = pair?;
            let known = limits
                .set(&name, &value)
                .map_err(|error| mlua::Error::runtime(format!("store: {error}")))?;
            if !known {
                return Err(mlua::Error::runtime(format!(
                    "store: unknown option \"{name}\"; it takes timeout and memory"
                )));
            }
        }
        Ok(Offered { store, limits })
    }

    fn table(&self, name: &str, session: &Rc<Session>) -> mlua::Result<LuaTable> {
        match self.store.find(name) {
            Some(table) => Ok(LuaTable::new(&self.store, table, session)),
            None => Err(mlua::Error::runtime(format!(
                "the store has no table called \"{name}\""
            ))),
        }
    }

    /// Runs `request` and writes its reply. What the store does for each commit is left
    /// to a call of `Store::dispatch()`.
    pub fn answer(&self, lua: &Lua, session: &Rc<Session>, request: Request, reply: &mut Frames) -> Result<()> {
        self.store.undispatched(|| match request {
            Request::Hello { .. } => reply.values(&[]),
            Request::Get { table, key } => {
                let table = self.table(&table, session)?;
                let key = table.key_of(key, &table.table.schema.key)?;
                match self.store.get(&table.table, &key).map_err(failed(&table.table.name))? {
                    Some(row) => object(reply, &table, &row),
                    None => reply.values(&[Field::Null]),
                }
            }
            Request::Put { table, put, one, rows } => {
                let table = self.table(&table, session)?;
                if !one {
                    let count = table.put_rows(rows, put)?;
                    return reply.values(&[Field::Int(count as i64)]);
                }
                let [row] = <[Field; 1]>::try_from(rows).map_err(|_| anyhow::anyhow!("expected one row"))?;
                let row = match put {
                    Put::Update => {
                        let key = table.key_of(row.clone(), &table.table.schema.key)?;
                        table.changed(&key, |stored| table.filled(row, Some(stored)))?
                    }
                    _ => table.filled(row, None)?,
                };
                self.store
                    .put(&table.table, row.clone(), put)
                    .map_err(failed(&table.table.name))?;
                object(reply, &table, &row)
            }
            Request::Delete { table, key } => {
                let table = self.table(&table, session)?;
                let key = table.key_of(key, &table.table.schema.key)?;
                let deleted = self
                    .store
                    .delete(&table.table, key)
                    .map_err(failed(&table.table.name))?;
                reply.values(&[Field::Bool(deleted)])
            }
            Request::Run { program, params } => self.run(lua, session, program, params, reply),
        })
    }

    /// Runs `program` as one transaction, and writes what it returns. A stream is run
    /// before the transaction ends, so it sees what the program wrote.
    fn run(
        &self,
        lua: &Lua,
        session: &Rc<Session>,
        program: Program,
        params: Vec<Param>,
        reply: &mut Frames,
    ) -> Result<()> {
        let query = Query::enter(lua, session, self.limits, |session| {
            for table in self.store.declared() {
                let name = table.name.clone();
                session.env().set(name, LuaTable::new(&self.store, table, session))?;
            }
            Ok(())
        })?;
        let given = |params: Vec<Param>| -> mlua::Result<MultiValue> {
            params
                .into_iter()
                .map(|param| match param {
                    Param::Value(value) => to_lua(lua, value),
                    Param::Table(name) => lua
                        .create_userdata(self.table(&name, &query.session)?)
                        .map(Value::UserData),
                    Param::Store => {
                        let shop = OfferedStore(self.store.clone(), query.session.clone());
                        lua.create_userdata(shop).map(Value::UserData)
                    }
                })
                .collect()
        };
        let outcome = self.store.transaction(|| {
            let function = match program {
                Program::Text(text) => query.load(&format!("return {text}")).or_else(|_| query.load(&text))?,
                Program::Function(text, captured) => {
                    let (names, values): (Vec<String>, Vec<Param>) = captured.into_iter().unzip();
                    let locals = match names.is_empty() {
                        true => String::new(),
                        false => format!("local {} = ... ", names.join(", ")),
                    };
                    query
                        .load(&format!("{locals}return {text}"))?
                        .call::<Function>(given(values)?)?
                }
            };
            let returned = function.call::<MultiValue>(given(params)?)?;
            match returned.front() {
                Some(Value::UserData(data)) if data.is::<Stream>() => rows(&*data.borrow::<Stream>()?, reply),
                _ => {
                    let values = returned
                        .into_iter()
                        .map(|value| from_lua(value, 0))
                        .collect::<Result<Vec<_>>>()?;
                    reply.values(&values)
                }
            }
        });
        outcome.map_err(|error| match crate::schema::invalid(&error) {
            Some(invalid) => anyhow::anyhow!("{invalid}"),
            None => anyhow::anyhow!("{}", query.explained(&error)),
        })
    }
}

/// Answers with `row` of `table` as an object.
fn object(reply: &mut Frames, table: &LuaTable, row: &[Field<'_>]) -> Result<()> {
    let fields = &table.table.schema.fields;
    reply.object(fields.iter().map(|(name, _)| name.as_str()), row)
}

/// Runs `stream` and answers with its rows.
fn rows(stream: &Stream, reply: &mut Frames) -> Result<()> {
    // The frames, and whether their columns are written.
    let shared = Rc::new(RefCell::new((reply.take(), false)));
    let writing = shared.clone();
    stream.each(Rc::new(RefCell::new(move |row: Row<'_>| {
        let (frames, begun) = &mut *writing.borrow_mut();
        if !std::mem::replace(begun, true) {
            frames.columns(row.layout)?;
        }
        frames.row(row)
    })))?;
    let (frames, begun) = &mut *shared.borrow_mut();
    *reply = frames.take();
    if !*begun {
        let layout = match stream.columns_known() {
            Some(names) => Layout::named(names),
            None => Layout::in_records(),
        };
        reply.columns(&layout)?;
    }
    reply.end_rows()
}

/// The store of a peer's program that captured the store it runs on.
struct OfferedStore(Rc<Store>, Rc<Session>);

impl UserData for OfferedStore {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("table", |_, this, name: String| match this.0.find(&name) {
            Some(table) => Ok(LuaTable::new(&this.0, table, &this.1)),
            None => Err(mlua::Error::runtime(format!(
                "table: the store has no table called \"{name}\""
            ))),
        });
    }
}

/// Gives the program `connect()`.
pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>) -> mlua::Result<()> {
    let session = session.clone();
    env.set(
        "connect",
        lua.create_function(move |lua, (url, options): (String, Option<Table>)| {
            let failed = failed("connect");
            let mut timeout = client::TIMEOUT;
            let rest = lua.create_table()?;
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                match pair? {
                    (name, value) if name == "timeout" => {
                        timeout = crate::server::interval(&value.to_string()?).map_err(&failed)?
                    }
                    (name, value) => rest.set(name, value)?,
                }
            }
            let token = token("connect", Some(rest))?.unwrap_or_default();
            let client = Client::connect(&url, &token, timeout).map_err(&failed)?;
            Ok(Remote {
                client: Rc::new(RefCell::new(client)),
                session: session.clone(),
            })
        })?,
    )
}

/// What `connect()` gives: the server's store.
struct Remote {
    client: Rc<RefCell<Client>>,
    session: Rc<Session>,
}

/// `remote:table(name)`: the server's table of that name.
struct RemoteTable {
    client: Rc<RefCell<Client>>,
    name: String,
}

/// Sends `request` for the method called `method`, and gives what the server replies.
fn send(client: &RefCell<Client>, method: &str, request: &Request) -> mlua::Result<client::Reply> {
    client
        .borrow_mut()
        .send(request)
        .map_err(|error| mlua::Error::runtime(format!("{method}: {error:#}")))
}

impl Remote {
    /// What `value`, which the local or argument called `name` holds, is sent as.
    fn param(&self, name: &str, value: Value) -> mlua::Result<Param> {
        if let Value::UserData(data) = &value {
            if let Ok(table) = data.borrow::<RemoteTable>() {
                if Rc::ptr_eq(&table.client, &self.client) {
                    return Ok(Param::Table(table.name.clone()));
                }
            }
            if let Ok(remote) = data.borrow::<Remote>() {
                if Rc::ptr_eq(&remote.client, &self.client) {
                    return Ok(Param::Store);
                }
            }
        }
        let kind = value.type_name();
        from_lua(value, 0).map(Param::Value).map_err(|_| {
            mlua::Error::runtime(format!(
                "run: {name} holds a {kind} that cannot be sent; a function can be written inside the one that is run"
            ))
        })
    }

    /// `remote:run(program, ...)`.
    fn run(&self, lua: &Lua, program: Value, arguments: Variadic<Value>) -> mlua::Result<MultiValue> {
        let program = match program {
            Value::String(text) => Program::Text(text.to_str()?.to_string()),
            Value::Function(function) => {
                let portable =
                    portable(lua, &function).map_err(|error| mlua::Error::runtime(format!("run: {error}")))?;
                let captured = portable.captured.into_iter().map(|(name, value)| {
                    if value.is_table() {
                        return Err(mlua::Error::runtime(format!(
                            "run: the local `{name}` holds a table, which the server could not change here; give it \
                             as an argument"
                        )));
                    }
                    let value = self.param(&format!("the local `{name}`"), value)?;
                    Ok((name, value))
                });
                Program::Function(portable.text, captured.collect::<mlua::Result<_>>()?)
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "run: expected a function or text, got {}",
                    other.type_name()
                )))
            }
        };
        let params = arguments
            .into_iter()
            .enumerate()
            .map(|(at, value)| self.param(&format!("argument {}", at + 1), value))
            .collect::<mlua::Result<_>>()?;
        match send(&self.client, "run", &Request::Run { program, params })? {
            client::Reply::Values(values) => values.into_iter().map(|value| to_lua(lua, value)).collect(),
            client::Reply::Rows(layout, rows) => {
                let stream = lua.create_userdata(Stream::held(&self.session, layout, rows))?;
                Ok(MultiValue::from_iter([Value::UserData(stream)]))
            }
        }
    }
}

impl UserData for Remote {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `remote:table("orders")`: the server's table, which is looked for when it is
        // used.
        methods.add_method("table", |_, this, name: String| {
            Ok(RemoteTable {
                client: this.client.clone(),
                name,
            })
        });
        // `remote:run(function(lo) return orders:rows():where |id >= lo| end, 5)`: runs
        // the function on the server as one transaction, and gives what it returns. A
        // stream comes back whole, as a stream of this program. The locals the function
        // reads are sent with it, and it sees the store's tables by name. Text runs as a
        // program, with the arguments as `...`.
        methods.add_method("run", |lua, this, (program, arguments): (Value, Variadic<Value>)| {
            this.run(lua, program, arguments)
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(this.client.borrow().url().to_string())
        });
    }
}

impl RemoteTable {
    /// Sends `request` for `method`, whose reply is one value.
    fn send(&self, lua: &Lua, method: &str, request: Request) -> mlua::Result<Value> {
        match send(&self.client, method, &request)? {
            client::Reply::Values(values) => to_lua(lua, values.into_iter().next().unwrap_or(Field::Null)),
            client::Reply::Rows(..) => Err(mlua::Error::runtime(format!("{method}: the server sent rows"))),
        }
    }

    fn put(&self, lua: &Lua, method: &str, rows: Value, put: Put) -> mlua::Result<Value> {
        let one = !many(&rows);
        let rows = match one {
            true => {
                let row = from_lua(rows, 0).map_err(|error| mlua::Error::runtime(format!("{method}: {error}")))?;
                vec![row]
            }
            false => incoming(rows)?,
        };
        let table = self.name.clone();
        self.send(lua, method, Request::Put { table, put, one, rows })
    }

    fn key(&self, method: &str, key: Value) -> mlua::Result<Field<'static>> {
        if key.is_function() {
            return Err(mlua::Error::runtime(format!(
                "{method}: a function is for the server to run, e.g. shop:run(function() return {}:{method}(...) end)",
                self.name
            )));
        }
        from_lua(key, 0).map_err(|error| mlua::Error::runtime(format!("{method}: {error}")))
    }
}

impl UserData for RemoteTable {
    /// The methods of `LuaTable` of the same names that need no Lua on the server.
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("get", |lua, this, key: Value| {
            let (table, key) = (this.name.clone(), this.key("get", key)?);
            this.send(lua, "get", Request::Get { table, key })
        });
        methods.add_method("insert", |lua, this, rows: Value| {
            this.put(lua, "insert", rows, Put::Insert)
        });
        methods.add_method("upsert", |lua, this, rows: Value| {
            this.put(lua, "upsert", rows, Put::Upsert)
        });
        methods.add_method("update", |lua, this, (row, changes): (Value, Option<Value>)| {
            if changes.is_some() {
                this.key("update", row)?;
                return Err(mlua::Error::runtime(
                    "update: a filter and changes are for the server to run; see run()",
                ));
            }
            if many(&row) {
                return Err(mlua::Error::runtime("update: expected one row"));
            }
            this.put(lua, "update", row, Put::Update)
        });
        methods.add_method("delete", |lua, this, key: Value| {
            let (table, key) = (this.name.clone(), this.key("delete", key)?);
            this.send(lua, "delete", Request::Delete { table, key })
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("table {}", this.name))
        });
    }
}

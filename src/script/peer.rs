//! hawk's own protocol in Lua: `serve("hawk://:7070"):store("shop", shop)` answers the
//! requests of peers, and `connect("hawk://:7070/shop")` is a peer; see `wire`.
//!
//! Glossary:
//!   offered  a store that a server lets peers use, with the limits of their programs
//!   remote   a store or a table of the server, as its peer sees it
//!   pending  what a method of a pipelined remote gives at once: a reply still to come
//!
//! NOTE: a program from a peer runs in the sandbox of a model's query, whose names here
//! are the store's tables; see `model::Query`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{ensure, Result};
use mlua::{AnyUserData, Function, IntoLua, Lua, MultiValue, Table, UserData, UserDataMethods, Value, Variadic};

use super::database::LuaDatabase;
use super::model::{Limits, Query};
use super::plan::Session;
use super::remote::{plain, RemoteStream};
use super::row::{from_lua, portable, to_lua};
use super::store::{
    failed, handler, incoming, many, own_reader, prepared_list, prepared_values, LuaColumns, LuaStore, LuaTable,
    MIRRORS_NO_READER,
};
use super::stream::Stream;
use crate::blocks::Blocks;
use crate::readers::Shown;
use crate::record::{Layout, Row};
use crate::store::{Put, Store};
use crate::value::Value as Field;
use crate::wire::client::{self, Client};
use crate::wire::follow::{Feed, TRIES};
use crate::wire::mirror::{self, Mirroring, Peer};
use crate::wire::server::{Cancel, Frames, Joined, Reply};
use crate::wire::{Param, Program, Request};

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
    pub store: Arc<Store>,
    mirroring: Option<Arc<Mirroring>>,
    limits: Limits,
    /// The programs run before, by their source, with the bytes of those sources.
    compiled: RefCell<(HashMap<String, Function>, usize)>,
}

/// Why a program failed that was stopped, or went past a limit, on whichever thread it ran.
#[derive(Debug)]
pub(super) struct Limited(String);

impl std::fmt::Display for Limited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Limited {}

/// The bytes of source at which the compiled programs of a store are all dropped.
const MOST_COMPILED: usize = 1 << 20;

impl Offered {
    /// `server:store(name, store, { timeout, memory })`.
    pub fn new(store: &AnyUserData, options: Option<Table>) -> mlua::Result<Offered> {
        let (store, mirroring) = match store.borrow::<LuaStore>() {
            Ok(store) => (store.store.clone(), store.mirroring.clone()),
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
        Ok(Offered {
            mirroring,
            ..Offered::of(store, limits)
        })
    }

    pub fn of(store: Arc<Store>, limits: Limits) -> Offered {
        Offered {
            store,
            mirroring: None,
            limits,
            compiled: RefCell::default(),
        }
    }

    /// Moves the reader `name` to `lsn`, which its follower has handled, or without one,
    /// logs where it is, as its follower has gone.
    pub fn handled(&self, name: &str, lsn: Option<u64>) -> Result<()> {
        match lsn {
            Some(lsn) if self.store.reader(name).is_none_or(|position| position < lsn) => self.store.seek(name, lsn),
            Some(_) => {}
            None => {
                self.store.followed(name, false);
                self.store.save()?;
            }
        }
        Ok(())
    }

    /// What links the store to its primary, if it is a mirror.
    pub fn mirroring(&self) -> Option<&Arc<Mirroring>> {
        self.mirroring.as_ref().filter(|_| self.store.is_mirror())
    }

    /// The store as the threads that read have it, for a server that calls it `name`.
    pub fn shown(&self, name: &str) -> Arc<Shown> {
        Shown::new(name, self.limits.timeout, self.limits.memory)
    }

    fn table(&self, name: &str, session: &Rc<Session>) -> mlua::Result<LuaTable> {
        table(&self.store, name, session)
    }

    /// Runs `request` and writes its reply. What the store does for each commit is left
    /// to a call of `Store::dispatch()`. Only a program stops once `cancel` says so.
    pub fn answer(
        &self,
        lua: &Lua,
        session: &Rc<Session>,
        request: Request,
        cancel: &Arc<Cancel>,
        reply: &mut Frames,
    ) -> Result<()> {
        self.store.undispatched(|| match request {
            Request::Hello { .. } => reply.values(&[]),
            Request::Get { table, key } => get(&self.store, session, &table, key, reply),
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
            Request::Follow {
                reader,
                from,
                once,
                base,
            } => {
                // NOTE: `handled()` takes it back as the connection ends, also when this
                // fails.
                self.store.followed(&reader, true);
                own_reader(&reader)?;
                ensure!(!self.store.is_mirror(), MIRRORS_NO_READER);
                let from = from.or(self.store.reader(&reader).map(|position| position + 1));
                reply.feed(match base.is_empty() {
                    true => self.store.feed(from, once)?,
                    false => self.store.feed_with_base(&base, once)?,
                });
                let cancel = cancel.clone();
                self.store.feeds(&reader, Box::new(move || cancel.cancel()));
                Ok(())
            }
            Request::Reader { name, seek } => {
                own_reader(&name)?;
                if let Some(lsn) = seek {
                    self.store.seek(&name, lsn);
                    self.store.save()?;
                }
                let position = self.store.reader(&name);
                reply.values(&[position.map_or(Field::Null, |lsn| Field::Int(lsn as i64))])
            }
            Request::Mirror { name, claim } => {
                let (answer, base, feed, connection) = self.store.join(&name, claim)?;
                let joined = Joined {
                    tail: self.store.tail()?,
                    name,
                    connection,
                };
                reply.mirror(answer, base, feed, joined);
                Ok(())
            }
            Request::Promise { term } => {
                if let Some(term) = term {
                    self.store.promise(term)?;
                }
                reply.values(&Peer::of(&self.store).values())
            }
            Request::Promote { others, force } => {
                let token = self.mirroring.as_ref().map_or("", |mirroring| &mirroring.homes.token);
                let term = mirror::promote(&self.store, &others, token, force)?;
                reply.values(&[Field::Int(term as i64)])
            }
            Request::Run {
                program,
                params,
                prepare,
                writes,
            } => self.run(lua, session, program, params, (prepare, writes), cancel, reply),
            Request::Settle { id, commit } => {
                let found = match commit {
                    true => self.store.commit_prepared(&id)?,
                    false => self.store.rollback_prepared(&id)?,
                };
                reply.values(&[Field::Bool(found)])
            }
            Request::Prepared => reply.values(&prepared_values(&self.store)),
            Request::Lsn => reply.values(&[Field::Int(self.store.lsn() as i64)]),
        })
    }

    /// `source` compiled for `query`, as an expression if it is one and otherwise as
    /// statements.
    fn compiled(&self, query: &Query, source: String) -> mlua::Result<Function> {
        if let Some(function) = self.compiled.borrow().0.get(&source) {
            function.set_environment(query.session.env().clone())?;
            return Ok(function.clone());
        }
        let function = query
            .load(&format!("return {source}"))
            .or_else(|_| query.load(&source))?;
        let mut compiled = self.compiled.borrow_mut();
        let (programs, bytes) = &mut *compiled;
        *bytes += source.len();
        if *bytes > MOST_COMPILED {
            programs.clear();
            *bytes = source.len();
        }
        programs.insert(source, function.clone());
        Ok(function)
    }

    /// Runs `program` as one transaction, which is prepared as `prepare` if that is given,
    /// and writes what it returns. Its writes fail unless `writes` is set. A stream is run
    /// before the transaction ends, so it sees what the program wrote.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        lua: &Lua,
        session: &Rc<Session>,
        program: Program,
        params: Vec<Param>,
        (prepare, writes): (Option<String>, bool),
        cancel: &Cancel,
        reply: &mut Frames,
    ) -> Result<()> {
        let query = Query::enter(lua, session, self.limits, |session| {
            let declared = self.store.declared().into_iter();
            for table in declared.filter(|table| !crate::store::hidden(&table.name)) {
                let name = table.name.clone();
                session.env().set(name, LuaTable::new(&self.store, table, session))?;
            }
            for table in self.store.column_tables() {
                let name = table.name.clone();
                session.env().set(name, LuaColumns::new(&self.store, table, session))?;
            }
            Ok(())
        })?;
        cancel.stops(query.canceller());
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
        let body = || {
            let function = match program {
                Program::Text(text) => self.compiled(&query, text.to_string())?,
                Program::Function(text, captured) => {
                    let (names, values): (Vec<String>, Vec<Param>) = captured.into_iter().unzip();
                    let locals = match names.is_empty() {
                        true => String::new(),
                        false => format!("local {} = ... ", names.join(", ")),
                    };
                    self.compiled(&query, format!("{locals}return {text}"))?
                        .call::<Function>(given(values)?)?
                }
            };
            let returned = function.call::<MultiValue>(given(params)?)?;
            match returned.front() {
                Some(Value::UserData(data)) if data.is::<Stream>() => {
                    rows(&*data.borrow::<Stream>()?, self.limits.memory, reply)
                }
                _ => {
                    let values = returned
                        .into_iter()
                        .map(|value| from_lua(value, 0))
                        .collect::<Result<Vec<_>>>()?;
                    reply.values(&values)
                }
            }
        };
        let outcome = match (prepare, writes) {
            (Some(id), _) => self.store.prepare(&id, body),
            (None, true) => self.store.transaction(body),
            (None, false) => self.store.reading(|| self.store.transaction(body)),
        };
        outcome.map_err(|error| match crate::schema::invalid(&error) {
            Some(invalid) => anyhow::anyhow!("{invalid}"),
            None if query.over(&error) || error.chain().any(|cause| cause.is::<Limited>()) => {
                anyhow::anyhow!(Limited(query.explained(&error)))
            }
            None => anyhow::anyhow!("{}", query.explained(&error)),
        })
    }
}

fn table(store: &Arc<Store>, name: &str, session: &Rc<Session>) -> mlua::Result<LuaTable> {
    match store.find(name).filter(|_| !crate::store::hidden(name)) {
        Some(table) => Ok(LuaTable::new(store, table, session)),
        None => Err(mlua::Error::runtime(format!(
            "the store has no table called \"{name}\""
        ))),
    }
}

/// Answers with the row of the table `name` whose key is `key`, or null. Runs no Lua, so any
/// thread can call it with a store of its own.
pub(super) fn get(
    store: &Arc<Store>,
    session: &Rc<Session>,
    name: &str,
    key: Field<'static>,
    reply: &mut Frames,
) -> Result<()> {
    let table = table(store, name, session)?;
    let key = table.key_of(key, &table.table.schema.key)?;
    match store.get(&table.table, &key).map_err(failed(&table.table.name))? {
        Some(row) => object(reply, &table, &row),
        None => reply.values(&[Field::Null]),
    }
}

/// Sends `reply`, which says what failed if `outcome` is an error.
pub(super) fn conclude(mut reply: Reply, outcome: Result<()>) {
    if let Err(error) = outcome {
        // The peer's own Lua error says that it is one.
        let message = super::message(&error);
        reply
            .frames
            .fail(message.strip_prefix("runtime error: ").unwrap_or(&message));
    }
    reply.send();
}

/// Answers with `row` of `table` as an object.
fn object(reply: &mut Frames, table: &LuaTable, row: &[Field<'_>]) -> Result<()> {
    let fields = &table.table.schema.fields;
    reply.object(fields.iter().map(|(name, _)| name.as_str()), row)
}

/// Runs `stream` and answers with its rows, which may take up to `most` bytes.
fn rows(stream: &Stream, most: usize, reply: &mut Frames) -> Result<()> {
    let held: Rc<RefCell<(Option<Layout>, Blocks)>> = Rc::default();
    let holding = held.clone();
    let mut count = 0usize;
    stream.each(Rc::new(RefCell::new(move |row: Row<'_>| {
        let (layout, blocks) = &mut *holding.borrow_mut();
        layout.get_or_insert_with(|| row.layout.clone());
        blocks.push(row.record)?;
        count += 1;
        // A look costs as much as adding a row does.
        if count.is_multiple_of(16) && blocks.bytes() > most {
            return Err(anyhow::anyhow!(Limited(format!(
                "the result is larger than the {} that the server lets a program use",
                crate::page::bytes(most)
            ))));
        }
        Ok(())
    })))?;
    let (layout, mut blocks) = held.take();
    blocks.finish()?;
    let layout = layout.unwrap_or_else(|| match stream.columns_known() {
        Some(names) => Layout::named(names),
        None => Layout::in_records(),
    });
    reply.rows(&layout, blocks)
}

/// The store of a peer's program that captured the store it runs on.
struct OfferedStore(Arc<Store>, Rc<Session>);

impl UserData for OfferedStore {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("table", |_, this, name: String| {
            match this.0.find(&name).filter(|_| !crate::store::hidden(&name)) {
                Some(table) => Ok(LuaTable::new(&this.0, table, &this.1)),
                None => Err(mlua::Error::runtime(format!(
                    "table: the store has no table called \"{name}\""
                ))),
            }
        });
    }
}

/// Gives the program `connect()`.
pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>) -> mlua::Result<()> {
    let session = session.clone();
    env.set(
        "connect",
        lua.create_function(move |lua, (url, options): (String, Option<Table>)| {
            if super::client::takes(&url) {
                return super::client::connected(lua, &session, &url, options);
            }
            if crate::database::takes(&url) {
                let database = LuaDatabase::connect(&session, &url, options)?;
                return lua.create_userdata(database);
            }
            let failed = failed("connect");
            let mut timeout = client::TIMEOUT;
            let mut compress = false;
            let rest = lua.create_table()?;
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                match pair? {
                    (name, value) if name == "timeout" => {
                        timeout = crate::server::interval(&value.to_string()?).map_err(&failed)?
                    }
                    (name, Value::Boolean(value)) if name == "compress" => compress = value,
                    (name, _) if name == "compress" => {
                        return Err(mlua::Error::runtime("connect: compress is true or false"))
                    }
                    (name, value) => rest.set(name, value)?,
                }
            }
            let token = token("connect", Some(rest))?.unwrap_or_default();
            let client = Client::connect(&url, &token, timeout, compress).map_err(&failed)?;
            lua.create_userdata(Remote {
                connection: Connection {
                    client: Rc::new(RefCell::new(client)),
                    session: session.clone(),
                    pipelined: false,
                },
            })
        })?,
    )
}

/// What `connect()` gives: the server's store.
struct Remote {
    connection: Connection,
}

/// Whether `object` is a remote store that is pipelined, or none if it is no remote store.
pub(super) fn pipelined(object: &AnyUserData) -> Option<bool> {
    object.borrow::<Remote>().ok().map(|remote| remote.connection.pipelined)
}

/// `remote:table(name)`: the server's table of that name.
pub(super) struct RemoteTable {
    connection: Connection,
    name: String,
}

#[derive(Clone)]
pub(super) struct Connection {
    client: Rc<RefCell<Client>>,
    session: Rc<Session>,
    /// Whether a method gives a `Pending` in place of waiting for its reply.
    pipelined: bool,
}

impl Connection {
    /// Sends `request` for the method called `method`, and gives what the server
    /// replies, or a `Pending`.
    pub(super) fn send(&self, lua: &Lua, method: &'static str, request: &Request) -> mlua::Result<MultiValue> {
        let ticket = self.client.borrow_mut().start(request).map_err(failed(method))?;
        match self.pipelined {
            true => {
                let pending = lua.create_userdata(Pending {
                    connection: self.clone(),
                    method,
                    ticket,
                    outcome: RefCell::new(None),
                })?;
                Ok(MultiValue::from_iter([Value::UserData(pending)]))
            }
            false => self.finish(lua, method, ticket),
        }
    }

    /// What `value`, which the local or argument called `name` holds, is sent as.
    pub(super) fn param(&self, name: &str, value: Value) -> mlua::Result<Param> {
        if let Value::UserData(data) = &value {
            if let Ok(table) = data.borrow::<RemoteTable>() {
                if Rc::ptr_eq(&table.connection.client, &self.client) {
                    return Ok(Param::Table(table.name.clone()));
                }
            }
            if let Ok(remote) = data.borrow::<Remote>() {
                if Rc::ptr_eq(&remote.connection.client, &self.client) {
                    return Ok(Param::Store);
                }
            }
        }
        let kind = value.type_name();
        from_lua(value, 0).map(Param::Value).map_err(|_| {
            mlua::Error::runtime(format!(
                "{name} holds a {kind} that cannot be sent; a function can be written inside the one that is run"
            ))
        })
    }

    /// What the locals that a function reads are sent as.
    pub(super) fn captured(&self, captured: Vec<(String, Value)>) -> mlua::Result<Vec<(String, Param)>> {
        let sent = captured.into_iter().map(|(name, value)| {
            if value.is_table() {
                return Err(mlua::Error::runtime(format!(
                    "the local `{name}` holds a table, which the server could not change here; copy what the \
                     function needs to locals, or give run() the table as an argument"
                )));
            }
            let value = self.param(&format!("the local `{name}`"), value)?;
            Ok((name, value))
        });
        sent.collect()
    }

    /// Whether the two are to the same store over the same connection.
    pub(super) fn same(&self, other: &Connection) -> bool {
        Rc::ptr_eq(&self.client, &other.client)
    }

    /// Sends `request` for `method`, and gives the rows it replies with.
    pub(super) fn stream(&self, method: &str, request: &Request) -> mlua::Result<Stream> {
        match self.client.borrow_mut().send(request).map_err(failed(method))? {
            client::Reply::Rows(layout, rows) => Ok(Stream::held(&self.session, layout, *rows)),
            client::Reply::Values(_) => Err(mlua::Error::runtime(format!("{method}: the server gave no stream"))),
        }
    }

    fn finish(&self, lua: &Lua, method: &str, ticket: u32) -> mlua::Result<MultiValue> {
        let reply = self.client.borrow_mut().finish(ticket).map_err(failed(method))?;
        match reply {
            client::Reply::Values(values) => values.into_iter().map(|value| to_lua(lua, value)).collect(),
            client::Reply::Rows(layout, rows) => {
                let stream = lua.create_userdata(Stream::held(&self.session, layout, *rows))?;
                Ok(MultiValue::from_iter([Value::UserData(stream)]))
            }
        }
    }
}

/// The reply to come to a request of a pipelined remote.
struct Pending {
    connection: Connection,
    method: &'static str,
    ticket: u32,
    /// What `wait()` gave, and gives again.
    outcome: RefCell<Option<mlua::Result<MultiValue>>>,
}

impl UserData for Pending {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `pending:wait()`: what the method would have given, or its failure.
        methods.add_method("wait", |lua, this, ()| {
            if let Some(outcome) = &*this.outcome.borrow() {
                return outcome.clone();
            }
            let outcome = this.connection.finish(lua, this.method, this.ticket);
            *this.outcome.borrow_mut() = Some(outcome.clone());
            outcome
        });
        // `pending:cancel()`: asks the server to stop the request. `wait()` then fails,
        // or gives the reply if the request had run.
        methods.add_method("cancel", |_, this, ()| {
            this.connection.client.borrow_mut().cancel(this.ticket);
            Ok(())
        });
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.outcome.borrow().is_none() {
            // Lua may collect it in the middle of a call that uses the client. Its reply
            // is then kept until the connection is dropped.
            if let Ok(mut client) = self.connection.client.try_borrow_mut() {
                client.forget(self.ticket);
            }
        }
    }
}

impl Remote {
    /// `remote:run(program, ...)`, with `writes`, `remote:transaction(program, ...)`, and with
    /// `prepare`, `remote:prepare(id, program, ...)`.
    fn run(
        &self,
        lua: &Lua,
        (prepare, writes): (Option<String>, bool),
        program: Value,
        arguments: Variadic<Value>,
    ) -> mlua::Result<MultiValue> {
        let method = match (&prepare, writes) {
            (Some(_), _) => "prepare",
            (None, true) => "transaction",
            (None, false) => "run",
        };
        if prepare.as_deref() == Some("") {
            return Err(mlua::Error::runtime("prepare: a prepared transaction needs an id"));
        }
        let program = match program {
            Value::String(text) => Program::Text((&*text.to_str()?).into()),
            Value::Function(function) => {
                let portable = portable(lua, &function)
                    .map_err(|error| mlua::Error::runtime(format!("{method}: {}", plain(&error))))?;
                let captured = self
                    .connection
                    .captured(portable.captured)
                    .map_err(|error| mlua::Error::runtime(format!("{method}: {}", plain(&error))))?;
                Program::Function(portable.text.into(), captured)
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "{method}: expected a function or text, got {}",
                    other.type_name()
                )))
            }
        };
        let params = arguments
            .into_iter()
            .enumerate()
            .map(|(at, value)| {
                self.connection
                    .param(&format!("argument {}", at + 1), value)
                    .map_err(|error| mlua::Error::runtime(format!("{method}: {}", plain(&error))))
            })
            .collect::<mlua::Result<_>>()?;
        let request = Request::Run {
            writes: writes || prepare.is_some(),
            program,
            params,
            prepare,
        };
        self.connection.send(lua, method, &request)
    }
}

impl UserData for Remote {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `remote:table("orders")`: the server's table, which is looked for when it is
        // used.
        methods.add_method("table", |_, this, name: String| {
            Ok(RemoteTable {
                connection: this.connection.clone(),
                name,
            })
        });
        // `remote:run(function(lo) return orders:rows():where |id >= lo| end, 5)`: runs
        // the function on the server as one transaction that only reads, and gives what it
        // returns. A stream comes back whole, as a stream of this program. The locals the
        // function reads are sent with it, and it sees the store's tables by name. Text runs
        // as a program, with the arguments as `...`.
        methods.add_method("run", |lua, this, (program, arguments): (Value, Variadic<Value>)| {
            this.run(lua, (None, false), program, arguments)
        });
        // `remote:transaction(fn, ...)`: as `run()`, but the function may write. A mirror
        // sends it on to its primary.
        methods.add_method(
            "transaction",
            |lua, this, (program, arguments): (Value, Variadic<Value>)| this.run(lua, (None, true), program, arguments),
        );
        // `remote:prepare(id, fn, ...)`: as `transaction()`, but what the function writes is
        // not seen until `remote:commit(id)`. These and `remote:rollback(id)` and `remote:prepared()`
        // do on the server what those of a store do.
        methods.add_method(
            "prepare",
            |lua, this, (id, program, arguments): (String, Value, Variadic<Value>)| {
                this.run(lua, (Some(id), true), program, arguments)
            },
        );
        for (method, commit) in [("commit", true), ("rollback", false)] {
            methods.add_method(method, move |lua, this, id: String| {
                this.connection.send(lua, method, &Request::Settle { id, commit })
            });
        }
        methods.add_method("prepared", |lua, this, ()| {
            let reply = this.connection.client.borrow_mut().send(&Request::Prepared);
            match reply.map_err(failed("prepared"))? {
                client::Reply::Values(values) => prepared_list(lua, values),
                client::Reply::Rows(..) => Err(mlua::Error::runtime("prepared: the server gave a stream")),
            }
        });
        // `remote:pipelined()`: the store over the same connection, whose methods and
        // those of its tables each give a `Pending` without waiting for the server.
        methods.add_method("pipelined", |_, this, ()| {
            Ok(Remote {
                connection: Connection {
                    pipelined: true,
                    ..this.connection.clone()
                },
            })
        });
        // `remote:wait()`: waits for every reply still to come, and fails with the first
        // failure since it was last called that no `pending:wait()` gave.
        methods.add_method("wait", |_, this, ()| {
            let settled = this.connection.client.borrow_mut().settle();
            settled.map_err(failed("wait"))
        });
        // `remote:status()`: what `shop:status()` gives on the server, but for its connection.
        methods.add_method("status", |lua, this, ()| {
            let peer = Peer::ask(&mut this.connection.client.borrow_mut(), None).map_err(failed("status"))?;
            super::mirror::described(lua, &peer)
        });
        // `remote:promote { others = { ... } }`: promotes the server's mirror, as
        // `shop:promote()` does there.
        methods.add_method("promote", |lua, this, options: Option<Table>| {
            let (others, force) = super::mirror::promotion(options)?;
            this.connection
                .send(lua, "promote", &Request::Promote { others, force })
        });
        // `remote:reader(name)`: the reader `name`, whose position the server's store keeps;
        // see `RemoteReader`.
        methods.add_method("reader", |_, this, name: String| {
            own_reader(&name)?;
            Ok(RemoteReader {
                connection: this.connection.clone(),
                name,
            })
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(this.connection.client.borrow().url().to_string())
        });
    }
}

/// `remote:reader(name)`: a reader of the server's log, as `LuaReader` is of a store's.
struct RemoteReader {
    connection: Connection,
    name: String,
}

impl RemoteReader {
    /// `reader:follow(fn, { live = false })`: gives `handle` each transaction from the
    /// reader's position to the last commit.
    fn caught_up(&self, mut feed: Feed, handle: crate::store::Handler) -> mlua::Result<()> {
        let failed = failed("follow");
        let mut position = None;
        let outcome = (|| {
            while let Some(txs) = crate::server::wait(feed.transactions())? {
                for tx in txs {
                    if !tx.changes.is_empty() {
                        handle(&tx)?;
                    }
                    position = Some(tx.lsn);
                }
            }
            Ok(())
        })();
        if let Some(lsn) = position {
            let seek = Request::Reader {
                name: self.name.clone(),
                seek: Some(lsn),
            };
            self.connection.client.borrow_mut().send(&seek).map_err(&failed)?;
        }
        outcome.map_err(failed)
    }
}

impl UserData for RemoteReader {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `reader:follow(function(tx) ... end)`: calls the function with each transaction
        // after the reader's position, then with each later commit, while the program
        // runs, as a timer does. One may come again, so the function must be idempotent.
        // With `{ live = false }`, it ends with the last commit there is, and returns.
        // With `{ tries = 3 }`, it stops once the function has failed three times in a row
        // on one transaction.
        methods.add_method("follow", |lua, this, (function, options): (Function, Option<Table>)| {
            super::parts::alone("follow")?;
            let (mut live, mut tries) = (true, TRIES);
            let mut into = super::followed::Target::default();
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                let (name, value) = pair?;
                if into.take(&name, &value)? {
                    continue;
                }
                match (name, value) {
                    (name, Value::Boolean(value)) if name == "live" => live = value,
                    (name, Value::Integer(value)) if name == "tries" && (1..=u32::MAX as i64).contains(&value) => {
                        tries = value as u32;
                    }
                    (name, _) if name == "tries" => {
                        return Err(mlua::Error::runtime("follow: tries is a whole number from 1"));
                    }
                    (name, _) if name == "live" => {
                        return Err(mlua::Error::runtime("follow: live is true or false"));
                    }
                    (name, _) => {
                        return Err(mlua::Error::runtime(format!(
                            "follow: no option is called \"{name}\"; there are live, tries, into and tables"
                        )));
                    }
                }
            }
            into.check()?;
            let failed = failed("follow");
            let mut handle = handler(lua, &this.connection.session, None, function);
            let position = match &into.store {
                Some(target) => super::followed::position(target, &this.name).map_err(&failed)?,
                None => None,
            };
            let from = position.as_ref().map(|position| position.lsn + 1);
            let base = match (&into.store, &position) {
                (Some(_), None) => into.tables.clone(),
                _ => Vec::new(),
            };
            let client = this.connection.client.borrow().again();
            let open = |client| crate::server::wait(Feed::open(client, &this.name, from, base, !live));
            let feed = client.and_then(open).map_err(&failed)?;
            if let Some(target) = &into.store {
                // The id of the store is known once its feed has begun.
                if let Some(position) = &position {
                    position.of(&this.name, feed.store()).map_err(&failed)?;
                }
                handle = super::followed::handler(handle, target.clone(), this.name.clone(), feed.store());
            }
            match live {
                true => super::serve::follow(lua, feed, handle, tries)?.into_lua(lua),
                false => this.caught_up(feed, handle).map(|()| Value::Nil),
            }
        });
        // `reader:lsn()`: the LSN of the last transaction the reader has handled, or nil.
        methods.add_method("lsn", |_, this, ()| this.position("lsn", None));
        methods.add_method("seek", |_, this, lsn: u64| this.position("seek", Some(lsn)).map(|_| ()));
    }
}

impl RemoteReader {
    fn position(&self, method: &str, seek: Option<u64>) -> mlua::Result<Option<i64>> {
        let name = self.name.clone();
        let request = Request::Reader { name, seek };
        let reply = self.connection.client.borrow_mut().send(&request);
        Ok(match reply.map_err(failed(method))? {
            client::Reply::Values(values) => match values.first() {
                Some(Field::Int(lsn)) => Some(*lsn),
                _ => None,
            },
            client::Reply::Rows(..) => None,
        })
    }
}

impl RemoteTable {
    fn put(&self, lua: &Lua, method: &'static str, rows: Value, put: Put) -> mlua::Result<MultiValue> {
        let one = !many(&rows);
        let rows = match one {
            true => {
                let row = from_lua(rows, 0).map_err(|error| mlua::Error::runtime(format!("{method}: {error}")))?;
                vec![row]
            }
            false => incoming(rows)?,
        };
        let table = self.name.clone();
        self.connection
            .send(lua, method, &Request::Put { table, put, one, rows })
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
        // `remote:rows([options])`: a stream whose steps the server runs; see `remote`.
        methods.add_method("rows", |lua, this, options: Option<Table>| {
            RemoteStream::new(lua, &this.connection, &this.name, options)
        });
        methods.add_method("get", |lua, this, key: Value| {
            let (table, key) = (this.name.clone(), this.key("get", key)?);
            this.connection.send(lua, "get", &Request::Get { table, key })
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
            this.connection.send(lua, "delete", &Request::Delete { table, key })
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("table {}", this.name))
        });
    }
}

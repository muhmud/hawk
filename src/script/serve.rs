//! `serve()`, `every()` and `response()`, and the loop that answers their events once the program has
//! run. A program that calls either stays up until Ctrl-C or SIGTERM.
//!
//! Glossary:
//!   route    a method and a path pattern with the function that answers it, e.g.
//!            `GET /orders/{customer}`
//!   param    the part of a path that a `{name}` of its route matched, e.g. `ann`
//!   handler  the function of a route, which is passed the request as `req`
//!   timer    a function that `every()` runs at an interval; see `server::every()`
//!   model    streams that clients query with hawk, added by `server:model()`; see
//!            `model`
//!   mcp      a model that AI assistants query over MCP, added by `server:mcp()`;
//!            see `mcp`
//!
//! NOTE: handlers and timers run on the thread that runs the program, one at a time,
//! with the program's session. Outputs they register with `write()` run when they end.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::store::log::Syncing;
use crate::store::mirror::{self, Seen};
use crate::store::{shared, Store};
use crate::wire::follow::{Control, Feed, Followed, Outcome, State, What};
use crate::wire::mirror::{Kept, Mirrored, Mirroring};
use crate::wire::server::Position;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};

use super::model::Model;
use super::plan::Session;
use super::row;
use super::stream::Stream;
use crate::format::{Format, Look};
use crate::http::{self, Reply};
use crate::io::{Input, Output};
use crate::readers;
use crate::server::{self, Event};

/// What the program serves: kept as the Lua state's app data.
#[derive(Default)]
struct Serving {
    servers: Vec<Vec<Route>>,
    /// The origins each server lets browsers read its responses from; see `Cors`.
    cors: Vec<Option<Cors>>,
    /// The function of each timer, the flag that a tick of it waits or runs, and whether it
    /// is stopped.
    timers: Vec<(Function, Arc<AtomicBool>, Arc<AtomicBool>)>,
    /// The handlers of the stores that the program follows.
    followers: Vec<(crate::store::Handler, Arc<Control>)>,
    /// The mirrors that the program keeps.
    mirrors: Vec<(Arc<Store>, Arc<Mirroring>)>,
    /// The servers of hawk's own protocol, by number; see `peer`.
    peers: std::collections::HashMap<usize, super::peer::Serving>,
    /// The servers of SQL, by number; see `sql`.
    databases: std::collections::HashMap<usize, super::sql::Serving>,
    /// The address each server was given, while it serves, by which `serve()` finds
    /// it again, e.g. `http://:8080`.
    addresses: Vec<Option<String>>,
    /// Set in the REPL that reads lines, which cannot serve.
    refused: bool,
    /// Where notes go when not to standard error; see `embed()`.
    notes: Option<Rc<dyn Fn(Note)>>,
}

/// Something serving has to say.
pub(super) enum Note {
    /// Where a new server listens, e.g. `hawk: serving http://127.0.0.1:8080`.
    Serving(String),
    /// The access-log line of a request answered.
    Answered(String),
    /// A request or timer that failed, and why.
    Failed(String),
}

/// Gives `note` to the program's sink of notes, or writes it to standard error.
fn note(serving: &Shared, note: Note) {
    let sink = serving.borrow().notes.clone();
    match (sink, note) {
        (Some(sink), note) => sink(note),
        (None, Note::Serving(text) | Note::Answered(text) | Note::Failed(text)) => eprintln!("{text}"),
    }
}

/// Sends the notes of serving to `sink`, for the full-screen REPL, which serves
/// between its entries; see `between()`.
pub(super) fn embed(lua: &Lua, sink: impl Fn(Note) + 'static) {
    serving(lua).borrow_mut().notes = Some(Rc::new(sink));
}

/// Adds `route` to `routes`, in place of one of the same method and path, so that a
/// route defined again, as in the REPL, takes effect.
fn add(routes: &mut Vec<Route>, route: Route) {
    match routes
        .iter_mut()
        .find(|known| known.method == route.method && known.pattern == route.pattern)
    {
        Some(known) => *known = route,
        None => routes.push(route),
    }
}

struct Route {
    method: &'static str,
    pattern: Vec<Part>,
    handler: Handler,
    about: About,
}

/// What a route serves, as `server:openapi()` describes it.
#[derive(Clone)]
enum About {
    Function,
    /// A route of `server:crud()`, whose path has the key if it is `keyed`.
    Crud {
        name: String,
        schema: Arc<crate::schema::Schema>,
        keyed: bool,
    },
    Query,
    /// The pages of a model's streams, which the last param names.
    Page(Vec<String>),
    OpenApi,
    /// A page for a person, which the OpenAPI document leaves out.
    Html,
    /// An MCP endpoint, which the OpenAPI document leaves out.
    Mcp,
}

/// The origins a server lets browsers read its responses from: any, as
/// `{ cors = "*" }` gives, or those listed.
#[derive(Clone)]
enum Cors {
    Any,
    Origins(Vec<String>),
}

/// What answers a route: a function of the program, or a model, which runs the query
/// sent as the body or pages the stream that the last param of the path names.
#[derive(Clone)]
enum Handler {
    Function(Function),
    Query(Rc<Model>),
    Page(Rc<Model>),
    /// A model that `server:mcp()` serves over MCP.
    Mcp(Rc<Model>),
    /// A page for a person, as `server:docs()` and `server:console()` serve.
    Html(Rc<String>),
    /// The OpenAPI document of the server whose number it is.
    OpenApi {
        server: usize,
        title: String,
        version: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Param(String),
}

type Shared = Rc<RefCell<Serving>>;

fn serving(lua: &Lua) -> Shared {
    lua.app_data_ref::<Shared>().expect("serve::define() has run").clone()
}

/// Gives the program `serve()`, `every()` and `response()`.
pub(super) fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    lua.set_app_data::<Shared>(Rc::default());
    env.set(
        "serve",
        lua.create_function(|lua, (address, options): (String, Option<Table>)| {
            if address.starts_with("hawk://") {
                return serve_peers(lua, address, options);
            }
            if address.starts_with("postgres://") || address.starts_with("postgresql://") {
                return serve_sql(lua, address, options);
            }
            let failed = |message: &str| mlua::Error::runtime(format!("serve: {message}"));
            let mut cors = None;
            for pair in options
                .iter()
                .flat_map(|options| options.pairs::<String, Value>().collect::<Vec<_>>())
            {
                let (name, value) = pair?;
                cors = match (name.as_str(), value) {
                    ("cors", Value::String(any)) if any.to_str()? == "*" => Some(Cors::Any),
                    ("cors", Value::Table(origins)) => Some(Cors::Origins(
                        origins.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                    )),
                    ("cors", _) => return Err(failed("cors is \"*\" or a list of origins")),
                    (name, _) => return Err(failed(&format!("no option is called \"{name}\""))),
                };
            }
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            if let Some(number) = known(&serving, &address)? {
                serving.cors[number] = cors;
                return lua.create_userdata(Server(number));
            }
            let number = serving.servers.len();
            let local =
                http::listen(number, &address).map_err(|error| mlua::Error::runtime(format!("serve: {error:#}")))?;
            added(&mut serving, address, cors);
            drop(serving);
            note(
                &self::serving(lua),
                Note::Serving(format!("hawk: serving http://{local}")),
            );
            lua.create_userdata(Server(number))
        })?,
    )?;
    env.set(
        "mcp",
        lua.create_function(|lua, (streams, options): (Table, Option<Table>)| {
            let failed = |message: String| mlua::Error::runtime(format!("mcp: {message}"));
            let model = Rc::new(Model::new(streams, options)?);
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            if serving.refused {
                return Err(failed(
                    "only the full-screen REPL serves; run the program with -f".to_string(),
                ));
            }
            if serving.addresses.iter().any(|known| known.as_deref() == Some(STDIO)) {
                return Err(failed("standard input serves one MCP model".to_string()));
            }
            let number = serving.servers.len();
            http::stdio(number, "/").map_err(|error| failed(format!("{error:#}")))?;
            serving.servers.push(vec![Route {
                method: "POST",
                pattern: Vec::new(),
                handler: Handler::Mcp(model),
                about: About::Mcp,
            }]);
            serving.cors.push(None);
            serving.addresses.push(Some(STDIO.to_string()));
            drop(serving);
            note(
                &self::serving(lua),
                Note::Serving("hawk: serving MCP on standard input".to_string()),
            );
            Ok(())
        })?,
    )?;
    env.set(
        "every",
        lua.create_function(|lua, (interval, function): (Value, Function)| {
            let interval = match &interval {
                Value::Integer(seconds) => server::interval(&seconds.to_string()),
                Value::Number(seconds) => server::interval(&seconds.to_string()),
                Value::String(text) => server::interval(&text.to_str()?),
                other => Err(anyhow::anyhow!(
                    "an interval is text such as \"5m\", not {}",
                    other.type_name()
                )),
            }
            .map_err(|error| mlua::Error::runtime(format!("every: {error}")))?;
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            if serving.refused {
                return Err(mlua::Error::runtime(
                    "every: only the full-screen REPL runs timers; run the program with -f",
                ));
            }
            let stopped = Arc::new(AtomicBool::new(false));
            let (pending, timer) = server::every(serving.timers.len(), interval);
            serving.timers.push((function, pending, stopped.clone()));
            Ok(Timer(stopped, timer))
        })?,
    )?;
    env.set(
        "response",
        lua.create_function(|_, options: Table| Response::new(options))?,
    )
}

/// The number of the server at `address`, if it is served already. Fails where nothing
/// can be served.
fn known(serving: &Serving, address: &str) -> mlua::Result<Option<usize>> {
    if serving.refused {
        return Err(mlua::Error::runtime(
            "serve: only the full-screen REPL serves; run the program with -f",
        ));
    }
    let mut addresses = serving.addresses.iter();
    Ok(addresses.position(|known| known.as_deref() == Some(address)))
}

/// Adds a server at `address`, which has no routes yet, under the next number.
fn added(serving: &mut Serving, address: String, cors: Option<Cors>) {
    serving.servers.push(Vec::new());
    serving.cors.push(cors);
    // An address with port 0 asks for any free port, so a server is never found again by
    // it.
    let any = address.trim_end_matches('/').ends_with(":0");
    serving.addresses.push((!any).then_some(address));
}

/// `serve("hawk://:7070", { token = "..." })`, whose stores other hawks use; see `peer`.
fn serve_peers(lua: &Lua, address: String, options: Option<Table>) -> mlua::Result<AnyUserData> {
    let token = super::peer::token("serve", options)?;
    let shared = serving(lua);
    let mut serving = shared.borrow_mut();
    if let Some(number) = known(&serving, &address)? {
        let peers = serving.peers.get(&number).expect("a hawk:// address is of peers");
        *peers.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = token;
        return lua.create_userdata(Peers(number));
    }
    let number = serving.servers.len();
    let peers = super::peer::Serving::new(token);
    let local = crate::wire::server::listen(number, &address, peers.token.clone())
        .map_err(|error| mlua::Error::runtime(format!("serve: {error:#}")))?;
    serving.peers.insert(number, peers);
    added(&mut serving, address, None);
    drop(serving);
    note(&shared, Note::Serving(format!("hawk: serving hawk://{local}")));
    lua.create_userdata(Peers(number))
}

/// The server that `serve()` gives for a `hawk://` address.
struct Peers(usize);

impl UserData for Peers {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `server:store("shop", shop, { timeout = "5s", memory = "64MB" })` lets peers use
        // `shop` as `hawk://host:port/shop`, with limits on each program they run.
        methods.add_function(
            "store",
            |lua, (this, name, store, options): (AnyUserData, String, AnyUserData, Option<Table>)| {
                let number = this.borrow::<Peers>()?.0;
                let offered = super::peer::Offered::new(&store, options)?;
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                if let Some(peers) = serving.peers.get_mut(&number) {
                    super::reading::start();
                    readers::show(number, offered.store.clone(), offered.shown(&name));
                    peers.stores.insert(name, Rc::new(offered));
                }
                Ok(this)
            },
        );
        // `server:stop()` frees the server's address. Connections it took go on, and have
        // no store.
        methods.add_function("stop", |lua, this: AnyUserData| {
            let number = this.borrow::<Peers>()?.0;
            http::close(number);
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            serving.addresses[number] = None;
            if let Some(peers) = serving.peers.get_mut(&number) {
                readers::hide(number);
                peers.stores.clear();
            }
            Ok(())
        });
    }
}

/// `serve("postgres://:5432", { token = "..." })`, whose stores clients of PostgreSQL use;
/// see `sql`.
fn serve_sql(lua: &Lua, address: String, options: Option<Table>) -> mlua::Result<AnyUserData> {
    let token = super::peer::token("serve", options)?;
    let shared = serving(lua);
    let mut serving = shared.borrow_mut();
    if let Some(number) = known(&serving, &address)? {
        let databases = serving.databases.get(&number).expect("a postgres:// address is of SQL");
        *databases.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = token;
        return lua.create_userdata(Databases(number));
    }
    let number = serving.servers.len();
    let databases = super::sql::Serving::new(token);
    let local = crate::sql::server::listen(number, &address, databases.token.clone())
        .map_err(|error| mlua::Error::runtime(format!("serve: {error:#}")))?;
    serving.databases.insert(number, databases);
    added(&mut serving, address, None);
    drop(serving);
    note(&shared, Note::Serving(format!("hawk: serving postgres://{local}")));
    lua.create_userdata(Databases(number))
}

/// The server that `serve()` gives for a `postgres://` address.
struct Databases(usize);

impl UserData for Databases {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `server:store("shop", shop, { timeout = "5s", memory = "64MB" })` lets clients use
        // `shop` as the database `shop`, with limits on what each batch of theirs may take.
        methods.add_function(
            "store",
            |lua, (this, name, store, options): (AnyUserData, String, AnyUserData, Option<Table>)| {
                let number = this.borrow::<Databases>()?.0;
                let offered = super::sql::Offered::new(&name, &store, options)?;
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                if let Some(databases) = serving.databases.get_mut(&number) {
                    super::reading::start();
                    readers::show(number, offered.store.clone(), offered.shown.clone());
                    databases.stores.insert(name, Rc::new(offered));
                }
                Ok(this)
            },
        );
        // `server:stop()` frees the server's address. Connections it took go on, and have
        // no store.
        methods.add_function("stop", |lua, this: AnyUserData| {
            let number = this.borrow::<Databases>()?.0;
            http::close(number);
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            serving.addresses[number] = None;
            if let Some(databases) = serving.databases.get_mut(&number) {
                readers::hide(number);
                databases.stores.clear();
            }
            Ok(())
        });
    }
}

/// What `every()` gives: `timer:stop()` ends the timer.
pub(super) struct Timer(Arc<AtomicBool>, tokio::task::AbortHandle);

impl UserData for Timer {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("stop", |_, this, ()| {
            this.0.store(true, Ordering::SeqCst);
            this.1.abort();
            Ok(())
        });
    }
}

/// What `follow()` gives for a store of another hawk: `follower:stop()` ends it, and
/// `follower:status()` is a table of its `state`, the `lsn` it has handled, how far that is
/// behind as `lag`, its `failures` in a row, and the last `error`.
pub(super) struct Follower(Arc<Control>);

impl UserData for Follower {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("stop", |_, this, ()| {
            this.0.stop();
            Ok(())
        });
        methods.add_method("status", |lua, this, ()| {
            let status = this.0.status();
            let table = lua.create_table()?;
            table.set("state", status.state.name())?;
            table.set("lsn", status.lsn)?;
            table.set("lag", status.lsn.map(|lsn| status.end.saturating_sub(lsn)))?;
            table.set("failures", status.failures)?;
            table.set("error", status.error)?;
            Ok(table)
        });
    }
}

/// Fails if the program cannot stay up to do what the function called `function` asks.
pub(super) fn served(lua: &Lua, function: &str) -> mlua::Result<()> {
    match serving(lua).borrow().refused {
        true => Err(mlua::Error::runtime(format!(
            "{function}: only the full-screen REPL stays up for it; give {{ live = false }}, or run the program with -f"
        ))),
        false => Ok(()),
    }
}

/// Keeps `store`, a mirror in `directory`, linked to its primary while the program runs.
pub(super) fn mirror(lua: &Lua, store: &Arc<Store>, mirroring: Arc<Mirroring>, directory: std::path::PathBuf) {
    let serving = serving(lua);
    let mut serving = serving.borrow_mut();
    crate::wire::mirror::start(serving.mirrors.len(), mirroring.clone(), directory);
    serving.mirrors.push((store.clone(), mirroring));
}

/// Makes `serve()` and `every()` fail, for the REPL that reads lines.
pub(super) fn refuse(lua: &Lua) {
    serving(lua).borrow_mut().refused = true;
}

/// The Lua object that `serve()` gives, whose methods add routes, e.g.
/// `server:get("/orders/{customer}", function(req) ... end)`. Each gives the server
/// back, so that calls can be chained.
struct Server(usize);

impl UserData for Server {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            methods.add_function(
                method.to_ascii_lowercase(),
                move |lua, (this, path, handler): (AnyUserData, String, Function)| {
                    let number = this.borrow::<Server>()?.0;
                    let pattern = pattern(&path)
                        .map_err(|error| mlua::Error::runtime(format!("{}: {error}", method.to_ascii_lowercase())))?;
                    add(
                        &mut serving(lua).borrow_mut().servers[number],
                        Route {
                            method,
                            pattern,
                            handler: Handler::Function(handler),
                            about: About::Function,
                        },
                    );
                    Ok(this)
                },
            );
        }
        // `server:crud(path, table, { only = { "get", ... } })` serves the rows of a
        // store's table; see `crud`.
        methods.add_function(
            "crud",
            |lua, (this, path, table, options): (AnyUserData, String, AnyUserData, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("crud: {error}"));
                let base = pattern(&path).map_err(failed)?;
                if base.iter().any(|part| matches!(part, Part::Param(_))) {
                    return Err(failed(format!(
                        "the path of a table has no {{name}}, unlike \"{path}\""
                    )));
                }
                let mut only: Option<Vec<String>> = None;
                for pair in options
                    .into_iter()
                    .flat_map(|options| options.pairs::<String, Value>().collect::<Vec<_>>())
                {
                    let (name, value) = pair?;
                    match (name.as_str(), value) {
                        ("only", Value::Table(methods)) => {
                            let methods: Vec<String> =
                                methods.sequence_values::<String>().collect::<mlua::Result<_>>()?;
                            if let Some(unknown) = methods
                                .iter()
                                .find(|method| !["get", "post", "put", "patch", "delete"].contains(&method.as_str()))
                            {
                                return Err(failed(format!(
                                    "only takes get, post, put, patch and delete, not \"{unknown}\""
                                )));
                            }
                            only = Some(methods);
                        }
                        (name, _) => return Err(failed(format!("no option is called \"{name}\""))),
                    }
                }
                let crud = super::crud::routes(lua, &table, &path)?;
                let mut keyed = base.clone();
                keyed.extend(crud.key.iter().cloned().map(Part::Param));
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                for (method, by_key, handler) in crud.routes {
                    if only
                        .as_ref()
                        .is_some_and(|only| !only.contains(&method.to_ascii_lowercase()))
                    {
                        continue;
                    }
                    add(
                        &mut serving.servers[number],
                        Route {
                            method,
                            pattern: if by_key { keyed.clone() } else { base.clone() },
                            handler: Handler::Function(handler),
                            about: About::Crud {
                                name: crud.name.clone(),
                                schema: crud.schema.clone(),
                                keyed: by_key,
                            },
                        },
                    );
                }
                Ok(this)
            },
        );
        // `server:openapi(path, { title, version })` serves an OpenAPI document of the
        // server's routes; see `openapi()`.
        methods.add_function(
            "openapi",
            |lua, (this, path, options): (AnyUserData, String, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("openapi: {error}"));
                let pattern = pattern(&path).map_err(failed)?;
                let mut title = "hawk".to_string();
                let mut version = "1".to_string();
                for pair in options
                    .into_iter()
                    .flat_map(|options| options.pairs::<String, String>().collect::<Vec<_>>())
                {
                    let (name, value) = pair?;
                    match name.as_str() {
                        "title" => title = value,
                        "version" => version = value,
                        name => return Err(failed(format!("no option is called \"{name}\""))),
                    }
                }
                add(
                    &mut serving(lua).borrow_mut().servers[number],
                    Route {
                        method: "GET",
                        pattern,
                        handler: Handler::OpenApi {
                            server: number,
                            title,
                            version,
                        },
                        about: About::OpenApi,
                    },
                );
                Ok(this)
            },
        );
        // `server:docs(path, { title, script })` serves Scalar's API reference of the
        // server's OpenAPI document, its script from `SCALAR` unless `script` says.
        // NOTE: the configuration turns off what Scalar would send to its own services:
        // telemetry, its AI agent and MCP, and its developer tools.
        methods.add_function(
            "docs",
            |lua, (this, path, options): (AnyUserData, String, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("docs: {error}"));
                let pattern = pattern(&path).map_err(failed)?;
                let mut title = "API".to_string();
                let mut script = SCALAR.to_string();
                for pair in options
                    .into_iter()
                    .flat_map(|options| options.pairs::<String, String>().collect::<Vec<_>>())
                {
                    let (name, value) = pair?;
                    match name.as_str() {
                        "title" => title = value,
                        "script" => script = value,
                        name => return Err(failed(format!("no option is called \"{name}\""))),
                    }
                }
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                let document = serving.servers[number]
                    .iter()
                    .find(|route| matches!(route.about, About::OpenApi))
                    .map(|route| shown(&route.pattern))
                    .ok_or_else(|| {
                        failed("the server has no OpenAPI document; call api:openapi(path) first".to_string())
                    })?;
                let page = DOCS
                    .replace("{{TITLE}}", &escaped(&title))
                    .replace("{{SCRIPT}}", &escaped(&script))
                    .replace(
                        "{{CONFIG}}",
                        &embedded(&serde_json::json!({
                            "url": document,
                            "showDeveloperTools": "never",
                            "telemetry": false,
                            "agent": { "disabled": true },
                            "mcp": { "disabled": true },
                        })),
                    );
                add(
                    &mut serving.servers[number],
                    Route {
                        method: "GET",
                        pattern,
                        handler: Handler::Html(Rc::new(page)),
                        about: About::Html,
                    },
                );
                Ok(this)
            },
        );
        // `server:console(path, { model })` serves a page that runs queries of a model
        // of the server; see `console.html`.
        methods.add_function(
            "console",
            |lua, (this, path, options): (AnyUserData, String, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("console: {error}"));
                let pattern = pattern(&path).map_err(failed)?;
                let mut wanted = None;
                for pair in options
                    .into_iter()
                    .flat_map(|options| options.pairs::<String, String>().collect::<Vec<_>>())
                {
                    let (name, value) = pair?;
                    match name.as_str() {
                        "model" => wanted = Some(value),
                        name => return Err(failed(format!("no option is called \"{name}\""))),
                    }
                }
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                let models: Vec<(String, Vec<String>)> = serving.servers[number]
                    .iter()
                    .filter_map(|route| match &route.handler {
                        Handler::Query(model) => Some((shown(&route.pattern), model.names())),
                        _ => None,
                    })
                    .collect();
                let (model, streams) = match (wanted, models.len()) {
                    (Some(wanted), _) => models
                        .into_iter()
                        .find(|(known, _)| known.trim_end_matches('/') == wanted.trim_end_matches('/'))
                        .ok_or_else(|| failed(format!("the server has no model at \"{wanted}\"")))?,
                    (None, 1) => models.into_iter().next().expect("there is one"),
                    (None, 0) => {
                        return Err(failed(
                            "the server has no model; call api:model(path, streams) first".to_string(),
                        ))
                    }
                    (None, _) => {
                        return Err(failed(
                            "the server has more than one model; name one, e.g. { model = \"/data\" }".to_string(),
                        ))
                    }
                };
                let page = CONSOLE.replace(
                    "{{CONFIG}}",
                    &embedded(&serde_json::json!({ "model": model, "streams": streams })),
                );
                add(
                    &mut serving.servers[number],
                    Route {
                        method: "GET",
                        pattern,
                        handler: Handler::Html(Rc::new(page)),
                        about: About::Html,
                    },
                );
                Ok(this)
            },
        );
        // `server:stop()` frees the server's address and drops its routes. Connections
        // it took go on, and get 404.
        methods.add_function("stop", |lua, this: AnyUserData| {
            let number = this.borrow::<Server>()?.0;
            http::close(number);
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            serving.servers[number].clear();
            serving.addresses[number] = None;
            Ok(())
        });
        methods.add_function(
            "mcp",
            |lua, (this, path, streams, options): (AnyUserData, String, Table, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("mcp: {error}"));
                let pattern = pattern(&path).map_err(failed)?;
                if pattern.iter().any(|part| matches!(part, Part::Param(_))) {
                    return Err(failed(format!("an MCP path has no {{name}}, unlike \"{path}\"")));
                }
                let model = Rc::new(Model::new(streams, options)?);
                let serving = serving(lua);
                let routes = &mut serving.borrow_mut().servers[number];
                add(
                    routes,
                    Route {
                        method: "POST",
                        pattern,
                        handler: Handler::Mcp(model),
                        about: About::Mcp,
                    },
                );
                Ok(this)
            },
        );
        methods.add_function(
            "model",
            |lua, (this, path, streams, options): (AnyUserData, String, Table, Option<Table>)| {
                let number = this.borrow::<Server>()?.0;
                let failed = |error: String| mlua::Error::runtime(format!("model: {error}"));
                let queried = pattern(&path).map_err(failed)?;
                if queried.iter().any(|part| matches!(part, Part::Param(_))) {
                    return Err(failed(format!("a model's path has no {{name}}, unlike \"{path}\"")));
                }
                let model = Rc::new(Model::new(streams, options)?);
                let mut paged = queried.clone();
                paged.push(Part::Param("stream".to_string()));
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                let routes = &mut serving.servers[number];
                add(
                    routes,
                    Route {
                        method: "POST",
                        pattern: queried,
                        handler: Handler::Query(model.clone()),
                        about: About::Query,
                    },
                );
                add(
                    routes,
                    Route {
                        method: "GET",
                        pattern: paged,
                        about: About::Page(model.names()),
                        handler: Handler::Page(model),
                    },
                );
                Ok(this)
            },
        );
    }
}

/// A response of `status` with `body`, as `response()` makes it.
pub(super) fn respond(lua: &Lua, status: u16, headers: Vec<(String, String)>, body: Value) -> mlua::Result<Value> {
    let response = Response { status, headers, body };
    Ok(Value::UserData(lua.create_userdata(response)?))
}

/// A response of `status` with an error body; see `http::error_body()`.
pub(super) fn refused(lua: &Lua, status: u16, message: &str) -> mlua::Result<Value> {
    let response = Response {
        status,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: Value::String(lua.create_string(http::error_body(status, message, None, None))?),
    };
    Ok(Value::UserData(lua.create_userdata(response)?))
}

/// The preferences of a `Prefer` header, e.g. `return=minimal, count=exact`, each as
/// its name and value, both in lower case.
pub(super) fn preferences(header: Option<&str>) -> Vec<(String, String)> {
    header
        .into_iter()
        .flat_map(|header| header.split(','))
        .filter_map(|preference| {
            let (name, value) = preference.split_once('=').unwrap_or((preference, ""));
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().trim_matches('"').to_ascii_lowercase();
            (!name.is_empty()).then_some((name, value))
        })
        .collect()
}

/// A `Content-Range` for the rows from `offset`, at most `limit` of them, of `total`,
/// e.g. `0-24/1000`, or `*/1000` for none.
pub(super) fn content_range(offset: u64, limit: Option<u64>, total: u64) -> String {
    match total.saturating_sub(offset).min(limit.unwrap_or(u64::MAX)) {
        0 => format!("*/{total}"),
        shown => format!("{offset}-{}/{total}", offset + shown - 1),
    }
}

/// The rows of `stream`, counted by running it.
pub(super) fn counted(stream: &Stream) -> mlua::Result<u64> {
    let count = Rc::new(std::cell::Cell::new(0u64));
    let kept = count.clone();
    let each: super::plan::Each = Rc::new(RefCell::new(move |_: crate::record::Row<'_>| {
        kept.set(kept.get() + 1);
        Ok(())
    }));
    stream
        .each(each)
        .map_err(|error| mlua::Error::runtime(format!("{error:#}")))?;
    Ok(count.get())
}

/// The page `server:docs()` serves, whose `{{TITLE}}`, `{{SCRIPT}}` and `{{CONFIG}}`
/// are filled in.
const DOCS: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{{TITLE}}</title>
</head>
<body>
<div id="app"></div>
<script id="hawk" type="application/json">{{CONFIG}}</script>
<script src="{{SCRIPT}}"></script>
<script>
Scalar.createApiReference("#app", JSON.parse(document.getElementById("hawk").textContent));
</script>
</body>
</html>
"##;

/// Where `server:docs()` loads Scalar from unless its `script` option says.
const SCALAR: &str = "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1";

/// The page `server:console()` serves, whose `{{CONFIG}}` is filled in.
const CONSOLE: &str = include_str!("console.html");

/// `text` with the characters that HTML gives a meaning escaped.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `json` as text that a `<script>` element can hold.
fn embedded(json: &serde_json::Value) -> String {
    json.to_string().replace("</", "<\\/")
}

/// The path that `pattern` matches, with `{name}` for each param, e.g. `/orders/{id}`.
fn shown(pattern: &[Part]) -> String {
    let path: String = pattern
        .iter()
        .map(|part| match part {
            Part::Text(text) => format!("/{text}"),
            Part::Param(name) => format!("/{{{name}}}"),
        })
        .collect();
    match path.is_empty() {
        true => "/".to_string(),
        false => path,
    }
}

/// Whether `value` is what `serve()` gives.
pub(super) fn is_server(value: &Value) -> bool {
    matches!(value, Value::UserData(data) if data.is::<Server>())
}

/// The parts of a route's path, e.g. `/orders/{customer}`.
fn pattern(path: &str) -> std::result::Result<Vec<Part>, String> {
    if !path.starts_with('/') {
        return Err(format!("a route's path starts with /, unlike \"{path}\""));
    }
    segments(path)
        .map(
            |segment| match segment.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) {
                Some("") => Err(format!("a {{}} in \"{path}\" has no name")),
                Some(name) => Ok(Part::Param(name.to_string())),
                None if segment.contains(['{', '}']) => Err(format!("a {{name}} in \"{path}\" is not a whole segment")),
                None => Ok(Part::Text(segment.to_string())),
            },
        )
        .collect()
}

/// The segments of a path, without the empty ones that `/` at its start or end makes.
fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|segment| !segment.is_empty())
}

/// The params of `path` if `pattern` matches it.
fn matched(pattern: &[Part], path: &str) -> Option<Vec<(String, String)>> {
    let segments: Vec<&str> = segments(path).collect();
    if segments.len() != pattern.len() {
        return None;
    }
    let mut params = Vec::new();
    for (part, segment) in pattern.iter().zip(segments) {
        let segment = decoded(segment, false);
        match part {
            Part::Text(text) if *text == segment => {}
            Part::Text(_) => return None,
            Part::Param(name) => params.push((name.clone(), segment)),
        }
    }
    Some(params)
}

/// `text` with each `%XX` made the byte it stands for, and with `plus`, each `+` a
/// space, as in a query string.
fn decoded(text: &str, plus: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match bytes[at] {
            b'%' if hex(at + 1).is_some() && hex(at + 2).is_some() => {
                out.push((hex(at + 1).unwrap_or(0) * 16 + hex(at + 2).unwrap_or(0)) as u8);
                at += 3;
                continue;
            }
            b'+' if plus => out.push(b' '),
            byte => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The names and values of a query string, e.g. `from=2026-01-01&customer=ann`.
fn query(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decoded(name, true), decoded(value, true))
        })
        .collect()
}

/// A body written in a format that a client asks for, with the type it is sent as.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Written {
    JsonArray,
    JsonLines,
    Csv,
    Tsv,
    Parquet,
}

impl Written {
    fn content_type(self) -> &'static str {
        match self {
            Written::JsonArray => "application/json",
            Written::JsonLines => "application/x-ndjson",
            Written::Csv => "text/csv; charset=utf-8",
            Written::Tsv => "text/tab-separated-values; charset=utf-8",
            Written::Parquet => "application/vnd.apache.parquet",
        }
    }

    fn format(self) -> Format {
        match self {
            Written::JsonArray | Written::JsonLines => Format::Json,
            Written::Csv => Format::Csv,
            Written::Tsv => Format::Tsv,
            Written::Parquet => Format::Parquet,
        }
    }

    /// How rows are written in this format. A JSON array is one only with `many`, so
    /// that a single row can be sent as one object.
    fn look(self, many: bool) -> Look {
        Look {
            array: many && self == Written::JsonArray,
            pretty: Some(false),
            header: Some(true),
            ..Look::default()
        }
    }

    fn named(media: &str) -> Option<Written> {
        Some(match media {
            "*/*" | "application/*" | "application/json" => Written::JsonArray,
            "application/x-ndjson" | "application/ndjson" | "application/jsonl" => Written::JsonLines,
            "text/*" | "text/csv" => Written::Csv,
            "text/tab-separated-values" => Written::Tsv,
            "application/vnd.apache.parquet" | "application/parquet" => Written::Parquet,
            _ => return None,
        })
    }

    /// The format that `accept`, an `Accept` header, likes best, by its weights and
    /// then its order. No header is a JSON array, and `None` is a header that names
    /// none of them.
    fn accepted(accept: Option<&str>) -> Option<Written> {
        let Some(accept) = accept.filter(|accept| !accept.trim().is_empty()) else {
            return Some(Written::JsonArray);
        };
        let mut liked: Vec<(f32, Written)> = Vec::new();
        for media in accept.split(',') {
            let mut parameters = media.split(';');
            let name = parameters.next().unwrap_or_default().trim().to_ascii_lowercase();
            let weight = parameters
                .filter_map(|parameter| parameter.trim().strip_prefix("q="))
                .find_map(|weight| weight.trim().parse::<f32>().ok())
                .unwrap_or(1.0);
            if let Some(written) = Written::named(&name).filter(|_| weight > 0.0) {
                liked.push((weight, written));
            }
        }
        liked.sort_by(|a, b| b.0.total_cmp(&a.0));
        liked.first().map(|(_, written)| *written)
    }
}

/// The format of a request body of `content_type`, if it says.
pub(super) fn read_as(content_type: Option<&str>) -> Option<Format> {
    let media = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    Some(match media.as_str() {
        "application/json" | "application/x-ndjson" | "application/ndjson" | "application/jsonl" => Format::Json,
        "text/csv" => Format::Csv,
        "text/tab-separated-values" => Format::Tsv,
        "application/yaml" | "application/x-yaml" | "text/yaml" => Format::Yaml,
        "text/plain" => Format::Text,
        _ => return None,
    })
}

/// A request that has been handled, and how that went, whose reply is not yet finished.
enum Handled {
    Http(http::Request, Result<()>),
    Peer(crate::wire::server::Reply, Result<()>),
    /// The answer to a client that speaks SQL, which says itself what failed.
    Sql(super::sql::Answer),
    /// The primary's records that a mirror has logged, and where to say so.
    Mirrored(Arc<Store>, tokio::sync::oneshot::Sender<Kept>),
}

/// What `readers::synced()` gave, for each of the replies that one sync covers.
type Synced = std::result::Result<(), String>;

fn synced() -> Synced {
    readers::synced().map_err(|error| error.to_string())
}

impl Handled {
    fn failed(&self) -> bool {
        matches!(self, Handled::Http(_, Err(_)) | Handled::Peer(_, Err(_)))
    }

    /// Finishes the reply. `synced` is how the sync of what it may show went.
    fn conclude(self, serving: &Shared, synced: &Synced) {
        let synced = synced.clone().map_err(|error| anyhow::anyhow!(error));
        match self {
            Handled::Http(request, outcome) => conclude(serving, request, outcome.and(synced)),
            Handled::Peer(reply, outcome) => super::peer::conclude(reply, outcome.and(synced)),
            Handled::Sql(answer) => match synced {
                Ok(()) => answer.send(),
                Err(error) => answer.undone(&error).send(),
            },
            Handled::Mirrored(store, done) => {
                let kept = match synced {
                    Ok(()) => Ok((store.logged(), store.lsn())),
                    Err(error) => Err(format!("cannot sync the mirror: {error}")),
                };
                let _ = done.send(kept);
            }
        }
    }

    /// Has the reply say that the commits it would have shown were undone.
    fn undone(self, error: anyhow::Error) -> Handled {
        match self {
            Handled::Http(request, _) => Handled::Http(request, Err(error)),
            Handled::Peer(reply, _) => Handled::Peer(reply, Err(error)),
            Handled::Sql(answer) => Handled::Sql(answer.undone(&error)),
            mirrored => mirrored,
        }
    }
}

/// A reply that waits, and the commits it shows which mirrors have yet to confirm.
type Held = (Handled, Vec<Seen>);

/// The replies that are not finished. Once no request waits, or they have been held for
/// `LONGEST_HELD`, a sync begins that covers the commits of all of them, and they are finished
/// as it ends; see `store::log`. Those handled meanwhile wait for it too, as they may show the
/// same commits, and then for the next. One that shows commits which mirrors have yet to
/// confirm waits longer, until they are confirmed or undone; see `store::mirror`.
#[derive(Default)]
struct Waiting {
    held: Vec<Held>,
    /// When the first of those held was.
    since: Option<Instant>,
    /// The sync that has begun, and the replies that it covers.
    syncing: Option<(Arc<Syncing>, Vec<Held>)>,
    /// Those whose commits are on disk here, and are yet to be confirmed.
    parked: Vec<Held>,
}

impl Waiting {
    /// Takes a request that has been handled. `shows` is whether its reply can show a row,
    /// which that of one that failed does not.
    fn hold(&mut self, handled: Handled, shows: bool) {
        let seen = if shows && !handled.failed() {
            mirror::seen()
        } else {
            Vec::new()
        };
        self.since.get_or_insert_with(Instant::now);
        self.held.push((handled, seen));
    }

    /// How long the loop waits for an event before it looks at what is due.
    fn idle_for(&self) -> Duration {
        let parked = self.parked.iter().flat_map(|(_, seen)| seen).map(|seen| seen.until);
        let until = parked.chain(mirror::deadline()).min();
        let until = until.map(|until| until.saturating_duration_since(Instant::now()));
        until.map_or(Duration::from_secs(1), |until| until.min(Duration::from_secs(1)))
    }

    /// Whether a sync for the replies held may begin.
    fn ready(&self) -> bool {
        !self.held.is_empty() && self.syncing.is_none()
    }

    /// Whether a sync should begin before more events are handled.
    fn due(&self) -> bool {
        match self.syncing {
            Some(_) => self.held.len() >= MOST_WAITING,
            None => {
                let long = |since: Instant| since.elapsed() >= LONGEST_HELD;
                self.held.len() >= MOST_HELD || self.since.is_some_and(long)
            }
        }
    }

    /// Whether the sync that has begun has ended.
    fn ended(&self) -> bool {
        self.syncing.as_ref().is_some_and(|(syncing, _)| syncing.ended())
    }

    fn take_held(&mut self) -> Vec<Held> {
        self.since = None;
        std::mem::take(&mut self.held)
    }

    /// Begins a sync for the replies held, once the one before has ended, or finishes them if
    /// nothing is to be synced.
    fn sync(&mut self, serving: &Shared) {
        self.synced(serving);
        let events = server::events();
        let began = readers::begin_sync(move || {
            let _ = events.send(Event::Synced);
        });
        let held = self.take_held();
        match began {
            Some(syncing) => self.syncing = Some((syncing, held)),
            None => self.finish(held, serving, &synced()),
        }
    }

    /// Waits for the sync that has begun, if any, and finishes the replies that it covers.
    fn synced(&mut self, serving: &Shared) {
        let Some((syncing, mut covered)) = self.syncing.take() else {
            return;
        };
        let synced = readers::end_sync(&syncing).map_err(|error| error.to_string());
        if synced.is_err() {
            // They may show the commits that it failed to sync.
            covered.append(&mut self.take_held());
        }
        self.finish(covered, serving, &synced);
    }

    /// Finishes every reply held, but for those that have to be parked.
    fn conclude(&mut self, serving: &Shared) {
        self.synced(serving);
        let held = self.take_held();
        self.finish(held, serving, &synced());
    }

    /// Finishes `held`, whose sync went as `synced` says, but for those that have to be parked.
    fn finish(&mut self, held: Vec<Held>, serving: &Shared, synced: &Synced) {
        if let Err(error) = synced {
            note(serving, Note::Failed(format!("hawk: cannot sync a store: {error}")));
        }
        for (handled, seen) in held {
            match seen.is_empty() || synced.is_err() {
                true => handled.conclude(serving, synced),
                false => self.parked.push((handled, seen)),
            }
        }
    }

    /// Undoes the commits that have waited too long, finishes the parked replies whose
    /// commits are confirmed or undone, and gives what is confirmed to the stores'
    /// listeners.
    fn settle(&mut self, serving: &Shared) {
        for error in mirror::expire() {
            note(serving, Note::Failed(format!("hawk: {error:#}")));
        }
        for (handled, seen) in std::mem::take(&mut self.parked) {
            let refused = seen.iter().find(|seen| match seen.outcome() {
                mirror::Outcome::Undone => true,
                mirror::Outcome::Waiting => seen.until <= Instant::now(),
                mirror::Outcome::Confirmed => false,
            });
            if let Some(seen) = refused {
                handled.undone(seen.error()).conclude(serving, &synced());
            } else if seen.iter().all(|seen| seen.outcome() == mirror::Outcome::Confirmed) {
                handled.conclude(serving, &Ok(()));
            } else {
                self.parked.push((handled, seen));
            }
        }
        for error in mirror::dispatch() {
            note(serving, Note::Failed(format!("hawk: on_commit: {error:#}")));
        }
    }
}

/// Says that the program serves, so that commits which mirrors do not confirm are undone.
/// `Event::Confirmed` follows a commit that they do confirm. Several share one.
fn confirmable(told: &Arc<AtomicBool>) {
    mirror::serves(once(told, || Event::Confirmed));
}

/// Sends this thread the event that `event` gives, unless `sent` says that one has yet to be
/// handled.
fn once(sent: &Arc<AtomicBool>, event: fn() -> Event) -> mirror::Wake {
    let (sent, events) = (sent.clone(), std::sync::Mutex::new(server::events()));
    Arc::new(move || {
        if !sent.swap(true, Ordering::SeqCst) {
            let events = events.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = events.send(event());
        }
    })
}

/// Does what the commits of other Luas call for; see `shared::committed()`.
fn committed(session: &Rc<Session>, serving: &Shared) {
    let mut errors = shared::committed();
    errors.extend(session.execute().err());
    session.forget();
    for error in errors {
        note(serving, Note::Failed(format!("hawk: on_commit: {error:#}")));
    }
    if let Err(error) = readers::synced() {
        note(
            serving,
            Note::Failed(format!("hawk: on_commit: cannot sync a store: {error}")),
        );
    }
}

/// Does what the task of a mirror asks, and gives what is left to say once the log is
/// synced.
fn mirrored(serving: &Shared, mirrored: Mirrored) -> Option<Handled> {
    use crate::wire::mirror::What;
    let store = serving.borrow().mirrors[mirrored.number].0.clone();
    let (outcome, done) = match mirrored.what {
        What::Lost(why) => {
            note(serving, Note::Failed(why));
            return None;
        }
        // NOTE: a sender that is dropped ends the task.
        _ if !store.is_mirror() => return None,
        What::Claim(done) => {
            let _ = done.send(store.claim());
            return None;
        }
        What::Join(answer, done) => (crate::wire::mirror::join(&store, &answer), done),
        What::Records(records, confirmed, done) => (store.receive(&records, confirmed), done),
    };
    if let Err(error) = store.dispatch() {
        note(serving, Note::Failed(format!("hawk: on_commit: {error:#}")));
    }
    match outcome {
        Ok(()) => Some(Handled::Mirrored(store, done)),
        Err(error) => {
            let _ = done.send(Err(format!("{error:#}")));
            None
        }
    }
}

/// Handles `peer`, a request over hawk's own protocol.
fn peer(lua: &Lua, session: &Rc<Session>, serving: &Shared, peer: crate::wire::server::Peer) -> Handled {
    let offered = {
        let serving = serving.borrow();
        let stores = serving.peers.get(&peer.server).map(|peers| &peers.stores);
        stores.and_then(|stores| stores.get(&*peer.store)).cloned()
    };
    let mut reply = peer.reply;
    let Some(offered) = offered else {
        let error = anyhow::anyhow!("the server has no store called \"{}\"", peer.store);
        return Handled::Peer(reply, Err(error));
    };
    if reply.cancel.cancelled() {
        return Handled::Peer(reply, Err(anyhow::anyhow!(super::model::CANCELLED)));
    }
    let outcome = offered.answer(lua, session, peer.request, &reply.cancel, &mut reply.frames);
    if let Err(error) = offered.store.dispatch() {
        note(serving, Note::Failed(format!("hawk: on_commit: {error:#}")));
    }
    Handled::Peer(reply, outcome)
}

/// Answers `batch`, from a client that speaks SQL. One without messages needs no answer, or
/// has had it.
fn batch(session: &Rc<Session>, serving: &Shared, batch: crate::sql::server::Batch) -> Option<Handled> {
    use crate::sql::server::Ending;
    let serves = serving.borrow();
    let offered = serves
        .databases
        .get(&batch.server)?
        .stores
        .get(&*batch.database)
        .cloned();
    drop(serves);
    let Some(offered) = offered.filter(|_| batch.ending != Ending::Hello) else {
        let known = serving.borrow().databases[&batch.server]
            .stores
            .contains_key(&*batch.database);
        super::sql::greet(known, batch);
        return None;
    };
    let answer = offered.answer(session, batch);
    if let Err(error) = offered.store.dispatch() {
        note(serving, Note::Failed(format!("hawk: on_commit: {error:#}")));
    }
    Some(Handled::Sql(answer))
}

/// How long no event comes before the stores that are stale are published; see
/// `crate::readers`. It is longer than clients take to send their next requests after a group
/// of replies, e.g. over 1 ms for 32 clients, so that a load of writes copies no pages.
const QUIET: Duration = Duration::from_millis(10);

/// Answers the events of the servers and timers the program made, if any, until a
/// stop. Gives whether there were any.
pub(super) fn run(lua: &Lua, session: &Rc<Session>) -> Result<bool> {
    let Some(events) = server::take_events() else {
        return Ok(false);
    };
    let serving = serving(lua);
    let mut stopping = false;
    let mut failed = None;
    let mut waiting = Waiting::default();
    let told = Arc::new(AtomicBool::new(false));
    confirmable(&told);
    let heard = Arc::new(AtomicBool::new(false));
    if shared::are_several() {
        shared::wakes(once(&heard, || Event::Committed));
    }
    crate::store::log::defer(true);
    readers::synced()?;
    readers::open(true);
    loop {
        // NOTE: `busy()` is asked first, as a reader that refuses a job sends it here before it
        // is done.
        let busy = stopping && {
            readers::open(false);
            readers::busy()
        };
        let event = match (stopping, !waiting.ready()) {
            (true, _) => match events.try_recv() {
                Ok(event) => event,
                Err(_) if busy => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(_) => break,
            },
            (false, false) => match events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    waiting.sync(&serving);
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            },
            (false, true) if readers::stale() && waiting.syncing.is_none() => match events.recv_timeout(QUIET) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(error) = readers::refresh() {
                        note(&serving, Note::Failed(format!("hawk: cannot sync a store: {error}")));
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            (false, true) => match events.recv_timeout(waiting.idle_for()) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    waiting.settle(&serving);
                    for error in crate::store::schedule::run_due() {
                        note(&serving, Note::Failed(format!("hawk: schedule: {error:#}")));
                    }
                    if let Err(error) = session.execute() {
                        note(&serving, Note::Failed(format!("hawk: schedule: {error:#}")));
                    }
                    session.forget();
                    if let Err(error) = readers::synced() {
                        note(
                            &serving,
                            Note::Failed(format!("hawk: schedule: cannot sync a store: {error}")),
                        );
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        match event {
            Event::Request(request) => {
                let outcome = answer(lua, session, &serving, &request);
                waiting.hold(Handled::Http(request, outcome), true);
            }
            Event::Peer(request) => {
                let shows = request.request.shows();
                waiting.hold(peer(lua, session, &serving, *request), shows);
            }
            Event::Sql(from) => {
                let handled = batch(session, &serving, *from);
                handled.into_iter().for_each(|handled| waiting.hold(handled, true));
            }
            Event::Mirrored(from) => {
                let number = from.number;
                let handled = mirrored(&serving, *from);
                handled.into_iter().for_each(|handled| waiting.hold(handled, false));
                failed = serving.borrow().unmirrored(number);
                stopping |= failed.is_some();
            }
            Event::Confirmed => {
                told.store(false, Ordering::SeqCst);
                waiting.settle(&serving);
            }
            Event::Committed => {
                heard.store(false, Ordering::SeqCst);
                committed(session, &serving);
            }
            // It wakes the loop, which looks after each event whether the sync has ended.
            Event::Synced => {}
            Event::Position(at) => position(&serving, at),
            Event::Followed(from) => {
                let number = from.number;
                followed(session, &serving, *from);
                failed = serving.borrow().idle(number);
                stopping |= failed.is_some();
            }
            Event::Tick(number) => tick(session, &serving, number),
            Event::Stop => stopping = true,
        }
        if waiting.ended() {
            waiting.synced(&serving);
        }
        if waiting.due() {
            waiting.sync(&serving);
        }
        if mirror::deadline().is_some_and(|deadline| deadline <= Instant::now()) {
            waiting.settle(&serving);
        }
    }
    waiting.conclude(&serving);
    if !waiting.parked.is_empty() {
        // The parked replies say what fails.
        let _ = mirror::settle();
    }
    waiting.settle(&serving);
    let last = readers::synced();
    readers::open(false);
    crate::store::log::defer(false);
    http::wait_for_responses();
    last?;
    match failed {
        Some(error) => Err(anyhow::anyhow!(error)),
        None => Ok(true),
    }
}

impl Serving {
    /// Why follower `number` stopped, if it failed and the program has nothing else to
    /// stay up for.
    fn idle(&self, number: usize) -> Option<String> {
        let error = match self.followers[number].1.status() {
            status if status.state == State::Stopped => status.error?,
            _ => return None,
        };
        (!self.running()).then(|| format!("follow: {error}"))
    }

    /// `idle()` for mirror `number`.
    fn unmirrored(&self, number: usize) -> Option<String> {
        let status = self.mirrors[number].1.control.status();
        let error = status.error.filter(|_| status.state == State::Stopped)?;
        (!self.running()).then(|| format!("mirror: {error}"))
    }

    /// Whether the program has anything to stay up for.
    fn running(&self) -> bool {
        !self.servers.is_empty()
            || self
                .timers
                .iter()
                .any(|(_, _, stopped)| !stopped.load(Ordering::SeqCst))
            || self.followers.iter().any(|(_, control)| !control.stopped())
            || self.mirrors.iter().any(|(_, mirroring)| !mirroring.control.stopped())
    }
}

/// Has `handle` called with the transactions of `feed` as they come, until the follower it
/// gives is stopped, or `handle` fails `tries` times in a row on one of them.
pub(super) fn follow(lua: &Lua, feed: Feed, handle: crate::store::Handler, tries: u32) -> mlua::Result<Follower> {
    let serving = serving(lua);
    let mut serving = serving.borrow_mut();
    if serving.refused {
        return Err(mlua::Error::runtime(
            "follow: only the full-screen REPL follows a store as it changes; give { live = false }, or run the \
             program with -f",
        ));
    }
    let control = Arc::new(Control::new(tries));
    crate::wire::follow::follow(serving.followers.len(), feed, control.clone());
    serving.followers.push((handle, control.clone()));
    Ok(Follower(control))
}

/// Handles what comes from a store that the program follows. The transactions are said to
/// be handled only once what their handler wrote is on disk.
fn followed(session: &Rc<Session>, serving: &Shared, followed: Followed) {
    let (handle, control) = serving.borrow().followers[followed.number].clone();
    let (mut left, done) = match followed.what {
        What::Transactions(..) if control.stopped() => return,
        What::Transactions(txs, done) => (txs, done),
        What::Lost(why) | What::Stopped(why) => return note(serving, Note::Failed(why)),
    };
    let mut handled = VecDeque::new();
    while let Some(tx) = left.front() {
        let outcome = match tx.changes.is_empty() {
            true => Ok(()),
            false => handle(tx).and_then(|()| session.execute()),
        };
        session.forget();
        if let Err(error) = outcome {
            let (lsn, error) = (tx.lsn, super::message(&error));
            let then = match control.failed(&format!("LSN {lsn}: {error}")) {
                true => "trying it again",
                false => "it has failed too many times, so it is no longer followed",
            };
            note(
                serving,
                Note::Failed(format!("hawk: follow: LSN {lsn}: {error}; {then}")),
            );
            break;
        }
        control.handled(tx.lsn);
        handled.extend(left.pop_front());
    }
    if let Err(error) = mirror::settle() {
        // What the handler wrote is undone, so it is given all of them again.
        control.failed(&format!("{error:#}"));
        note(serving, Note::Failed(format!("hawk: follow: {error:#}")));
        handled.append(&mut left);
        std::mem::swap(&mut handled, &mut left);
    }
    if let Err(error) = readers::synced() {
        // The store takes no more commits, so no later try can succeed.
        control.fail(format!("cannot sync a store: {error}"));
        return note(
            serving,
            Note::Failed(format!("hawk: follow: cannot sync a store: {error}")),
        );
    }
    let _ = done.send(Outcome {
        handled: handled.back().map(|tx| tx.lsn),
        left,
        _sending: http::Sending::counted(),
    });
}

/// Takes the position of a follower of a store served here. What it logs is synced with the
/// next commits, as a sync for each position would split those that could share one.
fn position(serving: &Shared, position: Position) {
    let offered = {
        let serving = serving.borrow();
        let stores = serving.peers.get(&position.server).map(|peers| &peers.stores);
        stores.and_then(|stores| stores.get(&*position.store)).cloned()
    };
    let Some(offered) = offered else {
        return;
    };
    if let Err(error) = offered.handled(&position.reader, position.lsn) {
        note(
            serving,
            Note::Failed(format!(
                "hawk: cannot keep the position of {}: {error:#}",
                position.reader
            )),
        );
    }
}

fn tick(session: &Rc<Session>, serving: &Shared, number: usize) {
    let (function, pending, _) = serving.borrow().timers[number].clone();
    if let Err(error) = function
        .call::<()>(())
        .map_err(anyhow::Error::from)
        .and_then(|()| session.execute())
    {
        note(serving, Note::Failed(format!("hawk: every: {error:#}")));
    }
    session.forget();
    pending.store(false, Ordering::SeqCst);
    if let Err(error) = readers::synced() {
        note(
            serving,
            Note::Failed(format!("hawk: every: cannot sync a store: {error}")),
        );
    }
}

/// Answers one event at once, as the full-screen REPL does between its entries. A stop
/// is left to the REPL.
pub(super) fn between(lua: &Lua, session: &Rc<Session>, event: Event) {
    let serving = serving(lua);
    // The commits of an entry may still wait, and are confirmed or undone with this event's.
    confirmable(&Arc::default());
    let settled = |handled: Handled| match mirror::settle() {
        _ if handled.failed() => handled.conclude(&serving, &synced()),
        Ok(()) => handled.conclude(&serving, &synced()),
        Err(error) => handled.undone(error).conclude(&serving, &synced()),
    };
    match event {
        Event::Request(request) => {
            let outcome = answer(lua, session, &serving, &request);
            settled(Handled::Http(request, outcome));
        }
        Event::Peer(request) if request.request.shows() => settled(peer(lua, session, &serving, *request)),
        Event::Peer(request) => peer(lua, session, &serving, *request).conclude(&serving, &synced()),
        Event::Sql(from) => {
            if let Some(handled) = batch(session, &serving, *from) {
                settled(handled);
            }
        }
        Event::Mirrored(from) => {
            if let Some(handled) = mirrored(&serving, *from) {
                handled.conclude(&serving, &synced());
            }
        }
        Event::Committed => committed(session, &serving),
        Event::Confirmed | Event::Synced => {}
        Event::Position(at) => position(&serving, at),
        Event::Followed(from) => followed(session, &serving, *from),
        Event::Tick(number) => tick(session, &serving, number),
        Event::Stop => {}
    }
}

/// The address of the server that `mcp()` makes, which no `serve()` address can be.
const STDIO: &str = "stdio";

/// The replies held at which a sync for them begins though more requests wait; see `run()`.
const MOST_HELD: usize = 64;

/// How long replies are held, while more requests wait, before a sync for them begins. The
/// requests are handled while it goes on. A longer time puts more commits in each sync, and a
/// shorter one has the disk and this thread work at once for more of the time.
const LONGEST_HELD: Duration = Duration::from_millis(1);

/// The most replies held while a sync for others goes on.
const MOST_WAITING: usize = 1024;

/// Whether an MCP endpoint takes a request from `origin`: none, as a client that is not
/// a browser sends, a page on this machine, or one that `cors` allows. This keeps a web
/// page from reaching a local server through DNS rebinding.
fn local(origin: Option<&str>, cors: &Option<Cors>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let host = origin
        .split_once("://")
        .map_or(origin, |(_, rest)| rest)
        .trim_end_matches('/');
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
        || match cors {
            Some(Cors::Any) => true,
            Some(Cors::Origins(origins)) => origins.iter().any(|known| known == origin),
            None => false,
        }
}

/// The response headers that a page from an allowed origin may read.
const EXPOSED: &str = "content-range, location, etag, preference-applied";

/// Adds the CORS headers to the reply to `request` if its server allows its origin,
/// and answers a preflight request. Gives whether it answered.
fn cors(serving: &Shared, request: &http::Request) -> bool {
    let serving = serving.borrow();
    let (Some(cors), Some(origin)) = (&serving.cors[request.server], request.header("origin")) else {
        return false;
    };
    let allowed = match cors {
        Cors::Any => "*",
        Cors::Origins(origins) if origins.iter().any(|known| known == origin) => origin,
        Cors::Origins(_) => return false,
    };
    let text = |name: &str, value: &str| (name.to_string(), value.to_string());
    request.reply.always(vec![
        text("access-control-allow-origin", allowed),
        text("access-control-expose-headers", EXPOSED),
        text("vary", "origin"),
    ]);
    if request.method != "OPTIONS" || request.header("access-control-request-method").is_none() {
        return false;
    }
    let methods: Vec<&str> = serving.servers[request.server]
        .iter()
        .filter(|route| matched(&route.pattern, &request.path).is_some())
        .map(|route| route.method)
        .collect();
    if methods.is_empty() {
        return false;
    }
    let asked = request
        .header("access-control-request-headers")
        .unwrap_or("content-type");
    request.reply.set_head(
        204,
        vec![
            text("access-control-allow-methods", &methods.join(", ")),
            text("access-control-allow-headers", asked),
            text("access-control-max-age", "86400"),
        ],
    );
    true
}

/// The OpenAPI document of `routes`, the routes of one server, which `host`, the
/// request's `Host` header, serves if it is given.
fn openapi(routes: &[Route], title: &str, version: &str, host: Option<&str>) -> serde_json::Value {
    use serde_json::json;
    let error = json!({ "$ref": "#/components/schemas/error" });
    let failure = |description: &str| json!({ "description": description, "content": { "application/json": { "schema": error } } });
    let rows = |schema: serde_json::Value| json!({ "description": "the rows", "content": { "application/json": { "schema": schema } } });
    let count = |name: &str, description: &str| json!({ "name": name, "in": "query", "description": description, "schema": { "type": "integer", "minimum": 0 } });
    let mut paths = serde_json::Map::new();
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "error".to_string(),
        json!({
            "type": "object",
            "properties": {
                "code": { "type": "string" },
                "message": { "type": "string" },
                "details": {},
                "hint": { "type": ["string", "null"] },
            },
        }),
    );
    for route in routes {
        if matches!(route.about, About::Html | About::Mcp) {
            continue;
        }
        let path = shown(&route.pattern);
        let param = |name: &str, schema: serde_json::Value| json!({ "name": name, "in": "path", "required": true, "schema": schema });
        let mut parameters: Vec<serde_json::Value> = Vec::new();
        let operation = match &route.about {
            About::Function => {
                for part in &route.pattern {
                    if let Part::Param(name) = part {
                        parameters.push(param(name, json!({ "type": "string" })));
                    }
                }
                json!({ "responses": { "default": { "description": "what the handler gives" } } })
            }
            About::Crud { name, schema, keyed } => {
                schemas.insert(name.clone(), schema.json());
                let row = json!({ "$ref": format!("#/components/schemas/{name}") });
                if *keyed {
                    for field in &schema.key {
                        let kind = schema
                            .fields
                            .iter()
                            .find(|(known, _)| known == field)
                            .map(|(_, kind)| kind.json());
                        parameters.push(param(field, kind.unwrap_or(json!({}))));
                    }
                }
                let body = |schema: serde_json::Value| json!({ "required": true, "content": { "application/json": { "schema": schema } } });
                match (route.method, keyed) {
                    ("GET", false) => {
                        parameters.push(count("limit", "the most rows"));
                        parameters.push(count("offset", "the rows to skip"));
                        for (field, kind) in &schema.fields {
                            parameters.push(json!({ "name": field, "in": "query", "description": format!("only the rows whose {field} is this"), "schema": kind.json() }));
                        }
                        json!({ "summary": format!("the rows of {name}"), "responses": { "200": rows(json!({ "type": "array", "items": row })), "400": failure("the query string is refused") } })
                    }
                    ("GET", true) => {
                        json!({ "summary": format!("a row of {name}"), "responses": { "200": rows(row), "304": { "description": "the row is the one If-None-Match names" }, "404": failure("no row has this key") } })
                    }
                    ("POST", _) => json!({
                        "summary": format!("adds rows to {name}"),
                        "requestBody": body(json!({ "oneOf": [row, { "type": "array", "items": row }] })),
                        "responses": { "201": rows(json!({ "oneOf": [row, { "type": "array", "items": row }] })), "409": failure("a row has this key, or the values of a unique index"), "422": failure("the rows do not fit the schema") },
                    }),
                    ("PUT", _) => json!({
                        "summary": format!("adds or replaces a row of {name}"),
                        "requestBody": body(row.clone()),
                        "responses": { "200": rows(row), "400": failure("the body's key differs from the path's"), "409": failure("a row has the values of a unique index"), "412": failure("the row is not the one If-Match names"), "422": failure("the row does not fit the schema") },
                    }),
                    ("PATCH", _) => json!({
                        "summary": format!("changes fields of a row of {name}"),
                        "requestBody": body(json!({ "type": "object" })),
                        "responses": { "200": rows(row), "404": failure("no row has this key"), "409": failure("a row has the values of a unique index"), "412": failure("the row is not the one If-Match names"), "422": failure("the row does not fit the schema") },
                    }),
                    _ => json!({
                        "summary": format!("removes a row of {name}"),
                        "responses": { "204": { "description": "the row is removed" }, "404": failure("no row has this key"), "412": failure("the row is not the one If-Match names") },
                    }),
                }
            }
            About::Query => json!({
                "summary": "runs a hawk query of the model's streams",
                "requestBody": { "required": true, "content": { "text/plain": { "schema": { "type": "string" } } } },
                "responses": { "200": rows(json!({ "type": "array", "items": { "type": "object" } })), "400": failure("the query is refused") },
            }),
            About::Page(names) => {
                for part in &route.pattern {
                    if let Part::Param(name) = part {
                        parameters.push(param(name, json!({ "type": "string", "enum": names })));
                    }
                }
                parameters.push(count("limit", "the most rows"));
                parameters.push(count("offset", "the rows to skip"));
                json!({ "summary": "a page of a stream of the model", "responses": { "200": rows(json!({ "type": "array", "items": { "type": "object" } })), "404": failure("the model has no stream of this name") } })
            }
            About::OpenApi => {
                json!({ "summary": "this document", "responses": { "200": { "description": "the OpenAPI document" } } })
            }
            About::Html | About::Mcp => unreachable!("pages and MCP are left out above"),
        };
        let mut operation = operation;
        if !parameters.is_empty() {
            operation["parameters"] = parameters.into();
        }
        let tag = match &route.about {
            About::Crud { name, .. } => Some(name.clone()),
            About::Query => Some(format!("model {}", shown(&route.pattern))),
            About::Page(_) => Some(format!("model {}", shown(&route.pattern[..route.pattern.len() - 1]))),
            _ => None,
        };
        if let Some(tag) = tag {
            operation["tags"] = json!([tag]);
        }
        let entry = paths.entry(path).or_insert_with(|| json!({}));
        entry[route.method.to_ascii_lowercase()] = operation;
    }
    let mut document = json!({
        "openapi": "3.1.0",
        "info": { "title": title, "version": version },
        "paths": paths,
        "components": { "schemas": schemas },
    });
    if let Some(host) = host {
        document["servers"] = json!([{ "url": format!("http://{host}") }]);
    }
    document
}

/// Answers `request` with the handler of the route that matches it. The reply is
/// finished by `conclude()`.
fn answer(lua: &Lua, session: &Rc<Session>, serving: &Shared, request: &http::Request) -> Result<()> {
    if cors(serving, request) {
        return Ok(());
    }
    let found = {
        let serving = serving.borrow();
        let routes = &serving.servers[request.server];
        let found = routes.iter().find_map(|route| {
            (route.method == request.method)
                .then(|| matched(&route.pattern, &request.path))
                .flatten()
                .map(|params| (route.handler.clone(), params))
        });
        let allowed: Vec<&str> = routes
            .iter()
            .filter(|route| matched(&route.pattern, &request.path).is_some())
            .map(|route| route.method)
            .collect();
        found.ok_or(allowed.join(", "))
    };
    let outcome = match found {
        Ok((Handler::Function(handler), params)) => handle(lua, session, request, handler, params),
        Ok((Handler::Query(model), _)) => queried(lua, session, request, &model),
        Ok((Handler::Mcp(_), _)) if !local(request.header("origin"), &serving.borrow().cors[request.server]) => {
            let hint =
                "an MCP endpoint takes requests from pages on this machine, or from origins its server's cors lists";
            failed(
                &request.reply,
                403,
                Vec::new(),
                "the request's Origin is not allowed",
                Some(hint),
            );
            Ok(())
        }
        Ok((Handler::Mcp(model), _)) => {
            let served = super::mcp::Served {
                lua,
                program: session,
                model: &model,
            };
            match super::mcp::answer(Some(&served), &request.body) {
                Some(reply) => {
                    let headers = vec![("content-type".to_string(), "application/json".to_string())];
                    request.reply.set_head(200, headers);
                    written(&request.reply, reply.to_string().as_bytes());
                }
                None => request.reply.set_head(202, Vec::new()),
            }
            Ok(())
        }
        Ok((Handler::Html(page), _)) => {
            let headers = vec![("content-type".to_string(), "text/html; charset=utf-8".to_string())];
            reply(
                session,
                request,
                Value::String(lua.create_string(page.as_bytes())?),
                200,
                headers,
            )
        }
        Ok((Handler::OpenApi { server, title, version }, _)) => {
            let routes = &serving.borrow().servers[server];
            let document = openapi(routes, &title, &version, request.header("host")).to_string();
            let headers = vec![("content-type".to_string(), "application/json".to_string())];
            reply(
                session,
                request,
                Value::String(lua.create_string(document)?),
                200,
                headers,
            )
        }
        Ok((Handler::Page(model), params)) => match model.page(&params[params.len() - 1].1, &query(&request.query)) {
            Some(Ok(paged)) => (|| {
                let mut headers = Vec::new();
                let prefer = preferences(request.header("prefer"));
                if prefer.iter().any(|(name, value)| name == "count" && value == "exact") {
                    let total = counted(&paged.whole)?;
                    headers.push((
                        "content-range".to_string(),
                        content_range(paged.offset, paged.limit, total),
                    ));
                    headers.push(("preference-applied".to_string(), "count=exact".to_string()));
                }
                let stream = Value::UserData(lua.create_userdata(paged.page)?);
                reply(session, request, stream, 200, headers)
            })(),
            Some(Err(refused)) => {
                failed(&request.reply, 400, Vec::new(), &refused, None);
                Ok(())
            }
            None => {
                failed(
                    &request.reply,
                    404,
                    Vec::new(),
                    "the model has no stream of this name",
                    None,
                );
                Ok(())
            }
        },
        Err(allowed) if allowed.is_empty() => {
            failed(&request.reply, 404, Vec::new(), "no route matches the path", None);
            Ok(())
        }
        Err(allowed) => {
            let hint = format!("the route takes {allowed}");
            let allow = vec![("allow".to_string(), allowed)];
            failed(
                &request.reply,
                405,
                allow,
                "the route does not take this method",
                Some(&hint),
            );
            Ok(())
        }
    };
    session.forget();
    outcome
}

/// Finishes the reply to `request`, as `outcome`, what its handler did, says, and logs
/// it.
fn conclude(serving: &Shared, request: http::Request, outcome: Result<()>) {
    let (status, sent) = match outcome {
        Ok(()) => request.reply.finish(),
        Err(error) => match (error.downcast_ref::<Refused>(), crate::schema::invalid(&error)) {
            (Some(Refused(message)), _) => request.reply.fail(400, message, None),
            (None, Some(invalid)) => {
                let details: Vec<serde_json::Value> = invalid
                    .0
                    .iter()
                    .map(|problem| {
                        serde_json::json!({ "row": problem.row, "field": problem.field, "message": problem.message })
                    })
                    .collect();
                let details = serde_json::Value::from(details).to_string();
                request
                    .reply
                    .fail(422, "the rows do not fit the schema", Some(&details))
            }
            (None, None) => {
                note(
                    serving,
                    Note::Failed(format!("hawk: {} {}: {error:#}", request.method, request.path)),
                );
                request.reply.fail(500, &root(&error), None)
            }
        },
    };
    let asked = match request.query.is_empty() {
        true => request.path.clone(),
        false => format!("{}?{}", request.path, request.query),
    };
    let line = format!(
        "{} {} {} {} {}ms {}",
        jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ"),
        request.method,
        asked,
        status,
        request.received.elapsed().as_millis(),
        size(sent)
    );
    note(serving, Note::Answered(line));
}

/// The first line of the innermost cause of `error`, which a client is sent.
fn root(error: &anyhow::Error) -> String {
    let text = error.root_cause().to_string();
    text.lines().next().unwrap_or_default().to_string()
}

/// `bytes` written whole as the body of `reply`.
fn written(reply: &Reply, bytes: &[u8]) {
    use std::io::Write;
    let _ = reply.writer().write_all(bytes);
}

/// Answers with `status` and an error body; see `http::error_body()`.
fn failed(reply: &Reply, status: u16, mut headers: Vec<(String, String)>, message: &str, hint: Option<&str>) {
    headers.push(("content-type".to_string(), "application/json".to_string()));
    reply.set_head(status, headers);
    written(reply, http::error_body(status, message, None, hint).as_bytes());
}

/// A failure that is the client's, such as a query that does not run, with what the
/// client is told. It is answered with 400.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Answers `request` with what the query in its body gives, run within the limits of
/// `model`; see `model`.
fn queried(lua: &Lua, session: &Rc<Session>, request: &http::Request, model: &Model) -> Result<()> {
    let Ok(text) = std::str::from_utf8(&request.body) else {
        failed(&request.reply, 400, Vec::new(), "a query is UTF-8 text", None);
        return Ok(());
    };
    let query = model.enter(lua, session)?;
    let refused = |error: anyhow::Error| match crate::schema::invalid(&error) {
        Some(_) => error,
        None => anyhow::Error::new(Refused(query.explained(&error))),
    };
    let returned = query.run(text).map_err(|error| refused(error.into()))?;
    if matches!(&returned, Value::UserData(data) if !data.is::<Stream>()) {
        let message = "a query returns a stream, a table or a value; an aggregate goes in a select, e.g. \
                       orders:select { \"customer\", total = sum(\"qty\") }";
        return Err(Refused(message.to_string()).into());
    }
    reply(&query.session, request, returned, 200, Vec::new()).map_err(refused)
}

/// The format that `request` accepts rows in, or `None` once it is answered with 406.
fn accepted(request: &http::Request) -> Option<Written> {
    let chosen = Written::accepted(request.header("accept"));
    if chosen.is_none() {
        let hint = "ask for application/json, application/x-ndjson, text/csv, text/tab-separated-values or \
                    application/vnd.apache.parquet";
        failed(
            &request.reply,
            406,
            Vec::new(),
            "the Accept header names no format that rows are sent in",
            Some(hint),
        );
    }
    chosen
}

/// Calls `handler` with the Lua table for `request`, and answers with what it returns.
fn handle(
    lua: &Lua,
    session: &Rc<Session>,
    request: &http::Request,
    handler: Function,
    params: Vec<(String, String)>,
) -> Result<()> {
    let req = lua.create_table()?;
    req.set("method", request.method.as_str())?;
    req.set("path", request.path.as_str())?;
    let read = |pairs: Vec<(String, String)>| -> mlua::Result<Table> {
        let table = lua.create_table()?;
        for (name, value) in pairs {
            table.set(name, row::to_lua(lua, crate::value::Value::Text(value.into()))?)?;
        }
        Ok(table)
    };
    req.set("params", read(params)?)?;
    req.set("query", read(query(&request.query))?)?;
    let headers = lua.create_table()?;
    for (name, value) in &request.headers {
        headers.set(name.as_str(), value.as_str())?;
    }
    req.set("headers", headers)?;
    req.set("body", lua.create_string(&request.body)?)?;
    let body: Arc<[u8]> = Arc::from(&request.body[..]);
    let format = read_as(request.header("content-type"));
    let reader = session.clone();
    req.set(
        "rows",
        lua.create_function(move |lua, (_, options): (Value, Option<Table>)| {
            rows_of(lua, &reader, "the request body", &body, options, format)
        })?,
    )?;
    let returned = handler.call::<MultiValue>(req)?;
    let returned = returned.into_iter().next().unwrap_or(Value::Nil);
    reply(session, request, returned, 200, Vec::new())
}

/// `req:rows(options)` and that of a response: the rows of `body`, called `name` in errors. It
/// takes the options of `source()` and `schema`, and reads it in `format` unless they say
/// another.
pub(super) fn rows_of(
    lua: &Lua,
    session: &Rc<Session>,
    name: &str,
    body: &Arc<[u8]>,
    options: Option<Table>,
    format: Option<Format>,
) -> mlua::Result<Stream> {
    let input = Input::Bytes(name.to_string(), body.clone());
    let schema = match &options {
        Some(options) => options.get::<Option<mlua::AnyUserData>>("schema")?,
        None => None,
    };
    let Some(schema) = schema else {
        return Stream::read(session, input, options, format);
    };
    let schema = super::schema::schema_of(&schema)
        .ok_or_else(|| mlua::Error::runtime("rows: schema is a schema, e.g. req:rows { schema = order }"))?;
    let rest = lua.create_table()?;
    for pair in options.iter().flat_map(|options| options.pairs::<Value, Value>()) {
        let (key, value) = pair?;
        if key.as_string().is_none_or(|key| key.as_bytes() != b"schema") {
            rest.set(key, value)?;
        }
    }
    let rows = Stream::read(session, input, Some(rest), format)?.conform(schema);
    checked(session, &rows)?;
    Ok(rows)
}

/// Writes the rows of `stream` to `output`, in the format that `content_type` names or as a
/// JSON array, and gives the type of what it wrote.
pub(super) fn written_as(
    session: &Rc<Session>,
    stream: &Stream,
    content_type: Option<&str>,
    output: Arc<std::sync::Mutex<Vec<u8>>>,
) -> mlua::Result<&'static str> {
    let chosen = Written::accepted(content_type).ok_or_else(|| {
        mlua::Error::runtime(
            "rows are sent as JSON, NDJSON, CSV, TSV or Parquet, which the content-type header chooses",
        )
    })?;
    run_apart(
        session,
        stream,
        crate::io::Shared(output),
        chosen.format(),
        chosen.look(true),
    )?;
    Ok(chosen.content_type())
}

/// Reads `rows`, a body conformed to a schema, to the end, so that a body that does not fit
/// fails before any of it is used.
fn checked(session: &Rc<Session>, rows: &Stream) -> mlua::Result<()> {
    let nowhere = crate::io::Shared(Arc::new(std::sync::Mutex::new(std::io::sink())));
    run_apart(session, rows, nowhere, Format::Json, Look::default())
}

/// Writes `rows` to `output` now, and none of the outputs that the program has registered.
fn run_apart(
    session: &Rc<Session>,
    rows: &Stream,
    output: crate::io::Shared,
    format: Format,
    look: Look,
) -> mlua::Result<()> {
    let apart = Rc::new(Session::new(session.env().clone(), session.header, None));
    apart.write(rows.rebound(&apart).node(), Output::Writer(output), Some(format), look);
    apart.execute().map_err(|error| match crate::schema::invalid(&error) {
        Some(invalid) => mlua::Error::external(crate::schema::Invalid(invalid.0.clone())),
        None => mlua::Error::runtime(format!("{error:#}")),
    })
}

/// Answers `request` with `returned`, what its handler returned.
fn reply(
    session: &Rc<Session>,
    request: &http::Request,
    returned: Value,
    status: u16,
    mut headers: Vec<(String, String)>,
) -> Result<()> {
    let typed = |headers: &mut Vec<(String, String)>, content_type: &str| {
        if !headers.iter().any(|(name, _)| name == "content-type") {
            headers.push(("content-type".to_string(), content_type.to_string()));
        }
    };
    match returned {
        Value::Nil => {
            request
                .reply
                .set_head(if status == 200 { 204 } else { status }, headers);
            session.execute()
        }
        Value::String(text) => {
            typed(&mut headers, "text/plain; charset=utf-8");
            request.reply.set_head(status, headers);
            session.execute()?;
            written(&request.reply, &text.as_bytes());
            Ok(())
        }
        Value::UserData(data) if data.is::<Stream>() => {
            let node = data.borrow::<Stream>()?.node();
            let Some(chosen) = accepted(request) else {
                return session.execute();
            };
            typed(&mut headers, chosen.content_type());
            request.reply.set_head(status, headers);
            let output = Output::Writer(request.reply.writer());
            session.write(node, output, Some(chosen.format()), chosen.look(true));
            session.execute()
        }
        Value::UserData(data) if data.is::<Response>() => {
            let (status, given, body) = {
                let response = data.borrow::<Response>()?;
                (response.status, response.headers.clone(), response.body.clone())
            };
            if matches!(&body, Value::UserData(data) if data.is::<Response>()) {
                anyhow::bail!("a response's body is not a response");
            }
            headers.extend(given);
            reply(session, request, body, status, headers)
        }
        Value::Table(table) => {
            let value = row::from_lua(Value::Table(table), 0)?;
            typed(&mut headers, "application/json");
            request.reply.set_head(status, headers);
            session.execute()?;
            written(&request.reply, format!("{}\n", crate::json::text(&value)).as_bytes());
            Ok(())
        }
        other => {
            typed(&mut headers, "text/plain; charset=utf-8");
            request.reply.set_head(status, headers);
            session.execute()?;
            written(&request.reply, format!("{}\n", other.to_string()?).as_bytes());
            Ok(())
        }
    }
}

/// What `response { status = 404, headers = { ... }, body = ... }` gives: a handler's
/// answer with its status and headers set. The body is anything a handler can return
/// but another response.
struct Response {
    status: u16,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: Value,
}

impl UserData for Response {}

impl Response {
    /// `response(options)`, checked when it is called so that an error points at it.
    fn new(options: Table) -> mlua::Result<Response> {
        let failed = |message: String| mlua::Error::runtime(format!("response: {message}"));
        let mut response = Response {
            status: 200,
            headers: Vec::new(),
            body: Value::Nil,
        };
        for pair in options.pairs::<String, Value>() {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("status", Value::Integer(status)) if (100..=599).contains(&status) => response.status = status as u16,
                ("status", value) => {
                    return Err(failed(format!("status is from 100 to 599, not {}", value.to_string()?)))
                }
                ("headers", Value::Table(headers)) => {
                    for pair in headers.pairs::<String, String>() {
                        let (name, value) = pair.map_err(|_| failed("headers are names with text values".into()))?;
                        response.headers.push((name.to_ascii_lowercase(), value));
                    }
                }
                ("headers", value) => return Err(failed(format!("headers is a table, not {}", value.type_name()))),
                ("body", body) => response.body = body,
                (key, _) => {
                    return Err(failed(format!(
                        "unknown option \"{key}\"; it takes status, headers and body"
                    )))
                }
            }
        }
        Ok(response)
    }
}

/// `bytes` as a log line gives it, e.g. `512B` or `3.4KB`.
fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes}B"),
        1024..1_048_576 => format!("{:.1}KB", bytes as f64 / 1024.0),
        _ => format!("{:.1}MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_match_paths_and_give_their_params() {
        let route = pattern("/orders/{customer}/lines").unwrap();
        assert_eq!(
            matched(&route, "/orders/ann%20lee/lines/"),
            Some(vec![("customer".to_string(), "ann lee".to_string())])
        );
        assert_eq!(matched(&route, "/orders/ann"), None);
        assert_eq!(matched(&pattern("/").unwrap(), "/"), Some(Vec::new()));
        assert!(pattern("orders").is_err());
        assert!(pattern("/orders/{}").is_err());
        assert!(pattern("/orders/x{id}").is_err());
    }

    #[test]
    fn queries_are_decoded() {
        assert_eq!(
            query("q=a+b%2Fc&flag&=x"),
            vec![
                ("q".to_string(), "a b/c".to_string()),
                ("flag".to_string(), String::new()),
                (String::new(), "x".to_string()),
            ]
        );
    }

    #[test]
    fn accept_headers_choose_a_format() {
        assert_eq!(Written::accepted(None), Some(Written::JsonArray));
        assert_eq!(Written::accepted(Some("text/csv")), Some(Written::Csv));
        assert_eq!(
            Written::accepted(Some("text/html, application/x-ndjson;q=0.5, text/csv;q=0.9")),
            Some(Written::Csv)
        );
        assert_eq!(
            Written::accepted(Some("text/csv;q=0, */*;q=0.1")),
            Some(Written::JsonArray)
        );
        assert_eq!(Written::accepted(Some("image/png")), None);
    }
}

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
//!
//! NOTE: handlers and timers run on the thread that runs the program, one at a time,
//! with the program's session. Outputs they register with `write()` run when they end.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};

use super::model::Model;
use super::plan::Session;
use super::row;
use super::stream::Stream;
use crate::format::{Format, Look};
use crate::http::{self, Reply};
use crate::io::{Input, Output};
use crate::server::{self, Event};

/// What the program serves: kept as the Lua state's app data.
#[derive(Default)]
struct Serving {
    servers: Vec<Vec<Route>>,
    timers: Vec<(Function, Arc<AtomicBool>)>,
    /// Set in the REPL, which cannot serve.
    refused: bool,
}

struct Route {
    method: &'static str,
    pattern: Vec<Part>,
    handler: Handler,
}

/// What answers a route: a function of the program, or a model, which runs the query
/// sent as the body or pages the stream that the last param of the path names.
#[derive(Clone)]
enum Handler {
    Function(Function),
    Query(Rc<Model>),
    Page(Rc<Model>),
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
        lua.create_function(|lua, address: String| {
            let serving = serving(lua);
            let mut serving = serving.borrow_mut();
            if serving.refused {
                return Err(mlua::Error::runtime(
                    "serve: the REPL does not serve; run the program with -f",
                ));
            }
            let number = serving.servers.len();
            let local =
                http::listen(number, &address).map_err(|error| mlua::Error::runtime(format!("serve: {error:#}")))?;
            eprintln!("hawk: serving http://{local}");
            serving.servers.push(Vec::new());
            Ok(Server(number))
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
                    "every: the REPL does not run timers; run the program with -f",
                ));
            }
            let pending = server::every(serving.timers.len(), interval);
            serving.timers.push((function, pending));
            Ok(())
        })?,
    )?;
    env.set(
        "response",
        lua.create_function(|_, options: Table| Response::new(options))?,
    )
}

/// Makes `serve()` and `every()` fail, for the REPL.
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
                    serving(lua).borrow_mut().servers[number].push(Route {
                        method,
                        pattern,
                        handler: Handler::Function(handler),
                    });
                    Ok(this)
                },
            );
        }
        // `server:crud(path, table, { only = { "get", ... } })` serves the rows of a
        // store's table; see `store::crud()`.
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
                let (key, handlers) = super::store::crud(lua, &table)?;
                let mut keyed = base.clone();
                keyed.extend(key.into_iter().map(Part::Param));
                let serving = serving(lua);
                let mut serving = serving.borrow_mut();
                for (method, by_key, handler) in handlers {
                    let lower = method.to_ascii_lowercase();
                    if only.as_ref().is_some_and(|only| !only.contains(&lower)) {
                        continue;
                    }
                    serving.servers[number].push(Route {
                        method,
                        pattern: if by_key { keyed.clone() } else { base.clone() },
                        handler: Handler::Function(handler),
                    });
                }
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
                routes.push(Route {
                    method: "POST",
                    pattern: queried,
                    handler: Handler::Query(model.clone()),
                });
                routes.push(Route {
                    method: "GET",
                    pattern: paged,
                    handler: Handler::Page(model),
                });
                Ok(this)
            },
        );
    }
}

/// A response of `status` with `body`, as `response()` makes it.
pub(super) fn respond(lua: &Lua, status: u16, body: Value) -> mlua::Result<Value> {
    let response = Response {
        status,
        headers: Vec::new(),
        body,
    };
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
fn read_as(content_type: Option<&str>) -> Option<Format> {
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

/// Answers the events of the servers and timers the program made, if any, until a
/// stop. Gives whether there were any.
pub(super) fn run(lua: &Lua, session: &Rc<Session>) -> Result<bool> {
    let Some(events) = server::take_events() else {
        return Ok(false);
    };
    let serving = serving(lua);
    let mut stopping = false;
    // The requests answered whose replies are not yet finished. They are finished
    // together once no request waits, so that one sync covers their commits; see
    // `store::log`.
    let mut held: Vec<(http::Request, Result<()>)> = Vec::new();
    crate::store::log::defer(true);
    loop {
        let event = match (stopping, held.is_empty()) {
            (true, _) => match events.try_recv() {
                Ok(event) => event,
                Err(_) => break,
            },
            (false, false) => match events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    held.drain(..).for_each(|(request, outcome)| conclude(request, outcome));
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            },
            (false, true) => match events.recv() {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        match event {
            Event::Request(request) => {
                let outcome = answer(lua, session, &serving, &request);
                held.push((request, outcome));
                if held.len() >= MOST_HELD {
                    held.drain(..).for_each(|(request, outcome)| conclude(request, outcome));
                }
            }
            Event::Tick(number) => {
                let (function, pending) = serving.borrow().timers[number].clone();
                if let Err(error) = function
                    .call::<()>(())
                    .map_err(anyhow::Error::from)
                    .and_then(|()| session.execute())
                {
                    eprintln!("hawk: every: {error:#}");
                }
                session.forget();
                pending.store(false, Ordering::SeqCst);
                if let Err(error) = crate::store::log::sync_pending() {
                    eprintln!("hawk: every: cannot sync a store: {error}");
                }
            }
            Event::Stop => stopping = true,
        }
    }
    held.drain(..).for_each(|(request, outcome)| conclude(request, outcome));
    let synced = crate::store::log::sync_pending();
    crate::store::log::defer(false);
    http::wait_for_responses();
    synced?;
    Ok(true)
}

/// The most replies held for one sync; see `run()`.
const MOST_HELD: usize = 64;

/// Answers `request` with the handler of the route that matches it. The reply is
/// finished by `conclude()`.
fn answer(lua: &Lua, session: &Rc<Session>, serving: &Shared, request: &http::Request) -> Result<()> {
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
        Ok((Handler::Page(model), params)) => match model.page(&params[params.len() - 1].1, &query(&request.query)) {
            Some(Ok(stream)) => lua
                .create_userdata(stream)
                .map_err(anyhow::Error::from)
                .and_then(|stream| reply(session, request, Value::UserData(stream), 200, Vec::new())),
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
fn conclude(request: http::Request, outcome: Result<()>) {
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
                eprintln!("hawk: {} {}: {error:#}", request.method, request.path);
                request.reply.fail(500, &root(&error), None)
            }
        },
    };
    let asked = match request.query.is_empty() {
        true => request.path.clone(),
        false => format!("{}?{}", request.path, request.query),
    };
    eprintln!(
        "{} {} {} {} {}ms {}",
        jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ"),
        request.method,
        asked,
        status,
        request.received.elapsed().as_millis(),
        size(sent)
    );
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
            let input = Input::Bytes("the request body".to_string(), body.clone());
            let schema = match &options {
                Some(options) => options.get::<Option<mlua::AnyUserData>>("schema")?,
                None => None,
            };
            let Some(schema) = schema else {
                return Stream::read(&reader, input, options, format);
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
            let rows = Stream::read(&reader, input, Some(rest), format)?.conform(schema);
            checked(&reader, &rows)?;
            Ok(rows)
        })?,
    )?;
    let returned = handler.call::<MultiValue>(req)?;
    let returned = returned.into_iter().next().unwrap_or(Value::Nil);
    reply(session, request, returned, 200, Vec::new())
}

/// Reads `rows`, a request body conformed to a schema, to the end, so that a body
/// that does not fit fails before the handler writes any of it.
fn checked(session: &Rc<Session>, rows: &Stream) -> mlua::Result<()> {
    let check = Rc::new(Session::new(session.env.clone(), session.header, None));
    let nowhere = crate::io::Shared(Arc::new(std::sync::Mutex::new(std::io::sink())));
    check.write(
        rows.rebound(&check).node(),
        Output::Writer(nowhere),
        Some(Format::Json),
        Look::default(),
    );
    check.execute().map_err(|error| match crate::schema::invalid(&error) {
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

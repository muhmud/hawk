//! Models: `server:model("/data", { orders = orders })` answers `POST /data` with
//! what a query sent as the body gives, and `GET /data/orders` with the rows of one
//! stream, paged by `limit` and `offset`.
//!
//! Glossary:
//!   model    the streams a server lets clients query, by name, e.g.
//!            `{ orders = orders }`
//!   query    hawk Lua that a client sends, which sees the model's streams, e.g.
//!            `orders:where "qty > 5":head(10)`
//!   sandbox  the names a query sees: the model's streams, `from()`, hawk's functions
//!            from `pure()`, and the parts of Lua's library that have no effect
//!   limits   how long a query may run, how much memory its Lua may use, and the most
//!            rows an answer has
//!
//! NOTE: a query runs on the program's thread, so other requests wait for it. Its
//! `timeout` bounds how long.

use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mlua::{chunk::ChunkMode, Function, HookTriggers, Lua, Table, Value, VmState};

use super::plan::Session;
use super::stream::Stream;

/// The limits of a query when the model does not set them.
pub(super) const TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MEMORY: usize = 256 << 20;

/// How long Lua from a client may run and how much memory it may use.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub timeout: Duration,
    /// The most memory Lua may use, beyond what it used before.
    pub memory: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            timeout: TIMEOUT,
            memory: MEMORY,
        }
    }
}

impl Limits {
    /// Takes the option `key` of a model or a peer's store, and gives whether it is a
    /// limit.
    pub fn set(&mut self, key: &str, value: &Value) -> Result<bool, String> {
        let bad = || format!("bad value for {key}: {}", value.to_string().unwrap_or_default());
        match (key, value) {
            ("timeout", Value::Integer(_) | Value::Number(_) | Value::String(_)) => {
                let text = value.to_string().map_err(|_| bad())?;
                self.timeout = crate::server::interval(&text).map_err(|error| format!("timeout: {error}"))?;
            }
            ("memory", Value::Integer(bytes)) if *bytes > 0 => self.memory = *bytes as usize,
            ("memory", Value::String(text)) => {
                self.memory = crate::size(&text.to_str().map_err(|_| bad())?)?;
            }
            ("timeout" | "memory", _) => return Err(bad()),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// A page of a model's stream, and what `Content-Range` needs to describe it.
pub(super) struct Paged {
    pub page: Stream,
    /// The stream unpaged, which `Prefer: count=exact` counts.
    pub whole: Stream,
    pub offset: u64,
    pub limit: Option<u64>,
}

/// The streams that `server:model()` serves, with the limits of its queries.
pub(super) struct Model {
    /// Sorted by name.
    streams: Vec<(String, Stream)>,
    /// The most rows an answer has.
    limit: Option<u64>,
    limits: Limits,
}

impl Model {
    /// `model(path, streams [, options])`, checked when it is called.
    pub fn new(streams: Table, options: Option<Table>) -> mlua::Result<Model> {
        let failed = |message: String| mlua::Error::runtime(format!("model: {message}"));
        let mut named = Vec::new();
        for pair in streams.pairs::<Value, Value>() {
            match pair? {
                (Value::String(name), Value::UserData(data)) if data.is::<Stream>() => {
                    let name = name.to_str()?.to_string();
                    if !identifier(&name) {
                        return Err(failed(format!("\"{name}\" is not a name a query can use")));
                    }
                    named.push((name, data.borrow::<Stream>()?.clone()));
                }
                (name, value) => {
                    return Err(failed(format!(
                        "a model holds streams by name, not {} = {}",
                        name.to_string()?,
                        value.type_name()
                    )))
                }
            }
        }
        if named.is_empty() {
            return Err(failed("a model holds at least one stream".to_string()));
        }
        named.sort_by(|a, b| a.0.cmp(&b.0));
        let mut model = Model {
            streams: named,
            limit: None,
            limits: Limits::default(),
        };
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            if model.limits.set(&key, &value).map_err(failed)? {
                continue;
            }
            match key.as_str() {
                "limit" => match value {
                    Value::Integer(limit) if limit > 0 => model.limit = Some(limit as u64),
                    value => {
                        let shown = value.to_string().unwrap_or_default();
                        return Err(failed(format!("bad value for limit: {shown}")));
                    }
                },
                key => {
                    return Err(failed(format!(
                        "unknown option \"{key}\"; it takes limit, timeout and memory"
                    )))
                }
            }
        }
        Ok(model)
    }

    /// The names of the model's streams.
    pub fn names(&self) -> Vec<String> {
        self.streams.iter().map(|(name, _)| name.clone()).collect()
    }

    /// The model's streams with their names, sorted by name.
    pub fn streams(&self) -> impl Iterator<Item = (&str, &Stream)> {
        self.streams.iter().map(|(name, stream)| (name.as_str(), stream))
    }

    /// The most rows an answer has, if the model sets it.
    pub fn limit(&self) -> Option<u64> {
        self.limit
    }

    /// The rows of the stream called `name`, paged by `query`, the names and values of
    /// a query string. `None` if the model has no such stream, and `Err` says why the
    /// query string is refused.
    pub fn page(&self, name: &str, query: &[(String, String)]) -> Option<Result<Paged, String>> {
        let (_, whole) = self.streams.iter().find(|(known, _)| known == name)?;
        let mut stream = whole.clone();
        let mut limit = self.limit;
        let mut offset = None;
        for (parameter, value) in query {
            let count = match (parameter.as_str(), value.parse::<u64>()) {
                ("limit" | "offset", Ok(count)) => count,
                ("limit" | "offset", Err(_)) => {
                    return Some(Err(format!("{parameter} is a whole number, not \"{value}\"")))
                }
                _ => return Some(Err(format!("a page takes only limit and offset, not \"{parameter}\""))),
            };
            match parameter.as_str() {
                "limit" => limit = Some(self.limit.map_or(count, |most| count.min(most))),
                _ => offset = Some(count),
            }
        }
        if let Some(offset) = offset {
            stream = stream.skip(offset);
        }
        if let Some(limit) = limit {
            stream = stream.head(limit);
        }
        Some(Ok(Paged {
            page: stream,
            whole: whole.clone(),
            offset: offset.unwrap_or(0),
            limit,
        }))
    }

    /// Starts a query within the model's limits, which hold until the `Query` is
    /// dropped. `program` is the session of the program that made the model.
    pub fn enter<'a>(&self, lua: &'a Lua, program: &Session) -> mlua::Result<Query<'a>> {
        let mut query = Query::enter(lua, program, self.limits, |session| {
            for (name, stream) in &self.streams {
                session.env().set(name.as_str(), stream.rebound(session))?;
            }
            Ok(())
        })?;
        query.limit = self.limit;
        Ok(query)
    }
}

impl<'a> Query<'a> {
    /// Starts a query within `limits`, in a sandbox that `fill` adds names to.
    pub fn enter(
        lua: &'a Lua,
        program: &Session,
        limits: Limits,
        fill: impl FnOnce(&Rc<Session>) -> mlua::Result<()>,
    ) -> mlua::Result<Query<'a>> {
        let session = Rc::new(Session::confined(lua.create_table()?, program.header));
        super::sandbox(lua, &session)?;
        fill(&session)?;
        let names = (
            lua.named_registry_value::<Value>(super::ENVIRONMENT)?,
            lua.named_registry_value::<Value>(super::row::GLOBALS)?,
        );
        lua.set_named_registry_value(super::ENVIRONMENT, session.env())?;
        lua.set_named_registry_value(super::row::GLOBALS, session.env())?;
        let generation = watch(limits.timeout);
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(10_000),
            |_, _| match crate::io::cancelled() {
                true => Err(mlua::Error::runtime(crate::io::CANCELLED)),
                false => Ok(VmState::Continue),
            },
        )?;
        let memory = lua.set_memory_limit(lua.used_memory().saturating_add(limits.memory))?;
        Ok(Query {
            limits,
            limit: None,
            lua,
            session,
            names,
            memory,
            generation,
        })
    }
}

/// A query being answered; see `Model::enter()`.
pub(super) struct Query<'a> {
    limits: Limits,
    /// The most rows that `run()` gives.
    limit: Option<u64>,
    lua: &'a Lua,
    /// The session the query's streams belong to, whose `env` is its sandbox.
    pub session: Rc<Session>,
    /// What the registry held under `ENVIRONMENT` and `row::GLOBALS` before.
    names: (Value, Value),
    /// The memory limit of Lua before.
    memory: usize,
    /// The number `watch()` gave.
    generation: u64,
}

/// What a client is told of a request that it cancelled.
pub(super) const CANCELLED: &str = "the request was cancelled";

impl Query<'_> {
    /// A function for any thread that cancels the query, and does nothing once it ends.
    pub fn canceller(&self) -> impl FnOnce() + Send + 'static {
        let stop = stops(self.generation);
        move || stop(Stopped::Cancelled)
    }

    /// The function that `text` is the body of, which sees the sandbox.
    pub fn load(&self, text: &str) -> mlua::Result<Function> {
        self.lua
            .load(text)
            .set_name("=query")
            .set_mode(ChunkMode::Text)
            .set_environment(self.session.env().clone())
            .into_function()
    }

    /// Runs `text`, a query, as an expression if it is one and otherwise as
    /// statements, and gives the first value it returns. A stream is cut to the
    /// model's `limit`.
    pub fn run(&self, text: &str) -> mlua::Result<Value> {
        let function = self.load(&format!("return {text}")).or_else(|_| self.load(text))?;
        let returned = function
            .call::<mlua::MultiValue>(())?
            .into_iter()
            .next()
            .unwrap_or(Value::Nil);
        match (&returned, self.limit) {
            (Value::UserData(data), Some(limit)) if data.is::<Stream>() => {
                let stream = data.borrow::<Stream>()?.head(limit);
                Ok(Value::UserData(self.lua.create_userdata(stream)?))
            }
            _ => Ok(returned),
        }
    }

    /// Whether `error`, which the query failed with, is that it was stopped or used too much
    /// memory.
    pub fn over(&self, error: &anyhow::Error) -> bool {
        stopped(self.generation).is_some() || memory(error)
    }

    /// What a client is told about `error`, which the query or its rows failed with.
    pub fn explained(&self, error: &anyhow::Error) -> String {
        let memory = memory(error);
        match stopped(self.generation) {
            Some(Stopped::Expired) => {
                return format!("the query ran past its limit of {}", seconds(self.limits.timeout))
            }
            Some(Stopped::Cancelled) => return CANCELLED.to_string(),
            None => {}
        }
        if memory {
            return format!(
                "the query used more than its {} of memory",
                crate::page::bytes(self.limits.memory)
            );
        }
        let text = error.root_cause().to_string();
        text.lines().next().unwrap_or_default().to_string()
    }
}

/// Whether `error` is that Lua used more memory than it was let.
pub(super) fn memory(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(cause.downcast_ref::<mlua::Error>(), Some(mlua::Error::MemoryError(_)))
            || cause.to_string() == "not enough memory"
    })
}

impl Drop for Query<'_> {
    fn drop(&mut self) {
        let _ = self.lua.set_memory_limit(self.memory);
        self.lua.remove_hook();
        unwatch();
        let _ = self.lua.set_named_registry_value(super::ENVIRONMENT, &self.names.0);
        let _ = self.lua.set_named_registry_value(super::row::GLOBALS, &self.names.1);
        // The sandbox holds streams and functions that hold `session`, which holds the
        // sandbox, so neither Lua nor Rust would free it.
        let _ = self.session.env().clear();
    }
}

/// What a thread watches, one query at a time. A query is cancelled through the
/// `crate::io::Stopper` that its thread obeys, which reading loops and the Lua hook check.
#[derive(Default)]
struct Watching {
    /// The number of the query being watched, and why it was stopped, if it was.
    query: Mutex<(u64, Option<Stopped>)>,
    /// What ends that query once its time is up.
    timer: Mutex<Option<tokio::task::AbortHandle>>,
}

thread_local! {
    static WATCHING: Arc<Watching> = Arc::default();
}

impl Watching {
    fn query(&self) -> MutexGuard<'_, (u64, Option<Stopped>)> {
        self.query.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn timer(&self, next: Option<tokio::task::AbortHandle>) {
        let mut timer = self.timer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(before) = std::mem::replace(&mut *timer, next) {
            before.abort();
        }
    }
}

/// Why a query was stopped.
#[derive(Clone, Copy, PartialEq)]
enum Stopped {
    /// It ran past its `timeout`.
    Expired,
    /// The client that sent it asked.
    Cancelled,
}

/// Cancels the query that starts now once `timeout` passes, unless `unwatch()` is
/// called first. Gives the number of the query.
pub(super) fn watch(timeout: Duration) -> u64 {
    let watching = WATCHING.with(Arc::clone);
    let generation = {
        let mut query = watching.query();
        *query = (query.0 + 1, None);
        crate::io::cancel(false);
        query.0
    };
    let stop = stops(generation);
    let expiry = crate::server::runtime().spawn(async move {
        tokio::time::sleep(timeout).await;
        stop(Stopped::Expired);
    });
    watching.timer(Some(expiry.abort_handle()));
    generation
}

/// A watch of work that is not a query of Lua's, which ends as it is dropped. See
/// `watch()`.
pub(super) struct Watch {
    generation: u64,
    timeout: Duration,
}

impl Watch {
    pub fn new(timeout: Duration) -> Watch {
        Watch {
            generation: watch(timeout),
            timeout,
        }
    }

    /// A function for any thread that cancels the work.
    pub fn canceller(&self) -> impl FnOnce() + Send + 'static {
        let stop = stops(self.generation);
        move || stop(Stopped::Cancelled)
    }

    /// Whether the work ran past its timeout.
    pub fn expired(&self) -> bool {
        expired(self.generation)
    }

    /// What a client is told if the work was stopped.
    pub fn stopped(&self) -> Option<String> {
        Some(match stopped(self.generation)? {
            Stopped::Expired => format!("the statement ran past its limit of {}", seconds(self.timeout)),
            Stopped::Cancelled => CANCELLED.to_string(),
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unwatch();
    }
}

/// What stops this thread's query numbered `generation`, from any thread, if it is still
/// being answered.
fn stops(generation: u64) -> impl Fn(Stopped) + Send + 'static {
    let (watching, stopper) = (WATCHING.with(Arc::clone), crate::io::Stopper::obeyed());
    move |why| {
        let mut query = watching.query();
        if query.0 == generation && query.1.is_none() {
            query.1 = Some(why);
            stopper.stop(true);
        }
    }
}

/// Ends the watch of the query being answered, so that its timer does nothing.
pub(super) fn unwatch() {
    let watching = WATCHING.with(Arc::clone);
    watching.timer(None);
    let mut query = watching.query();
    query.0 += 1;
    crate::io::cancel(false);
}

/// Whether the query numbered `generation` ran out of time.
pub(super) fn expired(generation: u64) -> bool {
    stopped(generation) == Some(Stopped::Expired)
}

fn stopped(generation: u64) -> Option<Stopped> {
    let watching = WATCHING.with(Arc::clone);
    let query = watching.query();
    query.1.filter(|_| query.0 == generation)
}

/// `duration` as a limit is written, e.g. `30s` or `1.5s`.
pub(super) fn seconds(duration: Duration) -> String {
    format!("{}s", duration.as_secs_f64())
}

/// Whether `name` is a Lua name that is not a keyword.
fn identifier(name: &str) -> bool {
    const KEYWORDS: [&str; 22] = [
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil",
        "not", "or", "repeat", "return", "then", "true", "until", "while",
    ];
    let mut letters = name.chars();
    letters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && letters.all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
        && !KEYWORDS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_one_thread_stops_its_workers_and_no_other_thread() {
        let cancelled = |stopped: bool| {
            std::thread::spawn(move || {
                crate::io::Stopper::default().obey();
                let watch = Watch::new(std::time::Duration::from_secs(60));
                if stopped {
                    let cancel = watch.canceller();
                    std::thread::spawn(cancel).join().unwrap();
                }
                let workers = crate::sort::spread(vec![(), ()], |()| crate::io::cancelled());
                (crate::io::cancelled(), workers, watch.stopped())
            })
        };
        let (one, other) = (cancelled(true), cancelled(false));
        assert_eq!(
            one.join().unwrap(),
            (true, vec![true, true], Some(CANCELLED.to_string()))
        );
        assert_eq!(other.join().unwrap(), (false, vec![false, false], None));
    }

    /// Once a query is answered, nothing holds its session, its sandbox or what the
    /// query made, so a server's memory stays flat however many queries it answers.
    #[test]
    fn a_query_leaves_nothing_behind() {
        let lua = Lua::new();
        let program = Rc::new(Session::new(lua.create_table().unwrap(), None, None));
        let rows = lua.load("{ { qty = 1 }, { qty = 2 } }").eval::<Table>().unwrap();
        let streams = lua.create_table().unwrap();
        streams.set("orders", Stream::from(&program, rows).unwrap()).unwrap();
        let model = Model::new(streams, None).unwrap();
        let query = model.enter(&lua, &program).unwrap();
        let session = Rc::downgrade(&query.session);
        let returned = query.run("orders:select { n = count() }").unwrap();
        drop(returned);
        drop(query);
        lua.gc_collect().unwrap();
        lua.gc_collect().unwrap();
        assert!(session.upgrade().is_none());
    }
}

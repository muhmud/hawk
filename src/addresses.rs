//! The addresses that the program serves, and which of its Luas answers what comes to them.
//!
//! Glossary:
//!   crew     the Luas that run one part of the program: the copies that `workers(n)` makes, or
//!            the one of a part that does not call it
//!   number   of a server, by which every Lua and connection knows it
//!
//! A server is the program's: each part that serves its address adds routes or stores. A
//! request goes to the crew that has its route, and to whichever of the crew is free. A
//! connection of `hawk://` or SQL stays with one Lua that offers the store it opened.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::http::Request;
use crate::server::{self, Event, Lane};
use crate::store::turn;
use crate::wire::server::Token;

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text(String),
    Param(String),
}

/// What a route serves, as `server:openapi()` describes it.
#[derive(Clone)]
pub enum About {
    Function,
    /// A route of `server:crud()`, whose path has the key if it is `keyed`.
    Crud {
        name: String,
        schema: Arc<crate::schema::Schema>,
        keyed: bool,
    },
    /// A model, which has streams of these names.
    Query(Vec<String>),
    /// The pages of a model's streams, which the last param names.
    Page(Vec<String>),
    OpenApi,
    /// A page for a person, which the OpenAPI document leaves out.
    Html,
    /// An MCP endpoint, which the OpenAPI document leaves out.
    Mcp,
    /// An XMLA endpoint, which the OpenAPI document leaves out.
    Xmla,
}

/// The origins a server lets browsers read its responses from: any, as
/// `{ cors = "*" }` gives, or those listed.
#[derive(Clone, PartialEq)]
pub enum Cors {
    Any,
    Origins(Vec<String>),
}

/// See the glossary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Crew(usize);

#[derive(Clone)]
pub struct Route {
    crew: Crew,
    /// The name of the crew's part, e.g. `api`.
    by: Arc<str>,
    pub method: &'static str,
    pub pattern: Vec<Part>,
    pub about: About,
}

struct Address {
    asked: Asked,
    /// The Luas that serve it, in the order they began to.
    lanes: Vec<(Lane, Crew)>,
    routes: Vec<Route>,
    /// The stores that the Luas offer, by the name that peers use.
    stores: Vec<(String, Lane)>,
    /// Goes up with each connection, so that they are spread over the Luas that offer a store.
    next: usize,
    open: bool,
    cors: Option<Cors>,
    token: Token,
}

/// By which a later `serve()` finds the server again.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    At(String),
    /// An address with port 0, which is another server each time. The copies of a part share
    /// the one that each of them asked for at the same point.
    Any(String, Crew, usize),
}

/// What `serve()` gives a server, if anything.
#[derive(Default)]
pub struct Settings {
    pub cors: Option<Cors>,
    /// What peers have to show.
    pub token: Option<String>,
}

static ADDRESSES: Mutex<Vec<Address>> = Mutex::new(Vec::new());

fn addresses() -> MutexGuard<'static, Vec<Address>> {
    ADDRESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The number of the server that `asked` gives, which `listen` makes if there is none. Says
/// whether it did. Fails if another Lua gave it other settings.
pub fn serve(
    asked: Asked,
    settings: Settings,
    listen: impl FnOnce(usize, Token) -> Result<()>,
) -> Result<(usize, bool)> {
    let me = (server::lane(), crew());
    let mut addresses = addresses();
    if let Some(number) = addresses.iter().position(|known| known.open && known.asked == asked) {
        let known = &mut addresses[number];
        let mut token = known.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if known.lanes.iter().all(|lane| *lane == me) {
            known.cors = settings.cors;
            *token = settings.token;
            return Ok((number, false));
        }
        if settings.cors.is_some() && settings.cors != known.cors {
            bail!("another part of the program serves the address with other cors");
        }
        if settings.token.is_some() && settings.token != *token {
            bail!("another part of the program serves the address with another token");
        }
        if !known.lanes.contains(&me) {
            known.lanes.push(me);
        }
        return Ok((number, false));
    }
    let number = addresses.len();
    let token: Token = Arc::new(Mutex::new(settings.token));
    addresses.push(Address {
        asked,
        lanes: vec![me],
        routes: Vec::new(),
        stores: Vec::new(),
        next: 0,
        open: true,
        cors: settings.cors,
        token: token.clone(),
    });
    // NOTE: the first connection may come before `listen` returns, and asks for the lock.
    drop(addresses);
    let listening = listen(number, token);
    if listening.is_err() {
        close(number);
    }
    listening.map(|()| (number, true))
}

/// Ends server `number` for every Lua.
pub fn close(number: usize) {
    crate::http::close(number);
    let address = &mut addresses()[number];
    address.open = false;
    address.routes.clear();
    address.stores.clear();
}

pub fn cors(number: usize) -> Option<Cors> {
    addresses()[number].cors.clone()
}

/// Notes a route of this thread's crew. Fails if another crew has it, or the server has ended.
pub fn route(number: usize, method: &'static str, pattern: &[Part], about: About) -> Result<()> {
    let crew = crew();
    let address = &mut addresses()[number];
    if !address.open {
        bail!("the server has stopped");
    }
    let route = Route {
        crew,
        by: turn::my_name(),
        method,
        pattern: pattern.to_vec(),
        about,
    };
    let same = |known: &&mut Route| known.method == method && alike(&known.pattern, pattern);
    match address.routes.iter_mut().find(same) {
        Some(known) if known.crew != crew => {
            bail!(
                "the part {} has a route for {method} {} already",
                known.by,
                shown(pattern)
            )
        }
        Some(known) if known.pattern == pattern => *known = route,
        _ => address.routes.push(route),
    }
    Ok(())
}

/// The routes of every part, in the order they were added.
pub fn routes(number: usize) -> Vec<Route> {
    addresses()[number].routes.clone()
}

/// Notes that this thread offers the store `name`.
pub fn offer(number: usize, name: &str) {
    let lane = server::lane();
    let stores = &mut addresses()[number].stores;
    if !stores.iter().any(|(known, by)| known == name && *by == lane) {
        stores.push((name.to_string(), lane));
    }
}

/// The methods of the routes that match `path`.
pub fn methods(number: usize, path: &str) -> Vec<&'static str> {
    let addresses = addresses();
    let routes = addresses[number].routes.iter();
    let matching = routes.filter(|route| matched(&route.pattern, path).is_some());
    matching.map(|route| route.method).collect()
}

/// The Lua that a new connection to the store `name` stays with, or none if no Lua offers it.
fn offers(number: usize, name: &str) -> Option<Lane> {
    let address = &mut addresses()[number];
    let offers = address.stores.iter().filter(|(known, _)| known == name);
    let lanes: Vec<Lane> = offers.map(|(_, lane)| *lane).collect();
    let lane = *lanes.get(address.next % lanes.len().max(1))?;
    address.next += 1;
    Some(lane)
}

/// `offers()`, or the first Lua of the server if none of them offers it, which refuses the
/// connection. That is known only once every part is up.
pub async fn opened(number: usize, name: &str) -> Lane {
    if let Some(lane) = offers(number, name) {
        return lane;
    }
    server::up().await;
    offers(number, name).unwrap_or_else(|| first(number).0)
}

fn first(number: usize) -> (Lane, Crew) {
    addresses()[number].lanes[0]
}

/// A Lua of the crew that answers a request, or none if there is no such route.
fn answers(number: usize, method: &str, path: &str) -> Option<(Lane, Crew)> {
    let addresses = addresses();
    let address = &addresses[number];
    let first = address.lanes[0];
    if server::is_up() && address.lanes.iter().all(|(_, crew)| *crew == first.1) {
        return Some(first);
    }
    let mut routes = address.routes.iter().filter(|route| route.method == method);
    let route = routes.find(|route| matched(&route.pattern, path).is_some())?;
    address.lanes.iter().find(|(_, crew)| *crew == route.crew).copied()
}

/// Gives `request` to a Lua that answers it, and says whether one takes it. One that no route
/// matches goes to the first Lua of the server once every part is up.
pub async fn send(request: Request) -> bool {
    let number = request.server;
    let mut found = answers(number, &request.method, &request.path);
    if found.is_none() {
        server::up().await;
        found = answers(number, &request.method, &request.path);
    }
    let (lane, crew) = found.unwrap_or_else(|| first(number));
    match queue(crew) {
        Some(queue) => queue.push(request),
        None => lane.send(Event::Request(request)),
    }
}

thread_local! {
    static CREW: std::cell::Cell<Crew> = const { std::cell::Cell::new(Crew(0)) };
}

/// The crew of this thread.
pub fn crew() -> Crew {
    CREW.get()
}

/// Has this thread be one of the crew of part `number`.
pub fn enlist(number: usize) {
    CREW.set(Crew(number));
}

/// The requests of a crew that has several Luas, which wait for one that is free.
#[derive(Default)]
pub struct Queue(Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    requests: VecDeque<Request>,
    /// The Luas that wait for an event.
    idle: Vec<Lane>,
}

static QUEUES: Mutex<Vec<(Crew, Arc<Queue>)>> = Mutex::new(Vec::new());

fn queues() -> MutexGuard<'static, Vec<(Crew, Arc<Queue>)>> {
    QUEUES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn queue(crew: Crew) -> Option<Arc<Queue>> {
    let queues = queues();
    queues
        .iter()
        .find(|(known, _)| *known == crew)
        .map(|(_, queue)| queue.clone())
}

/// Says that the crew of this thread has several Luas. NOTE: it does before any of them serves.
pub fn share_requests() {
    let mut queues = queues();
    if !queues.iter().any(|(known, _)| *known == crew()) {
        queues.push((crew(), Arc::default()));
    }
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, request: Request) -> bool {
        let mut waiting = self.lock();
        waiting.requests.push_back(request);
        // The last to become idle still has what it used in its processor's cache.
        let idle = waiting.idle.pop();
        drop(waiting);
        idle.is_none_or(|lane| lane.send(Event::Waiting))
    }
}

/// The events of this thread, with the requests for its crew.
pub struct Events {
    receiver: Receiver<Event>,
    queue: Option<Arc<Queue>>,
}

impl Events {
    /// None if nothing that this thread runs has asked for events.
    pub fn take() -> Option<Events> {
        Some(Events {
            receiver: server::take_events()?,
            queue: queue(crew()),
        })
    }

    pub fn try_recv(&self) -> std::result::Result<Event, TryRecvError> {
        loop {
            match self.receiver.try_recv() {
                // The request is taken below, unless another Lua has it.
                Ok(Event::Waiting) => {}
                Err(TryRecvError::Empty) => {
                    let next = self.queue.as_ref().and_then(|queue| queue.lock().requests.pop_front());
                    return next.map(Event::Request).ok_or(TryRecvError::Empty);
                }
                other => return other,
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> std::result::Result<Event, RecvTimeoutError> {
        let Some(queue) = &self.queue else {
            return self.receiver.recv_timeout(timeout);
        };
        let (until, lane) = (Instant::now() + timeout, server::lane());
        loop {
            match self.try_recv() {
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
                Ok(event) => return Ok(event),
            }
            {
                // NOTE: whether a request waits is asked under the lock that `push()` takes, so
                // that none is left while this Lua is idle.
                let mut waiting = queue.lock();
                if !waiting.requests.is_empty() {
                    continue;
                }
                waiting.idle.push(lane);
            }
            let event = self
                .receiver
                .recv_timeout(until.saturating_duration_since(Instant::now()));
            queue.lock().idle.retain(|idle| *idle != lane);
            match event {
                Ok(Event::Waiting) => {}
                // `push()` may have chosen this Lua as the wait ended.
                Err(RecvTimeoutError::Timeout) => return self.try_recv().map_err(|_| RecvTimeoutError::Timeout),
                other => return other,
            }
        }
    }
}

/// Whether two patterns match the same paths.
fn alike(a: &[Part], b: &[Part]) -> bool {
    let same = |(a, b): (&Part, &Part)| match (a, b) {
        (Part::Param(_), Part::Param(_)) => true,
        (a, b) => a == b,
    };
    a.len() == b.len() && a.iter().zip(b).all(same)
}

/// The path that `pattern` matches, with `{name}` for each param, e.g. `/orders/{id}`.
pub fn shown(pattern: &[Part]) -> String {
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

/// The parts of a route's path, e.g. `/orders/{customer}`.
pub fn pattern(path: &str) -> std::result::Result<Vec<Part>, String> {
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
pub fn matched(pattern: &[Part], path: &str) -> Option<Vec<(String, String)>> {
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
pub fn decoded(text: &str, plus: bool) -> String {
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
}

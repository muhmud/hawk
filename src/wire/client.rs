//! A connection to a hawk that serves a store, for `connect()` and for a program in
//! Rust.
//!
//! Glossary:
//!   in flight  a request that is sent and has no whole reply yet
//!   ticket     the id of a request, which `start()` gives and `finish()` takes
//!
//! NOTE: nothing reads the connection between calls. Rows then wait for the window, but
//! the server gives up on a peer that takes nothing of other replies for
//! `http::PATIENCE`, once they fill the buffers of the connection.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::{
    unpack, Frame, Kind, Request, Texts, COUNTED, HEAD, LARGEST_BLOCK, LARGEST_FRAME, LAST, MOST_WAITING, WHOLE, WINDOW,
};
use crate::blocks::Blocks;
use crate::record::Layout;
use crate::store::codec::Reader;
use crate::value::Value;

/// How long a request waits for its reply when the program does not say.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// How often a wait looks for a cancelled entry of the REPL.
const WOKEN: Duration = Duration::from_millis(100);

/// The most requests in flight, after which the next waits for a reply.
const MOST_IN_FLIGHT: usize = MOST_WAITING - 1;

/// What a request gave.
pub enum Reply {
    /// The values that a program returned, or the one that any other request gives.
    Values(Vec<Value<'static>>),
    Rows(Layout, Box<Blocks>),
}

/// The rows of a reply as they come.
struct Receiving {
    layout: Layout,
    blocks: Blocks,
    /// The pieces so far of the next block.
    pieces: Vec<u8>,
}

/// A request whose reply nobody has taken. A failure is its message.
enum Slot {
    InFlight {
        rows: Option<Box<Receiving>>,
        wanted: Wanted,
    },
    Done(Result<Reply, String>),
}

/// What is kept of a reply once it comes.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    Whole,
    /// Only that it failed, for `settle()`.
    Failure,
    Nothing,
}

/// A connection to a server. One that breaks fails every request in flight, as the
/// server may have run them, and the next request connects again.
pub struct Client {
    url: String,
    host: String,
    store: String,
    token: String,
    compress: bool,
    timeout: Duration,
    stream: Option<TcpStream>,
    received: Received,
    texts: Texts,
    /// The ticket of the next request.
    next: u32,
    slots: BTreeMap<u32, Slot>,
    in_flight: usize,
    /// The first failure of a request that was forgotten, until `settle()` gives it.
    lost: Option<(u32, String)>,
    /// The ticket that was next when `settle()` last returned.
    settled: u32,
}

impl Client {
    /// Connects to `url`, e.g. `hawk://:7070/shop`, and opens its store. With `compress`,
    /// the server compresses rows, which pays over a network and not on one machine.
    pub fn connect(url: &str, token: &str, timeout: Duration, compress: bool) -> Result<Client> {
        let (host, store) = super::address(url)?;
        ensure!(!store.is_empty(), "\"{url}\" names no store, as hawk://:7070/shop does");
        let mut client = Client {
            url: url.to_string(),
            host,
            store: store.to_string(),
            token: token.to_string(),
            compress,
            timeout,
            stream: None,
            received: Received::default(),
            texts: Texts::default(),
            next: 0,
            slots: BTreeMap::new(),
            in_flight: 0,
            lost: None,
            settled: 0,
        };
        client.open()?;
        Ok(client)
    }

    /// Another connection to the same store.
    pub fn again(&self) -> Result<Client> {
        self.another()()
    }

    /// What `again()` does, for another thread.
    pub(super) fn another(&self) -> impl FnOnce() -> Result<Client> + Send + 'static {
        let (url, token, timeout, compress) = (self.url.clone(), self.token.clone(), self.timeout, self.compress);
        move || Client::connect(&url, &token, timeout, compress)
    }

    /// Takes the connection, for a feed whose request was started.
    ///
    /// NOTE: it has to be called within the runtime of the network.
    pub(super) fn detach(&mut self) -> Result<Socket> {
        let stream = self.stream.take().context("the connection is closed")?;
        stream.set_nonblocking(true)?;
        Ok(Socket {
            url: self.url.clone(),
            stream: tokio::net::TcpStream::from_std(stream)?,
            received: std::mem::take(&mut self.received),
            patience: self.timeout,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn open(&mut self) -> Result<()> {
        let failed = || format!("cannot connect to {}", self.url);
        let address = self
            .host
            .to_socket_addrs()
            .with_context(failed)?
            .next()
            .with_context(failed)?;
        super::local(&address)?;
        let stream = TcpStream::connect_timeout(&address, self.timeout).with_context(failed)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(WOKEN))?;
        stream.set_write_timeout(Some(self.timeout))?;
        self.stream = Some(stream);
        self.received = Received::default();
        self.texts = Texts::default();
        let hello = Request::Hello {
            token: self.token.clone(),
            store: self.store.clone(),
            compress: self.compress,
        };
        let opened = self.write(&hello).and_then(|ticket| self.finish(ticket));
        if let Err(error) = &opened {
            self.broke(&format!("{error:#}"));
        }
        opened.map(|_| ())
    }

    /// Sends `request` and gives its reply. A failure on the server is an error with its
    /// message.
    pub fn send(&mut self, request: &Request) -> Result<Reply> {
        let ticket = self.start(request)?;
        self.finish(ticket)
    }

    /// Sends `request`, whose reply `finish()` gives. The server runs requests in the
    /// order they are started. It waits only if `MOST_IN_FLIGHT` are in flight.
    pub fn start(&mut self, request: &Request) -> Result<u32> {
        let deadline = Instant::now() + self.timeout;
        while self.in_flight >= MOST_IN_FLIGHT {
            self.read(deadline)?;
        }
        if self.stream.is_none() {
            self.open()?;
        }
        self.write(request)
    }

    /// The reply to the request that `ticket` is of, once. If it does not come in time,
    /// the request is cancelled. Each frame of it that comes starts the time again.
    pub fn finish(&mut self, ticket: u32) -> Result<Reply> {
        let mut deadline = Instant::now() + self.timeout;
        loop {
            match self.slots.get(&ticket) {
                Some(Slot::InFlight { .. }) => {}
                Some(Slot::Done(_)) => {
                    let Some(Slot::Done(outcome)) = self.slots.remove(&ticket) else {
                        unreachable!("the slot is done");
                    };
                    return outcome.map_err(|message| anyhow!(message));
                }
                None => bail!("the reply was taken"),
            }
            match self.read(deadline) {
                Ok(id) if id == ticket => deadline = Instant::now() + self.timeout,
                Err(error) if self.stream.is_some() => {
                    self.cancel(ticket);
                    self.drop_slot(ticket, Wanted::Nothing);
                    return Err(error);
                }
                _ => {}
            }
        }
    }

    /// Waits for every request in flight, and fails with the first failure of a request
    /// started since it was last called, unless `finish()` gave that one.
    pub fn settle(&mut self) -> Result<()> {
        while self.in_flight > 0 {
            if let Err(error) = self.read(Instant::now() + self.timeout) {
                if self.stream.is_some() {
                    self.cancel_all();
                    return Err(error);
                }
            }
        }
        let since = std::mem::replace(&mut self.settled, self.next);
        let kept = self.slots.range(since..).find_map(|(ticket, slot)| match slot {
            Slot::Done(Err(message)) => Some((*ticket, message.clone())),
            _ => None,
        });
        match self.lost.take().into_iter().chain(kept).min() {
            Some((_, message)) => Err(anyhow!(message)),
            None => Ok(()),
        }
    }

    /// Asks the server to stop the request that `ticket` is of, if it is in flight. It
    /// still has a reply: a failure, or what it gave if it had run.
    pub fn cancel(&mut self, ticket: u32) {
        let Some(Slot::InFlight { .. }) = self.slots.get(&ticket) else {
            return;
        };
        let Some(stream) = &mut self.stream else {
            return;
        };
        if let Err(error) = stream.write_all(&super::cancel(ticket)) {
            self.broke(&format!("the connection to {} broke: {error}", self.url));
        }
    }

    fn cancel_all(&mut self) {
        let tickets: Vec<u32> = self.slots.keys().copied().collect();
        tickets.into_iter().for_each(|ticket| self.cancel(ticket));
    }

    /// Says that `finish()` will not be called for `ticket`. Its failure is kept for
    /// `settle()`.
    pub fn forget(&mut self, ticket: u32) {
        self.drop_slot(ticket, Wanted::Failure);
    }

    fn drop_slot(&mut self, ticket: u32, keep: Wanted) {
        match self.slots.get_mut(&ticket) {
            Some(Slot::InFlight { wanted, rows }) => {
                *wanted = keep;
                *rows = None;
            }
            Some(Slot::Done(_)) => {
                if let Some(Slot::Done(Err(message))) = self.slots.remove(&ticket) {
                    self.lose(ticket, keep, message);
                }
            }
            None => {}
        }
    }

    /// Keeps `message`, the failure of a request that was forgotten, if it is the first
    /// since `settle()`.
    fn lose(&mut self, ticket: u32, wanted: Wanted, message: String) {
        let first = self.lost.as_ref().is_none_or(|(lost, _)| ticket < *lost);
        if wanted == Wanted::Failure && ticket >= self.settled && first {
            self.lost = Some((ticket, message));
        }
    }

    fn write(&mut self, request: &Request) -> Result<u32> {
        let ticket = self.next;
        let bytes = request.frame(ticket, &mut self.texts)?;
        self.next = self.next.wrapping_add(1);
        let stream = self.stream.as_mut().expect("the connection is open");
        if let Err(error) = stream.write_all(&bytes) {
            let message = format!("the connection to {} broke: {error}", self.url);
            self.broke(&message);
            bail!(message);
        }
        let slot = Slot::InFlight {
            rows: None,
            wanted: Wanted::Whole,
        };
        self.slots.insert(ticket, slot);
        self.in_flight += 1;
        Ok(ticket)
    }

    /// Closes the connection, and fails every request in flight with `message`.
    fn broke(&mut self, message: &str) {
        self.stream = None;
        let tickets: Vec<u32> = self.slots.keys().copied().collect();
        for ticket in tickets {
            self.done(ticket, Err(message.to_string()));
        }
    }

    /// Takes `outcome` as the reply to the request that `ticket` is of, if it is in
    /// flight.
    fn done(&mut self, ticket: u32, outcome: Result<Reply, String>) {
        let Some(Slot::InFlight { wanted, .. }) = self.slots.get(&ticket) else {
            return;
        };
        let wanted = *wanted;
        self.in_flight -= 1;
        if wanted == Wanted::Whole {
            self.slots.insert(ticket, Slot::Done(outcome));
            return;
        }
        self.slots.remove(&ticket);
        if let Err(message) = outcome {
            self.lose(ticket, wanted, message);
        }
    }

    /// Reads the next frame, and gives the ticket of the request it is of. After an error the connection
    /// is closed, unless the frame did not come by `deadline` or the entry of the REPL
    /// was cancelled.
    fn read(&mut self, deadline: Instant) -> Result<u32> {
        let received = self.receive(deadline);
        if let (Err(error), None) = (&received, &self.stream) {
            self.broke(&format!("{error:#}"));
        }
        received
    }

    fn receive(&mut self, deadline: Instant) -> Result<u32> {
        let bytes = self.frame(deadline)?;
        let taken = self.take(&bytes);
        if taken.is_err() {
            self.stream = None;
        }
        taken
    }

    /// The next frame without its length. If it does not come by `deadline`, the bytes of it
    /// that did are kept, so that the next call goes on from them.
    fn frame(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        let mut chunk = [0; 64 << 10];
        let mut late = false;
        loop {
            match self.received.frame(&self.url) {
                Ok(Some(bytes)) => {
                    if let Some(more) = self.received.given_back() {
                        self.post(&more)?;
                    }
                    return Ok(bytes);
                }
                Ok(None) => {}
                Err(error) => {
                    self.stream = None;
                    return Err(error);
                }
            }
            ensure!(
                !late,
                "{} did not reply within {}s, so the request was cancelled; it may have run",
                self.url,
                self.timeout.as_secs_f64()
            );
            self.read_some(&mut chunk)?;
            crate::io::check()?;
            late = Instant::now() >= deadline;
        }
    }

    /// Sends `frame`, which has no reply.
    fn post(&mut self, frame: &[u8]) -> Result<()> {
        let stream = self.stream.as_mut().context("the connection is closed")?;
        let sent = stream.write_all(frame);
        if sent.is_err() {
            self.stream = None;
        }
        sent.with_context(|| format!("the connection to {} broke", self.url))
    }

    /// Takes the frame `bytes` into the slot of its request, and gives its ticket.
    fn take(&mut self, bytes: &[u8]) -> Result<u32> {
        let frame = Frame::read(bytes)?;
        let Some(Slot::InFlight { rows, wanted }) = self.slots.get_mut(&frame.id) else {
            bail!("{} sent a reply to no request", self.url);
        };
        let mut reader = Reader::new(frame.payload);
        match (frame.kind, &mut *rows) {
            (Kind::Values, _) => {
                let count = reader.count()?;
                let values = (0..count).map(|_| reader.value()).collect::<Result<_>>()?;
                self.done(frame.id, Ok(Reply::Values(values)));
                return Ok(frame.id);
            }
            (Kind::Failed, _) => {
                let message = reader.text()?.to_string();
                self.done(frame.id, Err(message));
                return Ok(frame.id);
            }
            (Kind::Columns | Kind::Rows, _) if *wanted != Wanted::Whole => {}
            (Kind::Columns, None) => {
                *rows = Some(Box::new(Receiving {
                    layout: super::read_layout(&mut reader)?,
                    blocks: Blocks::default(),
                    pieces: Vec::new(),
                }))
            }
            (Kind::Rows, Some(receiving)) => {
                receiving.pieces.extend_from_slice(frame.payload);
                ensure!(receiving.pieces.len() <= LARGEST_BLOCK, "a block is too large");
                if frame.flags & WHOLE != 0 {
                    unpack(&mut receiving.blocks, &receiving.pieces)?;
                    receiving.pieces.clear();
                }
            }
            (kind, _) => bail!("{} sent {kind:?} out of place", self.url),
        }
        if frame.flags & LAST != 0 {
            let reply = match rows.take() {
                Some(receiving) => Reply::Rows(receiving.layout, Box::new(receiving.blocks)),
                None => Reply::Values(Vec::new()),
            };
            self.done(frame.id, Ok(reply));
        }
        Ok(frame.id)
    }

    /// Receives what there is, and waits for it for at most `WOKEN`.
    fn read_some(&mut self, chunk: &mut [u8]) -> Result<()> {
        let stream = self.stream.as_mut().context("the connection is closed")?;
        match stream.read(chunk) {
            Ok(0) => {
                self.stream = None;
                bail!("{} closed the connection", self.url);
            }
            Ok(read) => self.received.bytes.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                self.stream = None;
                return Err(error).with_context(|| format!("the connection to {} broke", self.url));
            }
        }
        Ok(())
    }
}

/// What a connection has received, as it is cut into frames.
#[derive(Default)]
struct Received {
    bytes: Vec<u8>,
    /// Where the bytes that are not yet read start.
    taken: usize,
    /// The bytes of the window that were read and not given back.
    read: usize,
}

impl Received {
    /// The next frame without its length, if the whole of it has come from `url`.
    fn frame(&mut self, url: &str) -> Result<Option<Vec<u8>>> {
        let unread = &self.bytes[self.taken..];
        let length = match unread.first_chunk::<4>() {
            Some(head) => u32::from_le_bytes(*head) as usize,
            None => return Ok(self.wait()),
        };
        ensure!(
            (HEAD..=LARGEST_FRAME).contains(&length),
            "{url} sent something that is not a reply"
        );
        let Some(bytes) = unread.get(4..4 + length).map(<[u8]>::to_vec) else {
            return Ok(self.wait());
        };
        self.taken += 4 + length;
        if bytes[HEAD - 1] & COUNTED != 0 {
            self.read += length - HEAD;
        }
        Ok(Some(bytes))
    }

    /// Drops the bytes that were read, as more are to come.
    fn wait(&mut self) -> Option<Vec<u8>> {
        self.bytes.drain(..self.taken);
        self.taken = 0;
        None
    }

    /// The frame that gives back the bytes of the window that were read, once there are enough
    /// of them.
    fn given_back(&mut self) -> Option<Vec<u8>> {
        (self.read >= WINDOW / 2).then(|| super::more(std::mem::take(&mut self.read)))
    }
}

/// A connection that a feed has to itself, for a task of the network's runtime.
pub(super) struct Socket {
    url: String,
    stream: tokio::net::TcpStream,
    received: Received,
    /// How long a frame may take to send.
    patience: Duration,
}

impl Socket {
    /// The next frame without its length. If the future is dropped, the next goes on from the
    /// bytes that came.
    pub async fn frame(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some(bytes) = self.received.frame(&self.url)? {
                if let Some(more) = self.received.given_back() {
                    self.post(&more).await?;
                }
                return Ok(bytes);
            }
            self.received.bytes.reserve(64 << 10);
            let read = self.stream.read_buf(&mut self.received.bytes).await;
            let read = read.with_context(|| format!("the connection to {} broke", self.url))?;
            ensure!(read > 0, "{} closed the connection", self.url);
        }
    }

    /// Sends `frame`, which has no reply.
    pub async fn post(&mut self, frame: &[u8]) -> Result<()> {
        let broke = || format!("the connection to {} broke", self.url);
        let sent = timeout(self.patience, self.stream.write_all(frame)).await;
        sent.with_context(broke)?.with_context(broke)
    }
}

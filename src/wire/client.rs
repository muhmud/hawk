//! A connection to a hawk that serves a store, for `connect()` and for a program in
//! Rust.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};

use super::{Frame, Kind, Request, HEAD, LARGEST_FRAME};
use crate::blocks::Blocks;
use crate::record::Layout;
use crate::store::codec::Reader;
use crate::value::Value;

/// How long a request waits for its reply when the program does not say.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// How often a wait looks for a cancelled entry of the REPL.
const WOKEN: Duration = Duration::from_millis(100);

/// What a request gave.
pub enum Reply {
    /// The values that a program returned, or the one that any other request gives.
    Values(Vec<Value<'static>>),
    Rows(Layout, Blocks),
}

/// A connection that sends one request at a time. One that breaks is made again by the
/// next request. The request that found it broken fails, as the server may have run it.
pub struct Client {
    url: String,
    host: String,
    store: String,
    token: String,
    timeout: Duration,
    stream: Option<TcpStream>,
    /// Bytes received that are not yet read, from `taken` on.
    received: Vec<u8>,
    taken: usize,
    /// The id of the next request. The frames of a request that timed out have its id,
    /// and are passed over.
    next: u32,
}

impl Client {
    /// Connects to `url`, e.g. `hawk://:7070/shop`, and opens its store.
    pub fn connect(url: &str, token: &str, timeout: Duration) -> Result<Client> {
        let (host, store) = super::address(url)?;
        ensure!(!store.is_empty(), "\"{url}\" names no store, as hawk://:7070/shop does");
        let mut client = Client {
            url: url.to_string(),
            host,
            store: store.to_string(),
            token: token.to_string(),
            timeout,
            stream: None,
            received: Vec::new(),
            taken: 0,
            next: 0,
        };
        client.open()?;
        Ok(client)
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
        self.received.clear();
        self.taken = 0;
        let hello = Request::Hello {
            token: self.token.clone(),
            store: self.store.clone(),
        };
        let opened = self.exchange(&hello);
        if opened.is_err() {
            self.stream = None;
        }
        opened.map(|_| ())
    }

    /// Sends `request` and gives its reply. A failure on the server is an error with its
    /// message.
    pub fn send(&mut self, request: &Request) -> Result<Reply> {
        if self.stream.is_none() {
            self.open()?;
        }
        self.exchange(request)
    }

    fn exchange(&mut self, request: &Request) -> Result<Reply> {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        let bytes = request.frame(id)?;
        let deadline = Instant::now() + self.timeout;
        let stream = self.stream.as_mut().expect("the connection is open");
        if let Err(error) = stream.write_all(&bytes) {
            self.stream = None;
            return Err(error).with_context(|| format!("the connection to {} broke", self.url));
        }
        let mut rows: Option<(Layout, Blocks)> = None;
        loop {
            let length = Reader::new(&self.take(4, deadline)?).u32()? as usize;
            if !(HEAD..=LARGEST_FRAME).contains(&length) {
                self.stream = None;
                bail!("{} sent something that is not a reply", self.url);
            }
            let bytes = self.take(length, deadline)?;
            let frame = Frame::read(&bytes)?;
            if frame.id != id {
                continue;
            }
            let mut reader = Reader::new(frame.payload);
            match (frame.kind, &mut rows) {
                (Kind::Values, _) => {
                    let count = reader.count()?;
                    let values = (0..count).map(|_| reader.value()).collect::<Result<_>>()?;
                    return Ok(Reply::Values(values));
                }
                (Kind::Failed, _) => bail!("{}", reader.text()?),
                (Kind::Columns, None) => rows = Some((super::read_layout(&mut reader)?, Blocks::default())),
                (Kind::Rows, Some((layout, blocks))) => {
                    while !reader.rest().is_empty() {
                        if layout.names_in_records() {
                            blocks.push(&reader.value()?)?;
                            continue;
                        }
                        let count = reader.count()?;
                        let row = (0..count).map(|_| reader.borrowed()).collect::<Result<Vec<_>>>()?;
                        blocks.push(&row)?;
                    }
                }
                (kind, _) => bail!("{} sent {kind:?} out of place", self.url),
            }
            if frame.last {
                let (layout, mut blocks) = rows.expect("a reply of rows has its columns first");
                blocks.finish()?;
                return Ok(Reply::Rows(layout, blocks));
            }
        }
    }

    /// The next `count` bytes from the server. If they do not come by `deadline`, those
    /// that did are kept, so that the next request reads on from them.
    fn take(&mut self, count: usize, deadline: Instant) -> Result<Vec<u8>> {
        let mut chunk = [0; 64 << 10];
        while self.received.len() - self.taken < count {
            let stream = self.stream.as_mut().expect("the connection is open");
            match stream.read(&mut chunk) {
                Ok(0) => {
                    self.stream = None;
                    bail!("{} closed the connection", self.url);
                }
                Ok(read) => self.received.extend_from_slice(&chunk[..read]),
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
            crate::io::check()?;
            ensure!(
                Instant::now() < deadline || self.received.len() - self.taken >= count,
                "{} did not reply within {}s; the request may still run",
                self.url,
                self.timeout.as_secs_f64()
            );
        }
        let bytes = self.received[self.taken..self.taken + count].to_vec();
        self.taken += count;
        if self.taken == self.received.len() {
            self.received.clear();
            self.taken = 0;
        }
        Ok(bytes)
    }
}

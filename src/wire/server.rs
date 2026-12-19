//! The network side of a hawk that serves stores to peers. Its tasks read requests and
//! send them to the thread that runs Lua as `server::Event::Peer`, and write the replies
//! that thread makes.
//!
//! NOTE: the Lua thread writes a reply whole to memory, which `MOST_REPLY` and
//! `http::Held` bound, so a slow peer never holds it up.

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use super::{begin, end, Frame, Kind, Request, Texts, HEAD, LARGEST_FRAME, MOST_WAITING};
use crate::http::{Held, Sending, PATIENCE};
use crate::record::{Layout, Row};
use crate::server::{self, Event};
use crate::store::codec;
use crate::value::Value;

/// The most bytes of a frame before the peer has shown the token.
const LARGEST_HELLO: usize = 4 << 10;

/// The most bytes of a reply.
const MOST_REPLY: usize = 64 << 20;

/// The bytes of rows that a frame is ended at.
const BATCH: usize = 64 << 10;

/// The token that peers must show, if any. `serve()` with the same address changes it.
pub type Token = Arc<Mutex<Option<String>>>;

/// A request from a peer, for the Lua thread.
pub struct Peer {
    /// The number of the server the peer is connected to.
    pub server: usize,
    /// The store the connection opened.
    pub store: Arc<str>,
    pub request: Request,
    pub reply: Reply,
    pub cancel: Arc<Cancel>,
    /// The bytes of the request, until it is dropped.
    _held: Held,
}

/// Whether the peer has cancelled a request, and what stops the request while it runs.
#[derive(Default)]
pub struct Cancel(Mutex<(bool, Option<Stop>)>);

type Stop = Box<dyn FnOnce() + Send>;

impl Cancel {
    fn cancel(&self) {
        let mut state = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.0 = true;
        if let Some(stop) = state.1.take() {
            stop();
        }
    }

    pub fn cancelled(&self) -> bool {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).0
    }

    /// Has `stop` called when the peer cancels the request, or now if it has.
    pub fn stops(&self, stop: impl FnOnce() + Send + 'static) {
        let mut state = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.0 {
            true => stop(),
            false => state.1 = Some(Box::new(stop)),
        }
    }
}

/// The answer to a request, kept until `send()`.
pub struct Reply {
    pub frames: Frames,
    out: UnboundedSender<Sent>,
    waiting: OwnedSemaphorePermit,
    sending: Sending,
}

/// A reply on its way to the task that writes it, with what is given back once it is
/// written.
struct Sent {
    bytes: Vec<u8>,
    _held: Held,
    _waiting: OwnedSemaphorePermit,
    _sending: Sending,
}

impl Reply {
    fn new(id: u32, out: &UnboundedSender<Sent>, waiting: OwnedSemaphorePermit) -> Reply {
        Reply {
            frames: Frames::new(id),
            out: out.clone(),
            waiting,
            sending: Sending::counted(),
        }
    }

    /// Gives the reply to the task that writes it.
    pub fn send(mut self) {
        let mut held = Held::default();
        if held.take(self.frames.bytes.len()).is_err() {
            held = Held::default();
            self.frames.fail("the server is busy");
        }
        // It fails only if the peer has gone.
        let _ = self.out.send(Sent {
            bytes: self.frames.bytes,
            _held: held,
            _waiting: self.waiting,
            _sending: self.sending,
        });
    }

    fn refuse(mut self, message: &str) {
        self.frames.fail(message);
        self.send();
    }
}

/// The frames of a reply.
pub struct Frames {
    id: u32,
    bytes: Vec<u8>,
    /// Where the frame being written begins.
    begun: usize,
}

impl Frames {
    fn new(id: u32) -> Frames {
        Frames {
            id,
            bytes: Vec::new(),
            begun: 0,
        }
    }

    /// Takes the frames out, to be written elsewhere and put back.
    pub fn take(&mut self) -> Frames {
        let id = self.id;
        std::mem::replace(self, Frames::new(id))
    }

    fn begin(&mut self, kind: Kind) -> &mut Vec<u8> {
        self.begun = begin(&mut self.bytes, kind, self.id);
        &mut self.bytes
    }

    fn end(&mut self, last: bool) -> Result<()> {
        ensure!(
            self.bytes.len() <= MOST_REPLY,
            "the result is larger than {} MB; ask for fewer rows or columns",
            MOST_REPLY >> 20
        );
        end(&mut self.bytes, self.begun, last)
    }

    /// Answers with `values`.
    pub fn values(&mut self, values: &[Value<'_>]) -> Result<()> {
        let out = self.begin(Kind::Values);
        codec::varint(out, values.len() as u64);
        values.iter().for_each(|value| codec::put(out, value));
        self.end(true)
    }

    /// Answers with an object of the fields `names`.
    pub fn object<'n>(&mut self, names: impl ExactSizeIterator<Item = &'n str>, values: &'n [Value<'_>]) -> Result<()> {
        let out = self.begin(Kind::Values);
        codec::varint(out, 1);
        codec::object(out, names.zip(values));
        self.end(true)
    }

    /// Answers with rows of `layout`, which `row()` adds and `end_rows()` ends.
    pub fn columns(&mut self, layout: &Layout) -> Result<()> {
        super::put_layout(self.begin(Kind::Columns), layout);
        self.end(false)?;
        self.begin(Kind::Rows);
        Ok(())
    }

    pub fn row(&mut self, row: Row<'_>) -> Result<()> {
        super::put_row(&mut self.bytes, row);
        if self.bytes.len() - self.begun >= BATCH {
            self.end(false)?;
            self.begin(Kind::Rows);
        }
        Ok(())
    }

    pub fn end_rows(&mut self) -> Result<()> {
        self.end(true)
    }

    /// Answers with `message` in place of anything written before.
    pub fn fail(&mut self, message: &str) {
        self.bytes.clear();
        let out = self.begin(Kind::Failed);
        // It is cut so that it always fits a frame.
        let shown: String = message.chars().take(4096).collect();
        codec::text(out, &shown);
        self.end(true).expect("a short message fits a frame");
    }
}

/// Listens on `address`, e.g. `hawk://:7070`, for server `number`, and gives where.
pub fn listen(number: usize, address: &str, token: Token) -> Result<SocketAddr> {
    let (host, store) = super::address(address)?;
    ensure!(
        store.is_empty(),
        "an address to serve names no store; server:store(\"{store}\", ...) does"
    );
    let failed = || format!("cannot listen on {address}");
    let bound = host
        .to_socket_addrs()
        .with_context(failed)?
        .next()
        .with_context(failed)?;
    super::local(&bound)?;
    crate::http::accept_on(number, &bound.to_string(), address, move |stream| {
        let token = token.clone();
        async move {
            // A connection that breaks or misbehaves is dropped.
            let _ = serve(number, token, stream).await;
        }
    })
}

/// Reads the requests of one connection until it ends.
async fn serve(number: usize, token: Token, stream: TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::with_capacity(BATCH, reader);
    let (out, written) = mpsc::unbounded_channel();
    tokio::spawn(write(writer, written));
    let waiting = Arc::new(Semaphore::new(MOST_WAITING));
    let mut store: Option<Arc<str>> = None;
    let mut texts = Texts::default();
    // Those of the requests that may still run, by id. The rest are dropped as it grows.
    let mut cancels: HashMap<u32, Arc<Cancel>> = HashMap::new();
    loop {
        let waited = waiting.clone().acquire_owned().await?;
        let length = match &store {
            Some(_) => reader.read_u32_le().await?,
            None => timeout(PATIENCE, reader.read_u32_le()).await??,
        } as usize;
        let most = if store.is_some() { LARGEST_FRAME } else { LARGEST_HELLO };
        ensure!((HEAD..=most).contains(&length), "a frame has a bad length");
        let mut head = [0; HEAD];
        timeout(PATIENCE, reader.read_exact(&mut head)).await??;
        let id = u32::from_le_bytes(head[1..5].try_into()?);
        if length == HEAD && head[0] == Kind::Cancel as u8 && store.is_some() {
            if let Some(cancel) = cancels.remove(&id) {
                cancel.cancel();
            }
            continue;
        }
        let reply = Reply::new(id, &out, waited);
        let mut held = Held::default();
        if held.take(length).is_err() {
            drop(held);
            pass_over(&mut reader, length - HEAD).await?;
            reply.refuse("the server is busy");
            // It may have a text that the peer takes to be held.
            ensure!(head[0] != Kind::Run as u8, "a program was not read");
            continue;
        }
        let mut bytes = vec![0; length];
        bytes[..HEAD].copy_from_slice(&head);
        let mut filled = HEAD;
        while filled < length {
            let read = timeout(PATIENCE, reader.read(&mut bytes[filled..])).await??;
            ensure!(read > 0, "a frame ends early");
            filled += read;
        }
        let request = match Frame::read(&bytes).and_then(|frame| Request::read(&frame, &mut texts)) {
            Ok(request) => request,
            Err(error) => {
                reply.refuse(&error.to_string());
                // Until it has shown the token, a peer gets one attempt.
                ensure!(store.is_some(), "not a hello");
                continue;
            }
        };
        drop(bytes);
        let opened = match (&request, &store) {
            (Request::Hello { token: shown, store }, None) if admitted(&token, shown) => Arc::from(store.as_str()),
            (Request::Hello { .. }, None) => {
                reply.refuse("the token is not the server's");
                return Ok(());
            }
            (Request::Hello { .. }, Some(_)) => {
                reply.refuse("the connection has opened a store");
                continue;
            }
            (_, None) => return Ok(()),
            (_, Some(store)) => store.clone(),
        };
        store = Some(opened.clone());
        if server::stopping() {
            reply.refuse("the server is stopping");
            continue;
        }
        if cancels.len() >= 2 * MOST_WAITING {
            cancels.retain(|_, cancel| Arc::strong_count(cancel) > 1);
        }
        let cancel = Arc::new(Cancel::default());
        cancels.insert(id, cancel.clone());
        server::events().send(Event::Peer(Peer {
            server: number,
            store: opened,
            request,
            reply,
            cancel,
            _held: held,
        }))?;
    }
}

/// Reads `count` bytes and drops them.
async fn pass_over(reader: &mut BufReader<OwnedReadHalf>, mut count: usize) -> Result<()> {
    let mut dropped = vec![0; BATCH];
    while count > 0 {
        let most = count.min(BATCH);
        let read = timeout(PATIENCE, reader.read(&mut dropped[..most])).await??;
        ensure!(read > 0, "a frame ends early");
        count -= read;
    }
    Ok(())
}

/// Whether `shown` is the server's token, or it has none. The time taken does not tell
/// how much of it matches.
fn admitted(token: &Token, shown: &str) -> bool {
    let token = token.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(token) = token.as_deref() else {
        return true;
    };
    let differing = token
        .bytes()
        .zip(shown.bytes())
        .fold(0, |differing, (a, b)| differing | (a ^ b));
    token.len() == shown.len() && std::hint::black_box(differing) == 0
}

/// Writes the replies of one connection as they come, until it ends or the peer takes
/// nothing for `PATIENCE`.
async fn write(mut writer: OwnedWriteHalf, mut written: UnboundedReceiver<Sent>) {
    while let Some(sent) = written.recv().await {
        for part in sent.bytes.chunks(BATCH) {
            if !matches!(timeout(PATIENCE, writer.write_all(part)).await, Ok(Ok(()))) {
                return;
            }
        }
    }
}

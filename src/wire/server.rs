//! The network side of a hawk that serves stores to peers. Its tasks read requests and
//! send them to the thread that runs Lua as `server::Event::Peer`, or to one of `readers`,
//! and write the replies that thread makes.
//!
//! NOTE: the Lua thread never waits for a peer. It writes the values of a reply to
//! memory, which `MOST_REPLY` and `http::Held` bound. Rows it leaves in `Blocks`, which
//! the connection's `write()` sends as the peer's window lets it.

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, ensure, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::{
    begin, end, follow, pack, Frame, Kind, Request, Texts, BUSY, COUNTED, HEAD, LARGEST_FRAME, LAST, MOST_WAITING,
    PIECE, STOPPING, WHOLE, WINDOW,
};
use crate::blocks::Blocks;
use crate::http::{Held, Sending, PATIENCE};
use crate::readers;
use crate::record::Layout;
use crate::server::{self, Event};
use crate::store::codec;
use crate::store::feed::{Feed, Tail};
use crate::store::mirror::{Answer, Base};
use crate::value::Value;

/// The most bytes of a frame before the peer has shown the token.
const LARGEST_HELLO: usize = 4 << 10;

/// The most bytes of a reply.
const MOST_REPLY: usize = 64 << 20;

/// The bytes of a base's data file in one payload.
const BASE_PART: u64 = 1 << 20;

/// Why a feed ends when another follower takes its reader.
const REPLACED: &str = "another program follows as the same reader";

/// The bytes read from or written to a connection at once.
const BATCH: usize = 64 << 10;

/// The token that peers must show, if any. `serve()` with the same address changes it.
pub type Token = Arc<Mutex<Option<String>>>;

/// A request from a peer, for the thread that answers it.
pub struct Peer {
    /// The number of the server the peer is connected to.
    pub server: usize,
    /// The store the connection opened.
    pub store: Arc<str>,
    pub request: Request,
    pub reply: Reply,
    /// The bytes of the request, until it is dropped.
    _held: Held,
}

/// Whether the peer has cancelled a request, and what stops the request while it runs.
#[derive(Default)]
pub struct Cancel(Mutex<(bool, Option<Stop>)>);

type Stop = Box<dyn FnOnce() + Send>;

impl Cancel {
    pub fn cancel(&self) {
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
    pub cancel: Arc<Cancel>,
    /// Held by the replies that the Lua thread has yet to send; see `read()`.
    _lua: Option<Arc<()>>,
    out: UnboundedSender<Sent>,
    waiting: OwnedSemaphorePermit,
    sending: Sending,
}

/// A reply on its way to the task that writes it, with what is given back once it is
/// written.
struct Sent {
    id: u32,
    bytes: Vec<u8>,
    /// The rows to send after `bytes`.
    rows: Option<Blocks>,
    feed: Option<Box<Fed>>,
    cancel: Arc<Cancel>,
    _held: Held,
    _waiting: OwnedSemaphorePermit,
    _sending: Sending,
}

impl Reply {
    fn new(id: u32, out: &UnboundedSender<Sent>, waiting: OwnedSemaphorePermit) -> Reply {
        Reply {
            frames: Frames {
                id,
                bytes: Vec::new(),
                rows: None,
                feed: None,
                joined: None,
            },
            cancel: Arc::default(),
            _lua: None,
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
            self.frames.fail(BUSY);
        }
        // It fails only if the peer has gone.
        let _ = self.out.send(Sent {
            id: self.frames.id,
            bytes: self.frames.bytes,
            rows: self.frames.rows,
            feed: self.frames.feed,
            cancel: self.cancel,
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
    /// The rows that `write()` sends after `bytes`.
    rows: Option<Blocks>,
    feed: Option<Box<Fed>>,
    /// Where the connection of a mirror learns that the store took it.
    joined: Option<Arc<OnceLock<Joined>>>,
}

/// The feed that a connection is given to, and what goes before it for a mirror.
struct Fed {
    feed: Feed,
    mirror: Option<(Answer, Option<Base>)>,
}

/// A mirror that a store has taken, which the store is told has gone once this is dropped.
pub struct Joined {
    pub tail: Arc<Tail>,
    pub name: String,
    /// The number of its connection; see `Tail::joined()`.
    pub connection: u64,
}

impl Drop for Joined {
    fn drop(&mut self) {
        self.tail.left(&self.name, self.connection);
    }
}

impl Frames {
    /// Adds a frame of `kind`, whose payload `fill` writes.
    fn frame(&mut self, kind: Kind, flags: u8, fill: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        let start = begin(&mut self.bytes, kind, self.id);
        fill(&mut self.bytes);
        ensure!(
            self.bytes.len() <= MOST_REPLY,
            "the result is larger than {} MB; give it as rows, in a stream",
            MOST_REPLY >> 20
        );
        end(&mut self.bytes, start, flags)
    }

    /// Answers with `values`.
    pub fn values(&mut self, values: &[Value<'_>]) -> Result<()> {
        self.frame(Kind::Values, LAST, |out| {
            codec::varint(out, values.len() as u64);
            values.iter().for_each(|value| codec::put(out, value));
        })
    }

    /// Answers with an object of the fields `names`.
    pub fn object<'n>(&mut self, names: impl ExactSizeIterator<Item = &'n str>, values: &'n [Value<'_>]) -> Result<()> {
        self.frame(Kind::Values, LAST, |out| {
            codec::varint(out, 1);
            codec::object(out, names.zip(values));
        })
    }

    /// Answers with `rows`, which have `layout` and are finished.
    pub fn rows(&mut self, layout: &Layout, rows: Blocks) -> Result<()> {
        self.frame(Kind::Columns, 0, |out| super::put_layout(out, layout))?;
        match rows.count() {
            0 => self.frame(Kind::Rows, LAST, |_| {}),
            1 if rows.bytes() <= PIECE => {
                let packed = pack(&rows, 0, false)?;
                self.frame(Kind::Rows, WHOLE | LAST, |out| out.extend_from_slice(&packed))
            }
            _ => {
                self.rows = Some(rows);
                Ok(())
            }
        }
    }

    /// Answers with `feed`, which takes the connection to itself.
    pub fn feed(&mut self, feed: Feed) {
        self.feed = Some(Box::new(Fed { feed, mirror: None }));
    }

    /// Answers the mirror `joined` with `answer`, the base if it needs one, and `feed`.
    pub fn mirror(&mut self, answer: Answer, base: Option<Base>, feed: Feed, joined: Joined) {
        let mirror = Some((answer, base));
        self.feed = Some(Box::new(Fed { feed, mirror }));
        if let Some(place) = self.joined.take() {
            let _ = place.set(joined);
        }
    }

    /// Answers with `message` in place of anything written before.
    pub fn fail(&mut self, message: &str) {
        self.rows = None;
        self.feed = None;
        self.bytes = failure(self.id, message);
    }
}

/// The frame that says that request `id` failed with `message`.
fn failure(id: u32, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let start = begin(&mut out, Kind::Failed, id);
    // It is cut so that it always fits a frame.
    let shown: String = message.chars().take(4096).collect();
    codec::text(&mut out, &shown);
    end(&mut out, start, LAST).expect("a short message fits a frame");
    out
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

/// Serves one connection until it ends.
async fn serve(number: usize, token: Token, stream: TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    let (reader, writer) = stream.into_split();
    let window = Arc::new(Semaphore::new(WINDOW));
    let mut following = None;
    let served = read(number, token, reader, writer, &window, &mut following).await;
    if let Some((store, reader)) = following {
        let position = Position {
            server: number,
            store,
            reader,
            lsn: None,
        };
        let _ = server::events().send(Event::Position(position));
    }
    // Rows that wait for the window have no one to go to.
    window.close();
    served
}

/// Reads the requests of one connection until it ends. `following` is set to the store
/// and the reader that the peer follows, if it does.
async fn read(
    number: usize,
    token: Token,
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    window: &Arc<Semaphore>,
    following: &mut Option<(Arc<str>, String)>,
) -> Result<()> {
    let mut reader = BufReader::with_capacity(BATCH, reader);
    let (out, written) = mpsc::unbounded_channel();
    let compress = Arc::new(AtomicBool::new(false));
    tokio::spawn(write(writer, written, window.clone(), compress.clone()));
    let waiting = Arc::new(Semaphore::new(MOST_WAITING));
    let mut store: Option<Arc<str>> = None;
    let mut texts = Texts::default();
    let mut mirroring: Option<Arc<OnceLock<Joined>>> = None;
    // Those of the requests that may still run, by id. The rest are dropped as it grows.
    let mut cancels: HashMap<u32, Arc<Cancel>> = HashMap::new();
    // Only this holds it once the Lua thread has sent the reply to every request it was given.
    let mut lua = Arc::new(());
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
        if length == HEAD + 4 && head[0] == Kind::More as u8 && store.is_some() {
            let more = timeout(PATIENCE, reader.read_u32_le()).await?? as usize;
            ensure!(
                more <= WINDOW && window.available_permits() + more <= WINDOW,
                "the peer gave back more than it was sent"
            );
            window.add_permits(more);
            continue;
        }
        if length == HEAD + 8 && head[0] == Kind::Handled as u8 {
            let lsn = timeout(PATIENCE, reader.read_u64_le()).await??;
            let (store, reader) = following.clone().context("the peer follows nothing")?;
            server::events().send(Event::Position(Position {
                server: number,
                store,
                reader,
                lsn: Some(lsn),
            }))?;
            continue;
        }
        if length == HEAD + 16 && head[0] == Kind::Kept as u8 {
            let logged = timeout(PATIENCE, reader.read_u64_le()).await??;
            let applied = timeout(PATIENCE, reader.read_u64_le()).await??;
            let joined = mirroring.as_ref().and_then(|joined| joined.get());
            let joined = joined.context("the peer mirrors nothing")?;
            joined
                .tail
                .acknowledged(&joined.name, joined.connection, logged, applied);
            continue;
        }
        ensure!(
            following.is_none() && mirroring.is_none(),
            "a feed has its connection to itself"
        );
        let mut reply = Reply::new(id, &out, waited);
        let mut held = Held::default();
        if held.take(length).is_err() {
            drop(held);
            pass_over(&mut reader, length - HEAD).await?;
            reply.refuse(BUSY);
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
            (
                Request::Hello {
                    token: shown,
                    store,
                    compress: asked,
                },
                None,
            ) if admitted(&token, shown) => {
                compress.store(*asked, Ordering::Relaxed);
                Arc::from(store.as_str())
            }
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
            reply.refuse(STOPPING);
            continue;
        }
        if cancels.len() >= 2 * MOST_WAITING {
            cancels.retain(|_, cancel| Arc::strong_count(cancel) > 1);
        }
        cancels.insert(id, reply.cancel.clone());
        if let Request::Follow { reader, .. } = &request {
            *following = Some((opened.clone(), reader.clone()));
        }
        if let Request::Mirror { .. } = &request {
            let joined = Arc::default();
            reply.frames.joined = Some(Arc::clone(&joined));
            mirroring = Some(joined);
        }
        let peer = Peer {
            server: number,
            store: opened,
            request,
            reply,
            _held: held,
        };
        // NOTE: a reader may answer before the Lua thread does, so it is given nothing that
        // was sent after a request which the Lua thread still has.
        let peer = match Arc::get_mut(&mut lua) {
            Some(_) => readers::offer_peer(peer),
            None => Some(peer),
        };
        if let Some(mut peer) = peer {
            peer.reply._lua = Some(lua.clone());
            server::events().send(Event::Peer(Box::new(peer)))?;
        }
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
pub(crate) fn admitted(token: &Token, shown: &str) -> bool {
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

/// Where the follower of a feed has got to, for the Lua thread.
pub struct Position {
    /// The number of the server, and the store and the reader that are followed.
    pub server: usize,
    pub store: Arc<str>,
    pub reader: String,
    /// The last LSN handled, or none once the connection has ended.
    pub lsn: Option<u64>,
}

/// The rows of a reply on their way to the peer.
struct Stream {
    sent: Sent,
    blocks: Arc<Blocks>,
    /// The place of the next block to pack.
    next: usize,
    packing: Option<JoinHandle<Result<Vec<u8>>>>,
    /// A packed block, and how much of it is sent.
    packed: Vec<u8>,
    done: usize,
}

/// Writes the replies of one connection as they come, until it ends or the peer takes
/// nothing for `PATIENCE`. Pieces of rows go between them, one from each reply that has
/// rows in turn, as far as `window` lets them.
async fn write(
    mut writer: OwnedWriteHalf,
    mut written: UnboundedReceiver<Sent>,
    window: Arc<Semaphore>,
    compress: Arc<AtomicBool>,
) {
    let mut streams: VecDeque<Stream> = VecDeque::new();
    let mut open = true;
    while open || !streams.is_empty() {
        tokio::select! {
            biased;
            sent = written.recv(), if open => {
                let Some(mut sent) = sent else {
                    open = false;
                    continue;
                };
                if !write_all(&mut writer, &sent.bytes).await {
                    return;
                }
                if let Some(feed) = sent.feed.take() {
                    let (id, cancel) = (sent.id, sent.cancel.clone());
                    // A feed may never end, so it must not keep hawk from stopping.
                    drop(sent);
                    let compress = compress.load(Ordering::Relaxed);
                    let mut sender = FeedSender { writer, window, id };
                    if let Err(error) = sender.send(*feed, &mut written, &cancel, compress).await {
                        let _ = write_all(&mut sender.writer, &failure(id, &format!("{error:#}"))).await;
                    }
                    return;
                }
                if let Some(blocks) = sent.rows.take() {
                    streams.push_back(Stream {
                        sent,
                        blocks: Arc::new(blocks),
                        next: 0,
                        packing: None,
                        packed: Vec::new(),
                        done: 0,
                    });
                }
            }
            piece = piece(&mut streams, &window, compress.load(Ordering::Relaxed)), if !streams.is_empty() => {
                // `_ended` has what is given back once the last piece is written.
                let Some((frame, _ended)) = piece else {
                    return;
                };
                if !write_all(&mut writer, &frame).await {
                    return;
                }
            }
        }
    }
}

/// Writes a feed, and then nothing else, to its connection.
struct FeedSender {
    writer: OwnedWriteHalf,
    window: Arc<Semaphore>,
    id: u32,
}

impl FeedSender {
    /// Sends `feed` until it ends, the connection does, or `cancel` is cancelled. An error
    /// is for the follower.
    async fn send(
        &mut self,
        fed: Fed,
        written: &mut UnboundedReceiver<Sent>,
        cancel: &Cancel,
        compress: bool,
    ) -> Result<()> {
        let cancelled = Arc::new(Notify::new());
        let notify = cancelled.clone();
        cancel.stops(move || notify.notify_one());
        let Fed { mut feed, mirror } = fed;
        let first = match &mirror {
            Some((answer, _)) => answer.encoded(),
            None => crate::store::log::frame(&feed.header().await?),
        };
        if !self.payload(&super::deflate(&first, compress)?).await {
            return Ok(());
        }
        if let Some((_, Some(base))) = mirror {
            if !self.base(base, compress).await? {
                return Ok(());
            }
        }
        while !feed.ended() {
            tokio::select! {
                biased;
                _ = cancelled.notified() => bail!(REPLACED),
                sent = written.recv() => match sent {
                    // The connection has ended.
                    None => return Ok(()),
                    Some(_) => continue,
                },
                // A batch without records is a beat.
                _ = timeout(follow::BEAT, feed.ready()) => {}
            }
            let (end, records) = (feed.mark(), feed.batch().await?);
            let payload = tokio::task::spawn_blocking(move || follow::payload(end, &records, compress)).await??;
            if !self.payload(&payload).await {
                return Ok(());
            }
        }
        self.frame(&[], LAST).await;
        Ok(())
    }

    /// Sends the manifest of `base`, then its data file in parts. False once the connection
    /// has ended.
    async fn base(&mut self, base: Base, compress: bool) -> Result<bool> {
        if !self.payload(&super::deflate(&base.manifest, compress)?).await {
            return Ok(false);
        }
        let mut sent = 0;
        while sent < base.size {
            let (data, length) = (base.data.clone(), (base.size - sent).min(BASE_PART));
            let read = move || -> Result<Vec<u8>> {
                let mut part = vec![0; length as usize];
                data.read_at(&mut part, sent)?;
                super::deflate(&part, compress)
            };
            if !self.payload(&tokio::task::spawn_blocking(read).await??).await {
                return Ok(false);
            }
            sent += length;
        }
        Ok(true)
    }

    /// Sends `payload` in pieces as the window allows. False once the connection has ended.
    async fn payload(&mut self, payload: &[u8]) -> bool {
        let count = payload.len().div_ceil(PIECE);
        for (at, piece) in payload.chunks(PIECE).enumerate() {
            let Ok(permits) = self.window.acquire_many(piece.len() as u32).await else {
                return false;
            };
            permits.forget();
            let whole = if at + 1 == count { WHOLE } else { 0 };
            if !self.frame(piece, COUNTED | whole).await {
                return false;
            }
        }
        true
    }

    async fn frame(&mut self, payload: &[u8], flags: u8) -> bool {
        let mut frame = Vec::with_capacity(4 + HEAD + payload.len());
        let start = begin(&mut frame, Kind::Log, self.id);
        frame.extend_from_slice(payload);
        end(&mut frame, start, flags).expect("a piece fits a frame");
        write_all(&mut self.writer, &frame).await
    }
}

async fn write_all(writer: &mut OwnedWriteHalf, bytes: &[u8]) -> bool {
    for part in bytes.chunks(BATCH) {
        if !matches!(timeout(PATIENCE, writer.write_all(part)).await, Ok(Ok(()))) {
            return false;
        }
    }
    true
}

/// The next frame of the first of `streams`, which then goes behind the others, or is
/// given back if it has ended. `None` if the connection has.
///
/// NOTE: `write()` drops this while it waits, so it changes `streams` only where no wait
/// follows, but for `packing`, which the next call goes on with.
async fn piece(
    streams: &mut VecDeque<Stream>,
    window: &Semaphore,
    compress: bool,
) -> Option<(Vec<u8>, Option<Stream>)> {
    let stream = streams.front_mut()?;
    let id = stream.sent.id;
    if stream.sent.cancel.cancelled() {
        return Some((failure(id, "the request was cancelled"), streams.pop_front()));
    }
    if stream.done == stream.packed.len() {
        let packing = stream.packing.get_or_insert_with(|| {
            let (blocks, place) = (stream.blocks.clone(), stream.next);
            tokio::task::spawn_blocking(move || pack(&blocks, place, compress))
        });
        let packed = packing.await;
        stream.packing = None;
        match packed.map_err(anyhow::Error::from).and_then(|packed| packed) {
            Ok(packed) => {
                stream.packed = packed;
                stream.done = 0;
                stream.next += 1;
            }
            Err(error) => return Some((failure(id, &format!("{error:#}")), streams.pop_front())),
        }
    }
    let count = PIECE.min(stream.packed.len() - stream.done);
    window.acquire_many(count as u32).await.ok()?.forget();
    let mut frame = Vec::with_capacity(4 + HEAD + count);
    let start = begin(&mut frame, Kind::Rows, id);
    frame.extend_from_slice(&stream.packed[stream.done..stream.done + count]);
    stream.done += count;
    let whole = stream.done == stream.packed.len();
    let last = whole && stream.next == stream.blocks.count();
    let flags = COUNTED | if whole { WHOLE } else { 0 } | if last { LAST } else { 0 };
    end(&mut frame, start, flags).expect("a piece fits a frame");
    let ended = match last {
        true => streams.pop_front(),
        false => {
            streams.rotate_left(1);
            None
        }
    };
    Some((frame, ended))
}

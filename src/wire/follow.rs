//! Following the log of a store that another hawk serves: the feed as it is sent, as it
//! is received, and the task that takes it for a program that serves.
//!
//! Glossary:
//!   feed      the frames that answer `Request::Follow`. The first whole payload is the
//!             header of a segment; see `store::log`. Each later one is records, framed as
//!             a segment frames them, after `end` as a u64
//!   end       the last LSN that the server could send as it sent the payload, by which
//!             a follower knows how far behind it is
//!   beat      a payload without records, sent when there is none to send, which says
//!             that the server is there
//!   position  the LSN that a reader has handled, which its store keeps. The follower
//!             says it with a `Handled` frame, which has no reply
//!
//! NOTE: a feed has its connection to itself, as the follower reads nothing while its
//! handler runs.

use std::collections::VecDeque;
use std::fmt;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};

use tokio::sync::{oneshot, watch};
use tokio::task::{block_in_place, spawn_blocking};
use tokio::time::timeout;

use super::client::{Client, Socket};
use super::{deflate, inflate, Frame, Kind, Request, LARGEST_BLOCK, LAST, WHOLE};
use crate::http::Sending;
use crate::server::{self, Event};
use crate::store::feed::Encoded;
use crate::store::log::{self, Catalog, Tx};

/// How often the server sends a beat.
pub const BEAT: Duration = Duration::from_secs(10);

/// How long a follower waits for a frame before it takes the connection to be lost.
const SILENCE: Duration = Duration::from_secs(40);

/// How long a follower waits before it tries again, at first and at most. Each failure
/// in a row doubles it.
pub(super) const FIRST_WAIT: Duration = Duration::from_millis(200);
pub(super) const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// The most transactions the Lua thread is given at once, so that other events are
/// handled between them.
const MOST_AT_ONCE: usize = 64;

/// How many times in a row a transaction's handler fails before the follower stops,
/// unless the program says.
pub const TRIES: u32 = 10;

/// A failure that the server gave as its answer, and that trying again would only give
/// again.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The payload for `records`, before it is cut into pieces.
pub(super) fn payload(end: u64, records: &[Encoded], compress: bool) -> Result<Vec<u8>> {
    let mut payload = end.to_le_bytes().to_vec();
    for record in records {
        payload.extend_from_slice(&log::frame(record));
    }
    deflate(&payload, compress)
}

/// The payloads of a feed as they are received, over a connection of its own.
pub(super) struct Payloads {
    /// What made the connection, which `socket` has now.
    pub client: Client,
    socket: Socket,
    id: u32,
    pieces: Vec<u8>,
    ended: bool,
}

impl Payloads {
    /// Sends `request`, which a feed answers, over what `connect` gives.
    pub async fn start(
        connect: impl FnOnce() -> Result<Client> + Send + 'static,
        request: Request,
    ) -> Result<Payloads> {
        let started = spawn_blocking(move || {
            let mut client = connect()?;
            let id = client.start(&request)?;
            Ok(Payloads {
                socket: client.detach()?,
                client,
                id,
                pieces: Vec::new(),
                ended: false,
            })
        });
        started.await?
    }

    /// The next whole payload, or `None` at the end of the feed.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.ended {
            return Ok(None);
        }
        loop {
            let Ok(bytes) = timeout(SILENCE, self.socket.frame()).await else {
                bail!("{} sent nothing for {}s", self.client.url(), SILENCE.as_secs());
            };
            let bytes = bytes?;
            let frame = Frame::read(&bytes)?;
            ensure!(frame.id == self.id, "{} sent a reply to no request", self.client.url());
            match frame.kind {
                Kind::Log => {}
                Kind::Failed => {
                    let message = crate::store::codec::Reader::new(frame.payload).text()?.to_string();
                    match [super::BUSY, super::STOPPING].contains(&message.as_str()) {
                        true => bail!(message),
                        false => bail!(Refused(message)),
                    }
                }
                kind => bail!("{} sent {kind:?} out of place", self.client.url()),
            }
            self.pieces.extend_from_slice(frame.payload);
            ensure!(self.pieces.len() <= LARGEST_BLOCK, "a batch of records is too large");
            if frame.flags & LAST != 0 {
                self.ended = true;
                return Ok(None);
            }
            if frame.flags & WHOLE != 0 {
                let pieces = std::mem::take(&mut self.pieces);
                return apart(pieces.len(), || inflate(&pieces)).map(Some);
            }
        }
    }

    /// Sends `frame`, which `make` makes for the id of the feed's request.
    pub async fn post(&mut self, make: impl FnOnce(u32) -> Vec<u8>) -> Result<()> {
        self.socket.post(&make(self.id)).await
    }
}

/// Runs `work` over `bytes` bytes, and if they are many, has other threads take the tasks that
/// this one runs.
pub(super) fn apart<T>(bytes: usize, work: impl FnOnce() -> T) -> T {
    match bytes > 64 << 10 {
        true => block_in_place(work),
        false => work(),
    }
}

/// The mark of `payload` and its records; see `end` in the glossary.
pub(super) fn marked(payload: &[u8]) -> Result<(u64, Vec<&[u8]>)> {
    let (mark, mut rest) = payload
        .split_first_chunk()
        .context("a payload of the feed is damaged")?;
    let mut records = Vec::new();
    while !rest.is_empty() {
        let (record, size) = log::framed(rest).context("a record of the feed is damaged")?;
        records.push(record);
        rest = &rest[size..];
    }
    Ok((u64::from_le_bytes(*mark), records))
}

/// A feed as the follower receives it.
pub struct Feed {
    payloads: Payloads,
    reader: String,
    /// The store the feed is of, whose LSNs mean nothing in another.
    store: u128,
    catalog: Arc<Catalog>,
    /// The LSN after the last that was handled, from which a new connection goes on.
    next: Option<u64>,
    /// The tables of the base the feed began with, which a new connection asks for again
    /// until a transaction has been handled.
    base: Vec<String>,
    /// See `end` in the glossary.
    end: u64,
}

impl Feed {
    /// Follows the store of `client`, which nothing else uses, from LSN `from`, or from
    /// the position of `reader`. With tables in `base`, the first transaction is their
    /// rows; see `Request::Follow`. With `once`, the feed ends with the last commit there
    /// is now.
    pub async fn open(client: Client, reader: &str, from: Option<u64>, base: Vec<String>, once: bool) -> Result<Feed> {
        let (payloads, header) = Feed::start(move || Ok(client), reader, from, base.clone(), once).await?;
        Ok(Feed {
            payloads,
            reader: reader.to_string(),
            store: header.store,
            catalog: Arc::new(header.catalog),
            next: from,
            base,
            end: 0,
        })
    }

    /// See `store` in `store::log`.
    pub fn store(&self) -> u128 {
        self.store
    }

    async fn start(
        connect: impl FnOnce() -> Result<Client> + Send + 'static,
        reader: &str,
        from: Option<u64>,
        base: Vec<String>,
        once: bool,
    ) -> Result<(Payloads, log::Header)> {
        let request = Request::Follow {
            reader: reader.to_string(),
            from,
            once,
            base,
        };
        let mut payloads = Payloads::start(connect, request).await?;
        let payload = payloads.next().await?.context("the feed has no header")?;
        let (header, _) = log::framed(&payload).context("the feed's header is damaged")?;
        Ok((payloads, log::header(header)?))
    }

    /// Connects again, and goes on after the last transaction that was handled.
    async fn reopen(&mut self) -> Result<()> {
        let connect = self.payloads.client.another();
        let base = match self.next {
            Some(_) => Vec::new(),
            None => self.base.clone(),
        };
        let (payloads, header) = Feed::start(connect, &self.reader, self.next, base, false).await?;
        self.payloads = payloads;
        if self.store != header.store {
            bail!(Refused(format!(
                "{} is another store than the one that was followed",
                self.payloads.client.url()
            )));
        }
        self.catalog = Arc::new(header.catalog);
        Ok(())
    }

    /// The next transactions, in order, or `None` at the end of the feed.
    pub async fn transactions(&mut self) -> Result<Option<VecDeque<Tx>>> {
        let Some(payload) = self.payloads.next().await? else {
            return Ok(None);
        };
        apart(payload.len(), || {
            let (end, records) = marked(&payload)?;
            self.end = end;
            let txs = records
                .into_iter()
                .map(|record| Tx::of(log::decoded(record)?, &mut self.catalog));
            txs.collect::<Result<_>>().map(Some)
        })
    }

    /// Says that the transactions up to `lsn` are handled.
    pub async fn handled(&mut self, lsn: u64) -> Result<()> {
        self.next = Some(lsn + 1);
        self.payloads.post(|id| super::handled(id, lsn)).await
    }
}

/// How a follower is doing, which its program can ask at any time.
#[derive(Clone)]
pub struct Status {
    pub state: State,
    /// The last LSN handled since the program began to follow.
    pub lsn: Option<u64>,
    /// See `end` in the glossary.
    pub end: u64,
    /// How many times in a row the next transaction's handler has failed.
    pub failures: u32,
    /// Why the follower last lost its connection, failed or stopped.
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Following,
    Reconnecting,
    /// Waiting to give the handler a transaction that it failed on.
    Retrying,
    Stopped,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Following => "following",
            State::Reconnecting => "reconnecting",
            State::Retrying => "retrying",
            State::Stopped => "stopped",
        }
    }
}

/// What the program and the task of a follower share.
pub struct Control {
    stopped: watch::Sender<bool>,
    tries: u32,
    status: Mutex<Status>,
}

impl Control {
    /// For a follower that stops once a transaction's handler has failed `tries` times in
    /// a row.
    pub fn new(tries: u32) -> Control {
        Control {
            stopped: watch::Sender::new(false),
            tries,
            status: Mutex::new(Status {
                state: State::Following,
                lsn: None,
                end: 0,
                failures: 0,
                error: None,
            }),
        }
    }

    pub fn status(&self) -> Status {
        self.lock().clone()
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn stop(&self) {
        self.stopped.send_replace(true);
        self.lock().state = State::Stopped;
    }

    pub fn stopped(&self) -> bool {
        *self.stopped.borrow()
    }

    /// Waits until it is stopped.
    pub(super) async fn stop_asked(&self) {
        let _ = self.stopped.subscribe().wait_for(|stopped| *stopped).await;
    }

    /// Stops the follower for `error`.
    pub fn fail(&self, error: String) {
        self.stop();
        self.lock().error = Some(error);
    }

    /// Takes how a transaction's handler failed, and gives whether it is to be tried
    /// again. If not, the follower is stopped.
    pub fn failed(&self, error: &str) -> bool {
        let mut status = self.lock();
        status.failures += 1;
        status.error = Some(error.to_string());
        let again = status.failures < self.tries;
        status.state = if again { State::Retrying } else { State::Stopped };
        if !again {
            self.stopped.send_replace(true);
        }
        again
    }

    pub fn handled(&self, lsn: u64) {
        let mut status = self.lock();
        status.lsn = Some(lsn);
        status.failures = 0;
        status.state = State::Following;
    }
}

/// Something from the follower of number `number`, for the Lua thread.
pub struct Followed {
    pub number: usize,
    pub what: What,
}

pub enum What {
    /// Transactions to handle in order, and where to say how that went.
    Transactions(VecDeque<Tx>, oneshot::Sender<Outcome>),
    /// A connection that was lost, and why.
    Lost(String),
    /// A follower that has stopped, as trying again would not help, and why.
    Stopped(String),
}

/// What the handler did with the transactions it was given.
pub struct Outcome {
    /// The LSN of the last that it handled.
    pub handled: Option<u64>,
    /// Those from the one that failed on.
    pub left: VecDeque<Tx>,
    /// Keeps hawk from exiting before the server is told what was handled.
    pub _sending: Sending,
}

/// Starts the task that takes `feed` for follower `number`, until it is stopped. A
/// connection that is lost is made again, and a transaction whose handler fails is given
/// to it again, so each is handled at least once and in order.
pub fn follow(number: usize, feed: Feed, control: Arc<Control>) {
    let mut follower = Follower {
        number,
        feed,
        control,
        events: server::events(),
        wait: FIRST_WAIT,
    };
    server::runtime().spawn(async move { follower.run().await });
}

struct Follower {
    number: usize,
    feed: Feed,
    control: Arc<Control>,
    events: Sender<Event>,
    /// How long to wait after the next failure.
    wait: Duration,
}

impl Follower {
    async fn run(&mut self) {
        loop {
            let Err(mut error) = self.take().await else {
                return;
            };
            let mut told = false;
            loop {
                if self.over() {
                    return;
                }
                let url = self.feed.payloads.client.url().to_string();
                if error.downcast_ref::<Refused>().is_some() {
                    let why = format!("{url}: {error:#}; it is no longer followed");
                    self.control.fail(why.clone());
                    self.tell(What::Stopped(format!("hawk: follow: {why}")));
                    return;
                }
                {
                    let mut status = self.control.lock();
                    status.state = State::Reconnecting;
                    status.error = Some(format!("{error:#}"));
                }
                if !told {
                    self.tell(What::Lost(format!("hawk: follow: {error:#}; trying again")));
                    told = true;
                }
                self.pause().await;
                if self.over() {
                    return;
                }
                let reopened = tokio::select! {
                    reopened = self.feed.reopen() => reopened,
                    () = self.control.stop_asked() => return,
                };
                match reopened {
                    Ok(()) => {
                        self.wait = FIRST_WAIT;
                        self.control.lock().state = State::Following;
                        break;
                    }
                    Err(failed) => error = failed,
                }
            }
        }
    }

    fn over(&self) -> bool {
        server::stopping() || self.control.stopped()
    }

    async fn pause(&mut self) {
        let _ = timeout(self.wait, self.control.stop_asked()).await;
        self.wait = (self.wait * 2).min(LONGEST_WAIT);
    }

    fn tell(&self, what: What) {
        let _ = self.events.send(Event::Followed(Box::new(Followed {
            number: self.number,
            what,
        })));
    }

    /// Gives the Lua thread the transactions as they come. It returns once the follower
    /// is over, and fails if the feed does.
    async fn take(&mut self) -> Result<()> {
        loop {
            let next = tokio::select! {
                next = self.feed.transactions() => next?,
                () = self.control.stop_asked() => None,
            };
            let Some(mut txs) = next else {
                return Ok(());
            };
            self.control.lock().end = self.feed.end;
            while !txs.is_empty() {
                if self.over() {
                    return Ok(());
                }
                let given = txs.drain(..txs.len().min(MOST_AT_ONCE)).collect();
                let (done, outcome) = oneshot::channel();
                let sent = self.events.send(Event::Followed(Box::new(Followed {
                    number: self.number,
                    what: What::Transactions(given, done),
                })));
                // The Lua thread has ended, or has dropped a follower that was stopped.
                let (Ok(()), Ok(outcome)) = (sent, outcome.await) else {
                    return Ok(());
                };
                if let Some(lsn) = outcome.handled {
                    self.wait = FIRST_WAIT;
                    self.feed.handled(lsn).await?;
                }
                let Outcome { left, _sending, .. } = outcome;
                drop(_sending);
                if !left.is_empty() {
                    left.into_iter().rev().for_each(|tx| txs.push_front(tx));
                    self.pause().await;
                }
            }
        }
    }
}

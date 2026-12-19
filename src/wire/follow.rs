//! Following the log of a store that another hawk serves: the feed as it is sent, as it
//! is received, and the thread that takes it for a program that serves.
//!
//! Glossary:
//!   feed      the frames that answer `Request::Follow`. The first whole payload is the
//!             header of a segment; see `store::log`. Each later one is records, framed as
//!             a segment frames them. A `Log` frame with no payload is a beat
//!   beat      a frame that only says that the server is there, sent when no record is
//!   position  the LSN that a reader has handled, which its store keeps. The follower
//!             says it with a `Handled` frame, which has no reply
//!
//! NOTE: a feed has its connection to itself, as the follower reads nothing while its
//! handler runs.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};

use super::client::Client;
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
const FIRST_WAIT: Duration = Duration::from_millis(200);
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// The most transactions the Lua thread is given at once, so that other events are
/// handled between them.
const MOST_AT_ONCE: usize = 64;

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
pub(super) fn payload(records: &[Encoded], compress: bool) -> Result<Vec<u8>> {
    let framed: Vec<u8> = records.iter().flat_map(|record| log::frame(record)).collect();
    deflate(&framed, compress)
}

/// A feed as the follower receives it.
pub struct Feed {
    client: Client,
    id: u32,
    reader: String,
    /// The store the feed is of, whose LSNs mean nothing in another.
    store: u128,
    catalog: Catalog,
    /// The LSN after the last that was handled, from which a new connection goes on.
    next: Option<u64>,
    pieces: Vec<u8>,
    ended: bool,
}

impl Feed {
    /// Follows the store of `client`, which nothing else uses, from the position of
    /// `reader`. With `once`, the feed ends with the last commit there is now.
    pub fn open(client: Client, reader: &str, once: bool) -> Result<Feed> {
        let mut feed = Feed {
            client,
            id: 0,
            reader: reader.to_string(),
            store: 0,
            catalog: Catalog::new(),
            next: None,
            pieces: Vec::new(),
            ended: false,
        };
        feed.start(once)?;
        Ok(feed)
    }

    fn start(&mut self, once: bool) -> Result<()> {
        self.pieces.clear();
        self.id = self.client.start(&Request::Follow {
            reader: self.reader.clone(),
            from: self.next,
            once,
        })?;
        let payload = self.payload()?.context("the feed has no header")?;
        let (header, _) = log::framed(&payload).context("the feed's header is damaged")?;
        let header = log::header(header)?;
        if self.store != 0 && self.store != header.store {
            bail!(Refused(format!(
                "{} is another store than the one that was followed",
                self.client.url()
            )));
        }
        self.store = header.store;
        self.catalog = header.catalog;
        Ok(())
    }

    /// Connects again, and goes on after the last transaction that was handled.
    fn reopen(&mut self) -> Result<()> {
        self.client = self.client.again()?;
        self.start(false)
    }

    /// The next whole payload, or `None` at the end of the feed.
    fn payload(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            let bytes = self.client.frame(Instant::now() + SILENCE)?;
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
                return inflate(&std::mem::take(&mut self.pieces)).map(Some);
            }
        }
    }

    /// The next transactions, in order, or `None` at the end of the feed.
    pub fn transactions(&mut self) -> Result<Option<VecDeque<Tx>>> {
        if self.ended {
            return Ok(None);
        }
        let Some(payload) = self.payload()? else {
            return Ok(None);
        };
        let mut txs = VecDeque::new();
        let mut rest = &payload[..];
        while !rest.is_empty() {
            let (record, size) = log::framed(rest).context("a record of the feed is damaged")?;
            txs.push_back(Tx::of(log::decoded(record)?, &mut self.catalog)?);
            rest = &rest[size..];
        }
        Ok(Some(txs))
    }

    /// Says that the transactions up to `lsn` are handled.
    pub fn handled(&mut self, lsn: u64) -> Result<()> {
        self.next = Some(lsn + 1);
        self.client.post(&super::handled(self.id, lsn))
    }
}

/// Something from the follower of number `number`, for the Lua thread.
pub struct Followed {
    pub number: usize,
    pub what: What,
}

pub enum What {
    /// Transactions to handle in order, and where to say how that went.
    Transactions(VecDeque<Tx>, Sender<Outcome>),
    /// A connection that was lost, or a follower that has ended, and why.
    Failed(String),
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

/// Starts the thread that takes `feed` for follower `number`, until `stopped`. A
/// connection that is lost is made again, and a transaction whose handler fails is given
/// to it again, so each is handled at least once and in order.
pub fn follow(number: usize, feed: Feed, stopped: Arc<AtomicBool>) {
    let mut follower = Follower {
        number,
        feed,
        stopped,
        events: server::events(),
        wait: FIRST_WAIT,
    };
    std::thread::Builder::new()
        .name(format!("hawk-follow-{number}"))
        .spawn(move || follower.run())
        .expect("a follower's thread starts");
}

struct Follower {
    number: usize,
    feed: Feed,
    stopped: Arc<AtomicBool>,
    events: Sender<Event>,
    /// How long to wait after the next failure.
    wait: Duration,
}

impl Follower {
    fn run(&mut self) {
        loop {
            let Err(mut error) = self.take() else {
                return;
            };
            let mut told = false;
            loop {
                if self.over() {
                    return;
                }
                let url = self.feed.client.url().to_string();
                if error.downcast_ref::<Refused>().is_some() {
                    self.tell(format!("hawk: follow: {url}: {error:#}; it is no longer followed"));
                    return;
                }
                if !told {
                    self.tell(format!("hawk: follow: {error:#}; trying again"));
                    told = true;
                }
                self.pause();
                match self.feed.reopen() {
                    Ok(()) => break,
                    Err(failed) => error = failed,
                }
            }
        }
    }

    fn over(&self) -> bool {
        server::stopping() || self.stopped.load(Ordering::SeqCst)
    }

    fn pause(&mut self) {
        let until = Instant::now() + self.wait;
        self.wait = (self.wait * 2).min(LONGEST_WAIT);
        while Instant::now() < until && !self.over() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn tell(&self, why: String) {
        let _ = self.events.send(Event::Followed(Box::new(Followed {
            number: self.number,
            what: What::Failed(why),
        })));
    }

    /// Gives the Lua thread the transactions as they come. It returns once the follower
    /// is over, and fails if the feed does.
    fn take(&mut self) -> Result<()> {
        while let Some(mut txs) = self.feed.transactions()? {
            while !txs.is_empty() {
                if self.over() {
                    return Ok(());
                }
                let given = txs.drain(..txs.len().min(MOST_AT_ONCE)).collect();
                let (done, outcome) = mpsc::channel();
                let sent = self.events.send(Event::Followed(Box::new(Followed {
                    number: self.number,
                    what: What::Transactions(given, done),
                })));
                // The Lua thread has ended, or has dropped a follower that was stopped.
                let (Ok(()), Ok(outcome)) = (sent, outcome.recv()) else {
                    return Ok(());
                };
                if let Some(lsn) = outcome.handled {
                    self.wait = FIRST_WAIT;
                    self.feed.handled(lsn)?;
                }
                let Outcome { left, _sending, .. } = outcome;
                drop(_sending);
                if !left.is_empty() {
                    left.into_iter().rev().for_each(|tx| txs.push_front(tx));
                    self.pause();
                }
            }
        }
        Ok(())
    }
}

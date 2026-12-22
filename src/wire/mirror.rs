//! Mirroring a store that another hawk serves: the feed as a mirror receives it, the task
//! that keeps the mirror connected, the writes it forwards, and promoting it. See
//! `store::mirror` for the terms.
//!
//! Glossary:
//!   link   a mirror's connection to its primary. The feed that answers `Request::Mirror`
//!          is the primary's `Answer`, then, for a base, its manifest and its data file in
//!          parts, and then records as a follower gets them, whose mark is the LSN up to
//!          which commits are confirmed
//!   kept   a frame with the LSNs that a mirror has on disk and has applied. It has no
//!          reply, and the primary's network task takes it, so that no commit waits for
//!          the primary's Lua thread to learn of it
//!   home   an address where the primary may be. The mirror tries each in turn
//!
//! NOTE: the store belongs to the Lua thread, which the mirror's task asks for each
//! change. A base is the exception: it is written beside the store by the mirror's task.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tokio::sync::oneshot;
use tokio::task::block_in_place;
use tokio::time::timeout;

use super::client::{self, Client};
use super::follow::{marked, Control, Payloads, State, FIRST_WAIT, LONGEST_WAIT};
use super::line::Line;
use super::server::{Frames, Reply};
use super::Request;
use crate::server::{self, Event};
use crate::store::disk::{Disk, Real};
use crate::store::feed::Encoded;
use crate::store::mirror::{self, Answer, Claim, Incoming, Start};
use crate::store::Store;
use crate::value::Value;

/// How long one hawk waits for another to connect and to answer what it asks.
const PATIENCE: Duration = Duration::from_secs(5);

/// Where a mirror finds its primary, and what it calls itself there.
#[derive(Clone)]
pub struct Homes {
    pub urls: Vec<String>,
    pub token: String,
    pub name: String,
    /// Whether commits that the primary never had are dropped for a base.
    pub replace: bool,
}

/// See the glossary.
pub struct Link {
    payloads: Payloads,
    pub answer: Answer,
}

impl Link {
    async fn open(url: &str, homes: &Homes, claim: &Claim) -> Result<Link> {
        let (url, token) = (url.to_string(), homes.token.clone());
        let request = Request::Mirror {
            name: homes.name.clone(),
            claim: claim.clone(),
        };
        let connect = move || Client::connect(&url, &token, PATIENCE, false);
        let mut payloads = Payloads::start(connect, request).await?;
        let answer = Answer::decoded(&payloads.next().await?.context("the primary gave no answer")?)?;
        Ok(Link { payloads, answer })
    }

    pub fn url(&self) -> &str {
        self.payloads.client.url()
    }

    /// Writes the base that follows the answer, for the mirror in `directory`.
    pub async fn take_base(&mut self, directory: &Path) -> Result<()> {
        let Start::Base { size, .. } = self.answer.start else {
            return Ok(());
        };
        let disk: Arc<dyn Disk> = Arc::new(Real);
        disk.create_dir_all(directory)
            .with_context(|| format!("cannot make {}", directory.display()))?;
        let manifest = self.payloads.next().await?.context("the base has no manifest")?;
        let mut incoming = Incoming::begin(disk, directory, manifest)?;
        let mut left = size;
        while left > 0 {
            let part = self.payloads.next().await?.context("the base ends early")?;
            block_in_place(|| incoming.write(&part))?;
            left = left
                .checked_sub(part.len() as u64)
                .context("the base is larger than the primary said")?;
        }
        block_in_place(|| incoming.finish())
    }

    /// The next records, which are none for a beat, and the LSN that is confirmed.
    pub async fn records(&mut self) -> Result<(Vec<Encoded>, u64)> {
        let payload = self.payloads.next().await?.context("the primary ended the feed")?;
        let (confirmed, records) = marked(&payload)?;
        Ok((records.into_iter().map(Encoded::from).collect(), confirmed))
    }

    /// Says what the mirror has; see `kept` in the glossary.
    pub async fn kept(&mut self, logged: u64, applied: u64) -> Result<()> {
        self.payloads.post(|id| super::kept(id, logged, applied)).await
    }
}

/// A failure that no other address or later try would change.
#[derive(Debug)]
struct Final(String);

impl std::fmt::Display for Final {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for Final {}

/// Links a mirror that has `claim` to the first of its homes that takes it.
pub async fn link(homes: &Homes, claim: &Claim) -> Result<Link> {
    let mut errors = Vec::new();
    for url in &homes.urls {
        let link = match Link::open(url, homes, claim).await {
            Ok(link) => link,
            Err(error) => {
                errors.push(format!("{url}: {error:#}"));
                continue;
            }
        };
        if link.answer.term < claim.promised {
            errors.push(format!("{url}: {}", crate::store::mirror::OLDER));
            continue;
        }
        if matches!(link.answer.start, Start::Base { diverged: true, .. }) && !homes.replace {
            bail!(Final(format!(
                "the mirror has commits that the store at {url} never had. mirror() with replace = true drops them, and copies the store again"
            )));
        }
        return Ok(link);
    }
    Err(anyhow!(errors.join("; ")))
}

/// Something that the task of mirror `number` has the Lua thread do.
pub struct Mirrored {
    pub number: usize,
    pub what: What,
}

/// What is done with the store, each with where to say how it went. A sender that is
/// dropped ends the task, as the store is no longer a mirror.
pub enum What {
    Claim(oneshot::Sender<Claim>),
    /// Take the primary's answer: cut the log after it, or take the base that was written.
    Join(Answer, oneshot::Sender<Kept>),
    Records(Vec<Encoded>, u64, oneshot::Sender<Kept>),
    /// The connection was lost, or the mirror has stopped, and why.
    Lost(String),
}

/// The LSNs that the mirror has on disk and has applied, or why it can take no more.
pub type Kept = Result<(u64, u64), String>;

/// How a mirror is doing, which its program can ask at any time.
pub struct Mirroring {
    pub homes: Homes,
    pub control: Arc<Control>,
    /// The address of the primary it is linked to, or was last.
    pub url: Mutex<Option<String>>,
    /// The last LSN that the mirror has applied and may show, as of the last records it took.
    applied: Mutex<u64>,
    caught_up: Condvar,
    /// The connections to the primary that no forwarded request uses now.
    idle: Mutex<Vec<Client>>,
}

impl Mirroring {
    pub fn new(homes: Homes, url: Option<String>) -> Mirroring {
        Mirroring {
            homes,
            control: Arc::new(Control::new(1)),
            url: Mutex::new(url),
            applied: Mutex::default(),
            caught_up: Condvar::new(),
            idle: Mutex::default(),
        }
    }

    /// Says that the mirror has applied the commits up to `lsn`, and that readers may be shown
    /// them.
    pub fn applied(&self, lsn: u64) {
        let mut applied = self.applied.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if lsn > *applied {
            *applied = lsn;
            self.caught_up.notify_all();
        }
    }

    /// Waits until the mirror has applied the commits up to `lsn`, for up to `patience`.
    fn wait_for(&self, lsn: u64, patience: Duration) -> Result<()> {
        let applied = self.applied.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (applied, _) = self
            .caught_up
            .wait_timeout_while(applied, patience, |applied| *applied < lsn)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure!(
            *applied >= lsn,
            "the primary took the write, but the mirror did not have it within {}s",
            patience.as_secs()
        );
        Ok(())
    }

    /// A connection to the primary at `url`, idle or new.
    fn connection(&self, url: &str) -> Result<Client> {
        let mut idle = self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        idle.retain(|client| client.url() == url);
        match idle.pop() {
            Some(client) => Ok(client),
            None => {
                drop(idle);
                Client::connect(url, &self.homes.token, client::TIMEOUT, false)
            }
        }
    }
}

/// Sends `request`, a write that the mirror cannot make, on to the primary, and
/// answers `reply` with what the primary gave once the mirror has the commit. The requests of
/// `line` that came after it wait until then.
///
/// NOTE: the primary is asked for its last LSN right after the write, on the same connection,
/// and that reply comes once the commit may be shown. The mirror waits for that LSN, which is
/// the write's or a later one, so that what the peer reads next shows the write.
pub fn forward(mirroring: Arc<Mirroring>, request: Request, mut reply: Reply, line: Arc<Line>) {
    line.forward();
    server::runtime().spawn_blocking(move || {
        reply.frames.clear();
        if let Err(error) = forwarded(&mirroring, &request, &mut reply.frames) {
            reply.frames.fail(&format!("{error:#}"));
        }
        reply.send();
        line.forwarded();
    });
}

fn forwarded(mirroring: &Mirroring, request: &Request, frames: &mut Frames) -> Result<()> {
    let url = mirroring
        .url
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let url = url.context("the store is a mirror that has not yet reached its primary")?;
    let mut primary = mirroring.connection(&url)?;
    let write = primary.start(request)?;
    let last = primary.start(&Request::Lsn)?;
    let written = primary.finish(write);
    let lsn = primary.finish(last);
    mirroring
        .idle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(primary);
    let written = written?;
    let lsn = match lsn? {
        client::Reply::Values(values) => match values.first() {
            Some(Value::Int(lsn)) => *lsn as u64,
            _ => bail!("the primary gave no LSN"),
        },
        client::Reply::Rows(..) => bail!("the primary gave no LSN"),
    };
    mirroring.wait_for(lsn, client::TIMEOUT)?;
    match written {
        client::Reply::Values(values) => frames.values(&values),
        client::Reply::Rows(layout, rows) => frames.rows(&layout, *rows),
    }
}

/// Starts the task that keeps mirror `number`, whose store is in `directory`, linked to
/// its primary until `mirroring` is stopped.
pub fn start(number: usize, mirroring: Arc<Mirroring>, directory: PathBuf) {
    let keeper = Keeper {
        number,
        mirroring,
        directory,
        events: server::events(),
    };
    server::runtime().spawn(async move { keeper.run().await });
}

struct Keeper {
    number: usize,
    mirroring: Arc<Mirroring>,
    directory: PathBuf,
    events: Sender<Event>,
}

/// Why the task ends without an error: hawk stops, or the store is a mirror no more.
#[derive(Debug)]
struct Over;

impl std::fmt::Display for Over {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("the mirror is over")
    }
}

impl std::error::Error for Over {}

impl Keeper {
    async fn run(&self) {
        let control = &self.mirroring.control;
        let (mut wait, mut told) = (FIRST_WAIT, false);
        control.lock().state = State::Reconnecting;
        loop {
            let mut linked = false;
            let Err(error) = self.mirror(&mut linked).await else {
                return;
            };
            if linked {
                (wait, told) = (FIRST_WAIT, false);
            }
            if self.over() || error.downcast_ref::<Over>().is_some() {
                return control.stop();
            }
            if error.downcast_ref::<Final>().is_some() {
                let why = format!("{error:#}; it is no longer mirrored");
                control.fail(why.clone());
                return self.tell(What::Lost(format!("hawk: mirror: {why}")));
            }
            {
                let mut status = control.lock();
                status.state = State::Reconnecting;
                status.error = Some(format!("{error:#}"));
            }
            if !told {
                self.tell(What::Lost(format!("hawk: mirror: {error:#}; trying again")));
                told = true;
            }
            let _ = timeout(wait, control.stop_asked()).await;
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    fn over(&self) -> bool {
        server::stopping() || self.mirroring.control.stopped()
    }

    /// Waits for `work`, or fails with `Over` once the mirror is stopped.
    async fn unless_stopped<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            outcome = work => outcome,
            () = self.mirroring.control.stop_asked() => Err(anyhow!(Over)),
        }
    }

    /// Links to the primary and takes its records until the link is lost. `linked` is set
    /// once the primary has taken the mirror.
    async fn mirror(&self, linked: &mut bool) -> Result<()> {
        let claim = self.ask(What::Claim).await?;
        let mut link = self.unless_stopped(link(&self.mirroring.homes, &claim)).await?;
        self.unless_stopped(link.take_base(&self.directory)).await?;
        let answer = link.answer.clone();
        self.keep(&mut link, |done| What::Join(answer, done)).await?;
        *linked = true;
        *self
            .mirroring
            .url
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(link.url().to_string());
        {
            let mut status = self.mirroring.control.lock();
            status.state = State::Following;
            status.error = None;
        }
        loop {
            let (records, confirmed) = self.unless_stopped(link.records()).await?;
            self.mirroring.control.lock().end = confirmed;
            self.keep(&mut link, |done| What::Records(records, confirmed, done))
                .await?;
        }
    }

    /// Has the Lua thread do what `what` makes, and tells the primary what the mirror then
    /// has.
    async fn keep(&self, link: &mut Link, what: impl FnOnce(oneshot::Sender<Kept>) -> What) -> Result<()> {
        let (logged, applied) = self.ask(what).await?.map_err(Final)?;
        self.mirroring.control.lock().lsn = Some(applied);
        link.kept(logged, applied).await
    }

    async fn ask<T>(&self, what: impl FnOnce(oneshot::Sender<T>) -> What) -> Result<T> {
        let (done, outcome) = oneshot::channel();
        self.tell(what(done));
        outcome.await.map_err(|_| anyhow!(Over))
    }

    fn tell(&self, what: What) {
        let number = self.number;
        let _ = self.events.send(Event::Mirrored(Box::new(Mirrored { number, what })));
    }
}

/// Copies what the primary has now to `store`, a mirror, with no task of its own.
pub fn catch_up(store: &Store, homes: &Homes, directory: &Path, first: Option<Link>) -> Result<()> {
    let mut link = match first {
        Some(link) => link,
        None => {
            let claim = store.claim();
            let mut link = server::wait(link(homes, &claim))?;
            server::wait(link.take_base(directory))?;
            join(store, &link.answer)?;
            link
        }
    };
    let last = link.answer.last;
    let until = Instant::now() + PATIENCE;
    while store.lsn() < last {
        // What is logged may still wait for other mirrors to confirm it.
        if store.logged() >= last && Instant::now() > until {
            break;
        }
        let (records, confirmed) = server::wait(link.records())?;
        store.receive(&records, confirmed)?;
        crate::store::log::sync_pending()?;
        server::wait(link.kept(store.logged(), store.lsn()))?;
    }
    Ok(())
}

/// Whether `error` is one that the mirror's task would give up for.
pub fn is_final(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Final>().is_some()
}

/// Takes `answer` into `store`, once `Link::take_base()` has written the base it brings.
pub fn join(store: &Store, answer: &Answer) -> Result<()> {
    match answer.start {
        Start::After(_) => store.follows(answer),
        Start::Base { .. } => store.adopt(answer),
    }
}

/// What a store says it is, as `Request::Promise` replies.
pub struct Peer {
    pub mirror: bool,
    pub deposed: bool,
    pub term: u64,
    pub promised: u64,
    /// See `Claim::rank()`.
    pub rank: (u64, u64),
    pub applied: u64,
}

impl Peer {
    pub fn of(store: &Store) -> Peer {
        let (standing, claim) = (store.standing(), store.claim());
        Peer {
            mirror: standing.mirror,
            deposed: !standing.mirror && standing.promised > standing.term,
            term: standing.term,
            promised: standing.promised,
            rank: claim.rank(),
            applied: claim.applied,
        }
    }

    /// `mirror`, `deposed` or `primary`.
    pub fn role(&self) -> &'static str {
        match (self.mirror, self.deposed) {
            (true, _) => "mirror",
            (false, true) => "deposed",
            (false, false) => "primary",
        }
    }

    pub fn values(&self) -> Vec<Value<'static>> {
        let mut values = vec![Value::Bool(self.mirror), Value::Bool(self.deposed)];
        let numbers = [self.term, self.promised, self.rank.0, self.rank.1, self.applied];
        values.extend(numbers.map(|number| Value::Int(number as i64)));
        values
    }

    fn read(reply: client::Reply) -> Result<Peer> {
        let client::Reply::Values(values) = reply else {
            bail!("the store did not say what it is");
        };
        let [Value::Bool(mirror), Value::Bool(deposed), Value::Int(term), Value::Int(promised), Value::Int(last), Value::Int(logged), Value::Int(applied)] =
            values[..]
        else {
            bail!("the store did not say what it is");
        };
        Ok(Peer {
            mirror,
            deposed,
            term: term as u64,
            promised: promised as u64,
            rank: (last as u64, logged as u64),
            applied: applied as u64,
        })
    }

    /// Asks the store of `client`, which promises `term` first if it is given.
    pub fn ask(client: &mut Client, term: Option<u64>) -> Result<Peer> {
        Peer::read(client.send(&Request::Promise { term })?)
    }
}

/// Whether one of `homes` is a primary of a later term than `term`.
pub fn superseded(homes: &Homes, term: u64) -> bool {
    homes.urls.iter().any(|url| {
        let peer =
            Client::connect(url, &homes.token, PATIENCE, false).and_then(|mut client| Peer::ask(&mut client, None));
        peer.is_ok_and(|peer| peer.role() == "primary" && peer.term > term)
    })
}

/// Makes `store` the primary in place of the one it mirrors, and gives its term. The other
/// mirrors, at `others`, promise first to take nothing more of the old one. Unless `force`,
/// it fails if the store may lack a commit that was confirmed: if too few of them answer,
/// or one has more than it.
pub fn promote(store: &Store, others: &[String], token: &str, force: bool) -> Result<u64> {
    let standing = store.standing();
    ensure!(standing.mirror, "the store is not a mirror");
    let mut reached = Vec::new();
    let mut unreached = Vec::new();
    let mut highest = standing.promised;
    for url in others {
        let asked = Client::connect(url, token, PATIENCE, false)
            .and_then(|mut client| Peer::ask(&mut client, None).map(|peer| (client, peer)));
        match asked {
            Ok((client, peer)) => {
                highest = highest.max(peer.promised);
                reached.push((client, peer.mirror));
            }
            Err(error) => unreached.push(format!("{url}: {error:#}")),
        }
    }
    let have = 1 + reached.iter().filter(|(_, mirror)| *mirror).count();
    let needed = needed(have + unreached.len(), standing.confirm as usize);
    ensure!(
        force || have >= needed,
        "{needed} mirrors have to answer, counting this one, as any {} of them may alone have a commit that was confirmed, and {have} did ({}); force = true promotes this one anyway",
        standing.confirm,
        unreached.join("; ")
    );
    let term = mirror::new_term(highest);
    for (mut client, mirror) in reached {
        let url = client.url().to_string();
        let peer = match Peer::ask(&mut client, Some(term)) {
            Ok(peer) => peer,
            Err(_) if force => continue,
            Err(error) => return Err(error.context(format!("{url} made no promise, so nothing is promoted"))),
        };
        ensure!(
            force || !mirror || peer.rank <= store.claim().rank(),
            "{url} has more of the log than this mirror, so promote that one; force = true promotes this one anyway, and loses what it lacks"
        );
    }
    store.promoted(term)?;
    Ok(mirror::shown(term))
}

/// How many of `mirrors` have to be asked so that one of them has every commit that
/// `confirm` of them had to confirm.
fn needed(mirrors: usize, confirm: usize) -> usize {
    match confirm {
        0 => 1,
        confirm => (mirrors + 1).saturating_sub(confirm).max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enough_mirrors_are_asked_that_one_has_each_confirmed_commit() {
        for mirrors in 1..=7 {
            assert_eq!(needed(mirrors, 0), 1);
            for confirm in 1..=mirrors {
                let asked = needed(mirrors, confirm);
                assert!(asked + confirm > mirrors && asked + confirm - 1 <= mirrors);
            }
        }
    }
}

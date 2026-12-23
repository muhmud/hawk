//! A store's log as other hawks follow it: past records read from its segments, and then
//! each new one.
//!
//! Glossary:
//!   feed    the records from one LSN on, for one follower
//!   tail    the last records of a log, held in memory while it has a feed, so that a
//!           follower that keeps up needs no read of the disk
//!   synced  the LSN up to which the log is on disk. A feed gives no record past it, as
//!           a crash could lose one that a follower then had
//!   confirmed  the LSN up to which commits stand; see `mirror`. The feed of a reader gives
//!           no record past it, and that of a mirror says what it is
//!   told    the LSN up to which the callers of commits may be told of them. It is less
//!           than `confirmed` only if mirrors must also have applied them
//!   epoch   how many times the log has been cut, after which the feeds of mirrors end
//!
//! NOTE: the thread that runs Lua makes a feed and adds to the tail. The network's tasks
//! read the feed and take what mirrors acknowledge, so what they share is in `Tail`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{bail, ensure, Result};
use tokio::sync::watch;

use super::disk::Disk;
use super::log::{self, Catalog, Placed};
use super::mirror::Described;

/// A record as the log encodes it.
pub type Encoded = Arc<[u8]>;

/// The most bytes of records a tail holds.
const HELD: usize = 4 << 20;

/// The most bytes that `Feed::batch()` gives, but for one record that is larger.
const BATCH: usize = 1 << 20;

/// Why the feed of a mirror ends when its log is cut. The mirror then joins again.
pub const CUT: &str = "the primary has undone commits that were not confirmed";

pub struct Tail {
    state: Mutex<State>,
    /// Notified as a commit is confirmed.
    changed: Condvar,
    progress: watch::Sender<Progress>,
}

/// See the glossary.
#[derive(Clone, Copy, Default, PartialEq)]
struct Progress {
    synced: u64,
    confirmed: u64,
    epoch: usize,
}

/// A commit that waits until `count` mirrors have the log up to `needs`, which is past it
/// for one of an earlier reign; see `mirror`.
struct Waiting {
    lsn: u64,
    needs: u64,
    count: usize,
}

struct Mirror {
    /// The number of its connection, if it has one.
    connection: Option<u64>,
    /// The last LSN on its disk, and the last it has applied.
    logged: u64,
    applied: u64,
}

#[derive(Default)]
struct State {
    /// The segments of the log. The last LSN of the open one may be old.
    placed: Vec<Placed>,
    /// Records in LSN order without a gap, up to the last.
    held: VecDeque<(u64, Encoded)>,
    bytes: usize,
    feeds: usize,
    mirrors: BTreeMap<String, Mirror>,
    /// How many times a mirror has connected.
    connections: u64,
    /// The commits to confirm, and those whose callers are still to be told, in LSN order.
    confirming: VecDeque<Waiting>,
    telling: VecDeque<Waiting>,
    /// Called as either loses one, by the Lua that each wakes; see `Store::serves()`.
    wakes: BTreeMap<u64, Box<dyn Fn() + Send + Sync>>,
}

impl Tail {
    pub fn new(synced: u64) -> Tail {
        Tail {
            state: Mutex::default(),
            changed: Condvar::new(),
            progress: watch::Sender::new(Progress {
                synced,
                confirmed: synced,
                epoch: 0,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes `placed` as the segments of the log.
    pub fn place(&self, placed: Vec<Placed>) {
        self.state().placed = placed;
    }

    /// Adds the record of `lsn`, which the log has just written.
    pub fn append(&self, lsn: u64, record: &[u8]) {
        let mut state = self.state();
        if state.feeds == 0 {
            return;
        }
        state.bytes += record.len();
        state.held.push_back((lsn, record.into()));
        while state.bytes > HELD {
            let Some((_, dropped)) = state.held.pop_front() else {
                break;
            };
            state.bytes -= dropped.len();
        }
    }

    /// Says that the log is on disk up to `lsn`, and wakes the feeds that wait for it.
    pub fn synced(&self, lsn: u64) {
        let state = self.state();
        self.progressed(&state, |progress| progress.synced = lsn.max(progress.synced));
    }

    /// The LSN up to which the log is on disk.
    pub fn on_disk(&self) -> u64 {
        self.progress.borrow().synced
    }

    fn progressed(&self, state: &State, change: impl FnOnce(&mut Progress)) {
        self.progress.send_if_modified(|progress| {
            let before = *progress;
            change(progress);
            let waits = state.confirming.front();
            progress.confirmed = waits.map_or(progress.synced, |waits| progress.synced.min(waits.lsn - 1));
            *progress != before
        });
    }

    /// Has the commit `lsn` wait until `count` mirrors have the log up to `needs` on disk,
    /// and its caller, if `applied`, until they have applied it.
    pub fn waits(&self, lsn: u64, needs: u64, count: usize, applied: bool) {
        let mut state = self.state();
        state.confirming.push_back(Waiting { lsn, needs, count });
        if applied {
            state.telling.push_back(Waiting { lsn, needs, count });
        }
        self.progressed(&state, |_| ());
    }

    /// Takes back `waits()` for the commit `lsn`, the last, which was not logged.
    pub fn forgets(&self, lsn: u64) {
        let mut state = self.state();
        state.confirming.retain(|waits| waits.lsn != lsn);
        state.telling.retain(|waits| waits.lsn != lsn);
        self.progressed(&state, |_| ());
    }

    /// The first commit that waits to be confirmed, or with `told`, whose caller does.
    pub fn waits_from(&self, told: bool) -> Option<u64> {
        let state = self.state();
        let first = |waiting: &VecDeque<Waiting>| waiting.front().map(|waits| waits.lsn);
        let confirming = first(&state.confirming);
        match first(&state.telling).filter(|_| told) {
            Some(telling) => Some(confirming.map_or(telling, |lsn| lsn.min(telling))),
            None => confirming,
        }
    }

    /// Waits until the commits up to `lsn` are confirmed, and gives whether they were by
    /// `until`.
    pub fn wait(&self, lsn: u64, until: Instant) -> bool {
        let mut state = self.state();
        while state.confirming.front().is_some_and(|waits| waits.lsn <= lsn) {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
        true
    }

    /// Has `wake` called in place of the one that the Lua numbered `lua` gave before.
    pub fn wakes(&self, lua: u64, wake: Box<dyn Fn() + Send + Sync>) {
        self.state().wakes.insert(lua, wake);
    }

    /// Takes a connection of the mirror `name`, which has the log up to `lsn`, in place of
    /// any other it has, and gives its number.
    pub fn joined(&self, name: &str, lsn: u64) -> u64 {
        let mut state = self.state();
        state.connections += 1;
        let connection = state.connections;
        let mirror = Mirror {
            connection: Some(connection),
            logged: lsn,
            applied: 0,
        };
        state.mirrors.insert(name.to_string(), mirror);
        self.advance(&mut state);
        connection
    }

    /// Takes what the mirror `name` says over `connection` that it has.
    pub fn acknowledged(&self, name: &str, connection: u64, logged: u64, applied: u64) {
        let mut state = self.state();
        let mirror = state.mirrors.get_mut(name);
        let Some(mirror) = mirror.filter(|mirror| mirror.connection == Some(connection)) else {
            return;
        };
        (mirror.logged, mirror.applied) = (logged, applied);
        self.advance(&mut state);
    }

    pub fn left(&self, name: &str, connection: u64) {
        if let Some(mirror) = self.state().mirrors.get_mut(name) {
            if mirror.connection == Some(connection) {
                mirror.connection = None;
            }
        }
    }

    pub fn connected(&self) -> usize {
        let state = self.state();
        state
            .mirrors
            .values()
            .filter(|mirror| mirror.connection.is_some())
            .count()
    }

    pub fn mirrors(&self) -> Vec<Described> {
        let state = self.state();
        let mirrors = state.mirrors.iter();
        let described = mirrors.map(|(name, mirror)| Described {
            name: name.clone(),
            connected: mirror.connection.is_some(),
            logged: mirror.logged,
            applied: mirror.applied,
        });
        described.collect()
    }

    /// Takes the commits that enough mirrors have off those that wait.
    fn advance(&self, state: &mut State) {
        let State {
            mirrors,
            confirming,
            telling,
            ..
        } = state;
        let before = confirming.len() + telling.len();
        let have = |waits: &mut Waiting, has: fn(&Mirror) -> u64| {
            mirrors.values().filter(|mirror| has(mirror) >= waits.needs).count() >= waits.count
        };
        while confirming
            .pop_front_if(|waits| have(waits, |mirror| mirror.logged))
            .is_some()
        {}
        while telling
            .pop_front_if(|waits| have(waits, |mirror| mirror.applied))
            .is_some()
        {}
        if confirming.len() + telling.len() < before {
            self.progressed(state, |_| ());
            self.changed.notify_all();
            state.wakes.values().for_each(|wake| wake());
        }
    }

    /// Says that the log no longer has the records after `last`. The mirrors' connections
    /// end, so that they join again and cut theirs.
    pub fn truncated(&self, last: u64) {
        let mut state = self.state();
        while let Some((_, dropped)) = state.held.pop_back_if(|(lsn, _)| *lsn > last) {
            state.bytes -= dropped.len();
        }
        state.confirming.retain(|waits| waits.lsn <= last);
        state.telling.retain(|waits| waits.lsn <= last);
        for mirror in state.mirrors.values_mut() {
            mirror.connection = None;
            mirror.logged = mirror.logged.min(last);
            mirror.applied = mirror.applied.min(last);
        }
        self.progressed(&state, |progress| {
            progress.synced = progress.synced.min(last);
            progress.epoch += 1;
        });
    }
}

/// See `feed` in the glossary.
pub struct Feed {
    tail: Arc<Tail>,
    disk: Arc<dyn Disk>,
    store: u128,
    /// The tables before the record of `next`, if they are known without a read of the
    /// log.
    catalog: Option<Catalog>,
    next: u64,
    /// The last LSN to give, or none to go on as commits are made.
    last: Option<u64>,
    /// Records read from a segment and not yet given, which end before `next`.
    read: VecDeque<Encoded>,
    progress: watch::Receiver<Progress>,
    /// For the feed of a mirror, the epoch it began in, and the `confirmed` it last said.
    mirror: Option<(usize, u64)>,
}

impl Feed {
    pub fn new(
        tail: Arc<Tail>,
        disk: Arc<dyn Disk>,
        store: u128,
        catalog: Option<Catalog>,
        next: u64,
        last: Option<u64>,
    ) -> Feed {
        tail.state().feeds += 1;
        Feed {
            progress: tail.progress.subscribe(),
            tail,
            disk,
            store,
            catalog,
            next,
            last,
            read: VecDeque::new(),
            mirror: None,
        }
    }

    /// The records from LSN `next` on for a mirror, confirmed or not.
    pub fn mirror(tail: Arc<Tail>, disk: Arc<dyn Disk>, store: u128, next: u64) -> Feed {
        let epoch = tail.progress.borrow().epoch;
        let mut feed = Feed::new(tail, disk, store, None, next, None);
        feed.mirror = Some((epoch, 0));
        feed
    }

    /// Gives `record` before every other, e.g. the base that `Store::feed_with_base()`
    /// makes, whose LSN is the one before the feed's first.
    pub fn first(&mut self, record: Encoded) {
        self.read.push_front(record);
    }

    /// The header that says which store the feed is of and what its tables are before
    /// its first record, as a segment's does.
    pub async fn header(&mut self) -> Result<Vec<u8>> {
        let first = self.next;
        let catalog = match self.catalog.take() {
            Some(catalog) => catalog,
            None => self.load().await?,
        };
        Ok(log::header_bytes(&log::Header {
            store: self.store,
            first,
            at: 0,
            catalog,
        }))
    }

    /// Whether every record up to `last` has been given.
    pub fn ended(&self) -> bool {
        self.read.is_empty() && self.last.is_some_and(|last| self.next > last)
    }

    /// Waits until there is a record to give, or for a mirror, something to say. It can be
    /// dropped while it waits.
    pub async fn ready(&mut self) {
        if self.read.is_empty() {
            let (next, mirror) = (self.next, self.mirror);
            // The sender is in `tail`, which the feed holds.
            let _ = self
                .progress
                .wait_for(|progress| match mirror {
                    Some((epoch, said)) => {
                        progress.synced >= next || progress.confirmed > said || progress.epoch != epoch
                    }
                    None => progress.confirmed >= next,
                })
                .await;
        }
    }

    /// What goes before the next records: the last LSN that can be given now, or for a
    /// mirror, the LSN that is confirmed.
    pub fn mark(&mut self) -> u64 {
        let confirmed = self.tail.progress.borrow().confirmed;
        match &mut self.mirror {
            Some((_, said)) => {
                *said = confirmed;
                confirmed
            }
            None => self.end(),
        }
    }

    /// The next records, in order, or none while there is none to give.
    pub async fn batch(&mut self) -> Result<Vec<Encoded>> {
        if let Some((epoch, _)) = self.mirror {
            ensure!(self.tail.progress.borrow().epoch == epoch, "{CUT}");
        }
        if self.read.is_empty() && self.next > self.end() {
            return Ok(Vec::new());
        }
        if self.read.is_empty() && !self.held() {
            self.load().await?;
        }
        let mut bytes = 0;
        let mut batch = Vec::new();
        while let Some(record) = self.read.front() {
            bytes += record.len();
            if bytes > BATCH && !batch.is_empty() {
                break;
            }
            batch.extend(self.read.pop_front());
        }
        Ok(batch)
    }

    /// The last LSN that can be given now.
    fn end(&self) -> u64 {
        let progress = *self.tail.progress.borrow();
        let end = match self.mirror {
            Some(_) => progress.synced,
            None => progress.confirmed,
        };
        self.last.map_or(end, |last| last.min(end))
    }

    /// Takes records from the tail, if it holds the next.
    fn held(&mut self) -> bool {
        let end = self.end();
        let state = self.tail.state();
        let Some(first) = state
            .held
            .front()
            .map(|(lsn, _)| *lsn)
            .filter(|first| *first <= self.next)
        else {
            return false;
        };
        let mut bytes = 0;
        for (lsn, record) in state.held.iter().skip((self.next - first) as usize) {
            if *lsn > end || bytes > BATCH {
                break;
            }
            bytes += record.len();
            self.read.push_back(record.clone());
            self.next = lsn + 1;
        }
        !self.read.is_empty()
    }

    /// Reads the records from `next` to the end of its segment, and gives the tables
    /// before them.
    async fn load(&mut self) -> Result<Catalog> {
        let (next, end) = (self.next, self.end());
        let (placed, start) = {
            let state = self.tail.state();
            let placed = state.placed.iter().rfind(|placed| placed.first <= next).cloned();
            (placed, state.placed.first().map(|placed| placed.first))
        };
        let Some(placed) = placed else {
            match start {
                Some(start) => bail!("the log starts at LSN {start}, and LSN {next} is no longer in it"),
                None => bail!("the log no longer holds LSN {next}"),
            }
        };
        let disk = self.disk.clone();
        let read = move || log::records(&*disk, &placed, next, end);
        let (catalog, records) = tokio::task::spawn_blocking(read).await??;
        if records.is_empty() && next <= end {
            bail!("the log no longer holds LSN {next}");
        }
        self.next += records.len() as u64;
        self.read = records.into();
        Ok(catalog)
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let mut state = self.tail.state();
        state.feeds -= 1;
        if state.feeds == 0 {
            state.held.clear();
            state.bytes = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::disk::Sim;
    use super::super::log::{Entry, Log, Op, Record, Segment, Settings};
    use super::*;

    const STORE: u128 = 7;

    /// A log on a simulated disk whose segments hold a few records each.
    fn small() -> Log {
        let settings = Settings {
            keep: Some(i64::MAX / 2),
            segment: Segment::Bytes(200),
            checkpoint: 64 << 20,
            archive: false,
        };
        let (log, _) = Log::open(Arc::new(Sim::new()), Path::new("/log"), STORE, settings, 0).unwrap();
        log
    }

    fn append(log: &mut Log, lsn: u64, sync: bool) {
        let table = Entry {
            name: format!("t{lsn}"),
            fields: vec!["id".to_string()],
            key: vec!["id".to_string()],
            shape: "{}".to_string(),
        };
        let record = Record {
            lsn,
            at: lsn as i64,
            term: 1,
            confirmed: lsn,
            tag: None,
            ops: vec![Op::Table { id: lsn, table }],
        };
        log.append(&record, sync, &Catalog::new).unwrap();
    }

    fn lsns(batch: &[Encoded]) -> Vec<u64> {
        batch.iter().map(|record| log::decoded(record).unwrap().lsn).collect()
    }

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// The LSNs that `feed` gives until it ends.
    async fn all(feed: &mut Feed) -> Vec<u64> {
        let mut given = Vec::new();
        while !feed.ended() {
            feed.ready().await;
            given.extend(lsns(&feed.batch().await.unwrap()));
        }
        given
    }

    #[test]
    fn a_feed_gives_every_record_once_across_segments_and_the_tail() {
        let mut log = small();
        (1..=20).for_each(|lsn| append(&mut log, lsn, true));
        assert!(log.placed().len() > 3, "the log has too few segments");
        for from in 1..=20 {
            let mut feed = log.feed(None, from, Some(20));
            assert_eq!(run(all(&mut feed)), (from..=20).collect::<Vec<_>>());
        }
        // The first records come from the disk, and those made since from the tail.
        let mut feed = log.feed(None, 15, Some(30));
        (21..=30).for_each(|lsn| append(&mut log, lsn, true));
        assert_eq!(run(all(&mut feed)), (15..=30).collect::<Vec<_>>());
        drop(feed);
        append(&mut log, 31, true);
        let mut feed = log.feed(None, 29, Some(31));
        assert_eq!(run(all(&mut feed)), [29, 30, 31]);
    }

    #[test]
    fn a_feed_s_header_has_the_tables_before_its_first_record() {
        let mut log = small();
        (1..=3).for_each(|lsn| append(&mut log, lsn, true));
        let first = log.placed()[0].last.0;
        assert!(first >= 2, "the first segment holds one record");
        let mut feed = log.feed(None, 2, Some(2));
        let header = run(feed.header()).unwrap();
        let header = log::header(&header).unwrap();
        assert_eq!((header.store, header.first), (STORE, 2));
        let names: Vec<_> = header.catalog.values().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["t1"]);
        assert_eq!(run(all(&mut feed)), [2]);
    }

    #[test]
    fn a_feed_waits_for_a_record_to_be_synced() {
        let mut log = small();
        append(&mut log, 1, true);
        let mut feed = log.feed(Some(Catalog::new()), 2, None);
        let waits = |feed: &mut Feed| {
            run(async {
                tokio::select! {
                    biased;
                    _ = feed.ready() => false,
                    _ = std::future::ready(()) => true,
                }
            })
        };
        log.tail().append(2, b"not synced");
        assert!(waits(&mut feed));
        log.tail().synced(2);
        assert!(!waits(&mut feed));
        assert_eq!(&*run(feed.batch()).unwrap()[0], b"not synced");
        assert!(waits(&mut feed));
    }

    #[test]
    fn a_feed_fails_once_the_log_has_dropped_its_next_record() {
        let mut log = small();
        (1..=20).for_each(|lsn| append(&mut log, lsn, true));
        let mut feed = log.feed(None, 1, None);
        // The last record is of time 20, so `keep` of 0 drops every closed segment.
        log.forget_before_for_test(21);
        let error = run(feed.batch()).unwrap_err().to_string();
        assert!(error.contains("LSN 1 is no longer in it"), "{error}");
    }

    #[test]
    fn a_tail_holds_nothing_without_a_feed_and_a_bounded_amount_with_one() {
        let tail = Arc::new(Tail::new(0));
        tail.append(1, b"one");
        assert!(tail.state().held.is_empty());
        let feed = Feed::new(tail.clone(), Arc::new(Sim::new()), STORE, None, 2, None);
        let large = vec![0; HELD / 4];
        (2..20).for_each(|lsn| tail.append(lsn, &large));
        assert!(tail.state().bytes <= HELD && tail.state().held.back().unwrap().0 == 19);
        drop(feed);
        assert!(tail.state().held.is_empty() && tail.state().bytes == 0);
    }
}

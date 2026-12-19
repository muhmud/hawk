//! A store's log as other hawks follow it: past records read from its segments, and then
//! each new one.
//!
//! Glossary:
//!   feed    the records from one LSN on, for one follower
//!   tail    the last records of a log, held in memory while it has a feed, so that a
//!           follower that keeps up needs no read of the disk
//!   synced  the LSN up to which the log is on disk. A feed gives no record past it, as
//!           a crash could lose one that a follower then had
//!
//! NOTE: the thread that runs Lua makes a feed and adds to the tail. The network's tasks
//! read the feed, so what they share is in `Tail`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{bail, Result};
use tokio::sync::watch;

use super::disk::Disk;
use super::log::{self, Catalog, Placed};

/// A record as the log encodes it.
pub type Encoded = Arc<[u8]>;

/// The most bytes of records a tail holds.
const HELD: usize = 4 << 20;

/// The most bytes that `Feed::batch()` gives, but for one record that is larger.
const BATCH: usize = 1 << 20;

pub struct Tail {
    state: Mutex<State>,
    synced: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// The segments of the log. The last LSN of the open one may be old.
    placed: Vec<Placed>,
    /// Records in LSN order without a gap, up to the last.
    held: VecDeque<(u64, Encoded)>,
    bytes: usize,
    feeds: usize,
}

impl Tail {
    pub fn new(synced: u64) -> Tail {
        Tail {
            state: Mutex::default(),
            synced: watch::Sender::new(synced),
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
        self.synced.send_if_modified(|synced| {
            let further = lsn > *synced;
            *synced = lsn.max(*synced);
            further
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
    synced: watch::Receiver<u64>,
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
            synced: tail.synced.subscribe(),
            tail,
            disk,
            store,
            catalog,
            next,
            last,
            read: VecDeque::new(),
        }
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

    /// Waits until there is a record to give. It can be dropped while it waits.
    pub async fn ready(&mut self) {
        if self.read.is_empty() {
            let next = self.next;
            // The sender is in `tail`, which the feed holds.
            let _ = self.synced.wait_for(|synced| *synced >= next).await;
        }
    }

    /// The next records, in order, or none while there is none to give.
    pub async fn batch(&mut self) -> Result<Vec<Encoded>> {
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
    pub fn end(&self) -> u64 {
        let synced = *self.tail.synced.borrow();
        self.last.map_or(synced, |last| last.min(synced))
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
        log.tail_for_test().append(2, b"not synced");
        assert!(waits(&mut feed));
        log.tail_for_test().synced(2);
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

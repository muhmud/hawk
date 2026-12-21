//! A primary and two mirrors on simulated disks, connected, cut off, crashed and promoted
//! at random. A commit that was confirmed must be on every later primary, a commit that was
//! undone must not be on the primary that undid it, and no mirror may show a commit that
//! was not confirmed. Once all are connected, all must hold the same rows.
//!
//! Each commit inserts a row with an id of its own, so that a set of ids says which commits
//! a store holds.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::crash::{generator, runs};
use super::disk::{Disk, Sim};
use super::feed::Feed;
use super::log::{Segment, Settings};
use super::mirror::{next_term, Answer, Claim, Confirm, Incoming, Outcome, Seen, Start};
use super::{Durability, Options, Put, Store};
use crate::schema::{Index, Kind, Partition, Schema, Type};
use crate::value::Value;

type Ids = BTreeSet<i64>;

fn options(mirror: bool, confirm: Confirm, settings: Settings) -> Options {
    Options {
        mirror,
        confirm,
        log: settings,
        ..Options::new(Durability::Commit)
    }
}

fn schema() -> Arc<Schema> {
    Arc::new(Schema {
        fields: vec![
            ("id".to_string(), Type::new(Kind::Integer)),
            ("v".to_string(), Type::new(Kind::Text)),
        ],
        key: vec!["id".to_string()],
        indexes: vec![Index {
            fields: vec!["v".to_string()],
            unique: false,
            filter: None,
        }],
        partition: Some(Partition {
            field: "id".to_string(),
            count: 3,
        }),
        ..Schema::default()
    })
}

struct Node {
    sim: Arc<Sim>,
    /// None while it is down, or for a mirror that has no base yet.
    store: Option<Arc<Store>>,
    link: Option<(Feed, u64)>,
}

struct Cluster {
    nodes: Vec<Node>,
    /// The index of the primary.
    primary: usize,
    confirm: Confirm,
    settings: Settings,
    /// The commits that the primary may still confirm or undo.
    waiting: Vec<(i64, Option<Seen>)>,
    /// Those that were confirmed, and that the primary undid.
    confirmed: Ids,
    undone: Ids,
    next: i64,
}

fn ids(store: &Store) -> Ids {
    let mut ids = Ids::new();
    let table = store.find("t").expect("the store has the table");
    table.check_indexes().unwrap();
    table
        .scan(|_, row| {
            let Value::Int(id) = row[0] else {
                panic!("an id is a number");
            };
            ids.insert(id);
            Ok(true)
        })
        .unwrap();
    ids
}

impl Cluster {
    fn new(confirm: Confirm, settings: Settings) -> Cluster {
        let nodes = (0..3).map(|_| Node {
            sim: Sim::new(),
            store: None,
            link: None,
        });
        let mut cluster = Cluster {
            nodes: nodes.collect(),
            primary: 0,
            confirm,
            settings,
            waiting: Vec::new(),
            confirmed: Ids::new(),
            undone: Ids::new(),
            next: 0,
        };
        cluster.open(0);
        cluster
    }

    fn primary(&self) -> Option<&Arc<Store>> {
        self.nodes[self.primary].store.as_ref()
    }

    /// Opens the store of node `at`, as the primary if it is that.
    fn open(&mut self, at: usize) {
        let mirror = at != self.primary;
        let disk: Arc<dyn Disk> = Arc::new(self.nodes[at].sim.clone());
        if mirror && !disk.exists(Path::new("/store/manifest")) && !disk.exists(Path::new("/store/incoming/whole")) {
            return;
        }
        let options = options(mirror, self.confirm, self.settings);
        let store = Arc::new(Store::open_on(disk, Some(Path::new("/store")), options).unwrap());
        if !mirror {
            store.table("t", schema()).unwrap();
            store.serves(|| ());
        } else if store.holds("t") && self.next % 2 == 0 {
            // Every other time, the table is left to the mirror to make.
            store.table("t", schema()).unwrap();
        }
        self.nodes[at].store = Some(store);
    }

    fn crash(&mut self, at: usize, random: &mut impl FnMut(u64) -> u64) {
        if at == self.primary {
            self.waiting.iter_mut().for_each(|(_, seen)| *seen = None);
        }
        let node = &mut self.nodes[at];
        node.link = None;
        if let Some(store) = node.store.take() {
            // The disk is copied before the store is dropped, as that checkpoints it.
            node.sim = node.sim.crashed(random);
            drop(store);
        }
        for node in &mut self.nodes {
            if at == self.primary {
                node.link = None;
            }
        }
    }

    fn commit(&mut self) {
        let Some(store) = self.primary().cloned() else {
            return;
        };
        let table = store.find("t").unwrap();
        let id = self.next;
        self.next += 1;
        let row = vec![Value::Int(id), Value::Str(format!("v{}", id % 7).into())];
        match store.put(&table, row.into(), Put::Insert) {
            Ok(()) => self.waiting.push((id, store.seen())),
            Err(_) => {
                self.undone.insert(id);
            }
        }
        if self.confirm.count == 0 {
            self.waiting.clear();
            self.confirmed.insert(id);
        }
    }

    /// Takes what has come of the commits that were waiting.
    fn outcomes(&mut self) {
        let Cluster {
            waiting,
            confirmed,
            undone,
            ..
        } = self;
        waiting.retain(|(id, seen)| match seen.as_ref().map(Seen::outcome) {
            Some(Outcome::Confirmed) => {
                confirmed.insert(*id);
                false
            }
            Some(Outcome::Undone) => {
                undone.insert(*id);
                false
            }
            // A crash of the primary leaves it unknown.
            Some(Outcome::Waiting) | None => true,
        });
    }

    fn connect(&mut self, at: usize) {
        let Some(primary) = self.primary().cloned() else {
            return;
        };
        if at == self.primary {
            return;
        }
        let claim = self.nodes[at]
            .store
            .as_ref()
            .map_or(Claim::default(), |store| store.claim());
        let (answer, base, feed, connection) = primary.join(&at.to_string(), claim).unwrap();
        assert_eq!(Answer::decoded(&answer.encoded()).unwrap(), answer);
        if let Some(base) = base {
            let Start::Base { size, .. } = answer.start else {
                panic!("a base comes with its size");
            };
            let disk: Arc<dyn Disk> = Arc::new(self.nodes[at].sim.clone());
            disk.create_dir_all(Path::new("/store")).unwrap();
            let mut incoming = Incoming::begin(disk, Path::new("/store"), base.manifest).unwrap();
            let mut bytes = vec![0; size as usize];
            base.data.read_at(&mut bytes, 0).unwrap();
            bytes.chunks(1000).for_each(|piece| incoming.write(piece).unwrap());
            incoming.finish().unwrap();
            match &self.nodes[at].store {
                Some(store) => store.adopt(&answer).unwrap(),
                None => {
                    self.open(at);
                    let store = self.nodes[at].store.as_ref().unwrap();
                    let start = Start::After(store.logged());
                    store.follows(&Answer { start, ..answer }).unwrap();
                }
            }
        } else {
            self.nodes[at].store.as_ref().unwrap().follows(&answer).unwrap();
        }
        self.nodes[at].link = Some((feed, connection));
    }

    /// Gives the mirror `at` what there is for it, and gives whether there was anything.
    fn pump(&mut self, at: usize) -> bool {
        let Some(primary) = self.primary().cloned() else {
            return false;
        };
        let Node { store, link, .. } = &mut self.nodes[at];
        let (Some(store), Some((feed, connection))) = (store, link) else {
            return false;
        };
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let batch = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = feed.ready() => {}
                _ = std::future::ready(()) => return None,
            }
            Some((feed.mark(), feed.batch().await))
        });
        match batch {
            None => false,
            Some((_, Err(_))) => {
                self.nodes[at].link = None;
                true
            }
            Some((confirmed, Ok(records))) => {
                store.receive(&records, confirmed).unwrap();
                let tail = primary.log_for_test().borrow().tail().clone();
                tail.acknowledged(&at.to_string(), *connection, store.logged(), store.lsn());
                true
            }
        }
    }

    /// Loses the primary for good or for a while, and promotes the better mirror.
    fn fail_over(&mut self, random: &mut impl FnMut(u64) -> u64) {
        let old = self.primary;
        self.crash(old, random);
        let mirrors: Vec<usize> = (0..3).filter(|at| *at != old).collect();
        if mirrors.iter().any(|at| self.nodes[*at].store.is_none()) {
            self.open(old);
            return;
        }
        let store = |at: usize| self.nodes[at].store.as_ref().unwrap();
        let term = mirrors.iter().map(|at| store(*at).standing().promised).max().unwrap();
        let term = next_term(term, random(u64::MAX));
        let best = mirrors
            .iter()
            .copied()
            .max_by_key(|at| store(*at).claim().rank())
            .unwrap();
        let other = mirrors.iter().copied().find(|at| *at != best).unwrap();
        store(other).promise(term).unwrap();
        store(best).promoted(term).unwrap();
        // A mirror that was promoted early may not have the table yet.
        if store(best).find("t").is_none_or(|table| store(best).is_bare(&table)) {
            store(best).table("t", schema()).unwrap();
        }
        store(best).serves(|| ());
        self.primary = best;
        self.nodes.iter_mut().for_each(|node| node.link = None);
        // What it has not confirmed may be confirmed yet, or may be lost with the old one.
        self.waiting.clear();
        self.undone.clear();
        self.open(old);
    }

    fn check(&self, context: &str) {
        let primary = self.primary().expect("the primary is open");
        let held = ids(primary);
        let lost: Vec<_> = self.confirmed.difference(&held).collect();
        assert!(lost.is_empty(), "{context}: the primary lost {lost:?}");
        let back: Vec<_> = self.undone.intersection(&held).collect();
        assert!(back.is_empty(), "{context}: the primary holds {back:?}, which it undid");
        for (at, node) in self.nodes.iter().enumerate() {
            let (Some(store), Some(_)) = (&node.store, &node.link) else {
                continue;
            };
            if !store.holds("t") {
                continue;
            }
            let early: Vec<_> = ids(store)
                .into_iter()
                .filter(|id| self.waiting.iter().any(|(waits, seen)| waits == id && seen.is_some()))
                .collect();
            assert!(early.is_empty(), "{context}: mirror {at} shows {early:?}, which wait");
            // It may know more to be confirmed than a primary that has just been opened.
            assert!(store.lsn() <= primary.lsn(), "{context}: mirror {at} is ahead");
        }
    }
}

#[test]
fn no_confirmed_commit_is_lost_through_crashes_and_promotions() {
    for seed in runs(60) {
        let mut random = generator(seed);
        let confirm = Confirm {
            count: [0, 1, 1, 2][random(4) as usize],
            applied: false,
            timeout: Duration::ZERO,
        };
        let settings = Settings {
            keep: Some([1, i64::MAX / 4][random(2) as usize]),
            segment: Segment::Bytes(1 << (8 + random(5))),
            checkpoint: 64 << 20,
            archive: false,
        };
        let mut cluster = Cluster::new(confirm, settings);
        for step in 0..150 {
            let context = format!("seed {seed}, step {step}, confirm {}", confirm.count);
            let at = random(3) as usize;
            match random(24) {
                0 => {
                    cluster.crash(at, &mut random);
                    cluster.open(at);
                }
                1 if confirm.count > 0 => cluster.fail_over(&mut random),
                2 => cluster.nodes[at].link = None,
                3 => {
                    let primary = cluster.primary().cloned().unwrap();
                    primary.expire().unwrap();
                }
                4 => cluster.primary().unwrap().checkpoint().unwrap(),
                5 => {
                    if let Some(store) = &cluster.nodes[at].store {
                        match random(2) {
                            0 => store.begin_checkpoint().unwrap(),
                            _ => store.land(true).unwrap(),
                        }
                    }
                }
                6..=8 => cluster.connect(at),
                9..=14 => {
                    cluster.pump(at);
                }
                _ => cluster.commit(),
            }
            cluster.outcomes();
            cluster.check(&context);
        }
        let context = format!("seed {seed}, at the end");
        for _ in 0..4 {
            for at in 0..3 {
                if cluster.nodes[at].link.is_none() {
                    cluster.connect(at);
                }
                while cluster.pump(at) {}
            }
        }
        cluster.outcomes();
        cluster.check(&context);
        let all: Vec<Ids> = (0..3)
            .map(|at| ids(cluster.nodes[at].store.as_ref().unwrap()))
            .collect();
        assert!(all[0] == all[1] && all[1] == all[2], "{context}: the stores differ");
        let primary = cluster.primary().unwrap();
        assert_eq!(primary.confirmed(), primary.lsn(), "{context}");
    }
}

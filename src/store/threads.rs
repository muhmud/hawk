//! Tests of a store that several threads have, each with tables of its own as a Lua has them;
//! see `shared`.
//!
//! Each transaction adds a row to `entries` whose number follows the last, and moves an amount
//! between two rows of `accounts`. So the entries of a whole prefix of the commits have the
//! numbers from 1 with none left out, and the accounts always add up to nothing.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::{bail, ensure, Result};

use super::crash::{generator, runs};
use super::disk::Sim;
use super::log::{self, Segment, Settings};
use super::{shared, Durability, Options, Put, Store, Table};
use crate::schema::{Index, Kind, Partition, Schema, Type};
use crate::value::Value;

const ACCOUNTS: i64 = 8;

struct Books {
    store: Arc<Store>,
    entries: Arc<Table>,
    accounts: Arc<Table>,
}

fn schema(value: &str) -> Arc<Schema> {
    Arc::new(Schema {
        fields: vec![
            ("id".to_string(), Type::new(Kind::Integer)),
            (value.to_string(), Type::new(Kind::Integer)),
        ],
        key: vec!["id".to_string()],
        indexes: vec![Index {
            fields: vec![value.to_string()],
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

fn open(sim: &Arc<Sim>, directory: &Path, settings: Settings) -> Result<Books> {
    let options = Options {
        log: settings,
        ..Options::new(Durability::Commit)
    };
    let store = Store::share_on(Arc::new(sim.clone()), Some(directory), options, false)?;
    let entries = store.table("entries", schema("by"))?;
    let accounts = store.table("accounts", schema("amount"))?;
    Ok(Books {
        store,
        entries,
        accounts,
    })
}

fn pairs(table: &Table) -> Result<Vec<(i64, i64)>> {
    let mut rows = Vec::new();
    table.scan(|_, row| {
        let [Value::Int(id), Value::Int(value)] = row else {
            bail!("a row is two numbers");
        };
        rows.push((*id, *value));
        Ok(true)
    })?;
    Ok(rows)
}

impl Books {
    fn set(&self, table: &Arc<Table>, id: i64, value: i64, put: Put) -> Result<()> {
        let row = vec![Value::Int(id), Value::Int(value)];
        self.store.put(table, row.into(), put)
    }

    /// Makes a transaction of the thread `by`, and gives its number.
    fn enter(&self, by: i64, random: &mut impl FnMut(u64) -> u64, failing: bool) -> Result<i64> {
        self.store.transaction(|| {
            let number = pairs(&self.entries)?.len() as i64 + 1;
            let accounts = pairs(&self.accounts)?;
            let amount = |id: i64| {
                accounts
                    .iter()
                    .find(|(known, _)| *known == id)
                    .map_or(0, |known| known.1)
            };
            let (from, moved) = (random(ACCOUNTS as u64) as i64, 1 + random(9) as i64);
            let to = (from + 1 + random(ACCOUNTS as u64 - 1) as i64) % ACCOUNTS;
            self.set(&self.accounts, from, amount(from) - moved, Put::Upsert)?;
            self.set(&self.entries, number, by, Put::Insert)?;
            self.set(&self.accounts, to, amount(to) + moved, Put::Upsert)?;
            ensure!(!failing, "the transaction fails");
            Ok(number)
        })
    }

    /// How many transactions the tables hold, which have to be whole ones.
    fn check(&self, context: &str) -> i64 {
        let (entries, accounts) = shared::reading(|| {
            self.store.refresh();
            (pairs(&self.entries).unwrap(), pairs(&self.accounts).unwrap())
        });
        let numbers: Vec<i64> = entries.iter().map(|(number, _)| *number).collect();
        let whole = numbers.iter().copied().eq(1..=numbers.len() as i64);
        assert!(
            whole,
            "{context}: an entry is missing of {numbers:?}, with {accounts:?}"
        );
        let sum: i64 = accounts.iter().map(|(_, amount)| amount).sum();
        assert_eq!(sum, 0, "{context}: the accounts do not add up");
        entries.len() as i64
    }
}

#[test]
fn threads_that_write_a_store_lose_no_write_and_see_whole_commits() {
    shared::several();
    let (sim, directory) = (Sim::new(), PathBuf::from("/threads"));
    let settings = Settings {
        keep: None,
        segment: Segment::Bytes(1 << 14),
        archive: false,
    };
    let first = open(&sim, &directory, settings).unwrap();
    let ended = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let books = open(&sim, &directory, settings).unwrap();
            let mut last = 0;
            while !ended.load(Ordering::SeqCst) {
                let count = books.check("while others write");
                assert!(count >= last, "a commit was seen, and then not");
                last = count;
            }
        });
        let writers: Vec<_> = (0..4)
            .map(|by| {
                let (sim, directory) = (&sim, &directory);
                scope.spawn(move || {
                    let books = open(sim, directory, settings).unwrap();
                    let mut random = generator(by as u64);
                    for at in 0..300 {
                        let failing = random(5) == 0;
                        assert_eq!(books.enter(by, &mut random, failing).is_err(), failing);
                        match random(40) {
                            0 => books.store.checkpoint().unwrap(),
                            1 => books.store.begin_checkpoint().unwrap(),
                            _ if at % 50 == 0 => drop(books.check("after a commit")),
                            _ => {}
                        }
                    }
                })
            })
            .collect();
        let ran: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        ended.store(true, Ordering::SeqCst);
        ran.into_iter().for_each(|ran| ran.unwrap());
    });
    let count = first.check("in the end");
    let made: Vec<_> = pairs(&first.entries).unwrap();
    assert!((0..4).all(|by| made.iter().any(|(_, made)| *made == by)));
    first.entries.check_indexes().unwrap();
    first.accounts.check_indexes().unwrap();
    drop(first);
    assert_eq!(open(&sim, &directory, settings).unwrap().check("opened again"), count);
}

/// The disk is copied as a crash leaves it while the threads write, and some runs have an
/// operation of the disk fail first.
#[test]
fn what_threads_were_told_is_committed_outlives_a_crash() {
    shared::several();
    for seed in runs(40) {
        let mut random = generator(seed);
        let settings = Settings {
            keep: [None, Some(1), Some(i64::MAX / 4)][random(3) as usize],
            segment: Segment::Bytes(1 << (10 + random(6))),
            archive: false,
        };
        let (sim, directory) = (Sim::new(), PathBuf::from(format!("/crash-{seed}")));
        let first = open(&sim, &directory, settings).unwrap();
        let (fails, defers) = (random(3) == 0, random(2) == 0);
        let (told, ended) = (AtomicI64::new(0), AtomicBool::new(false));
        let copies = std::thread::scope(|scope| {
            for by in 0..3 {
                let (sim, directory, told, ended) = (&sim, &directory, &told, &ended);
                let mut random = generator(seed * 10 + by as u64);
                scope.spawn(move || {
                    // One that fails as it opens has nothing to write.
                    let Ok(books) = open(sim, directory, settings) else {
                        return;
                    };
                    // NOTE: the pending syncs are the process's, and tests beside this one sync
                    // theirs, so a failure here would be one there.
                    log::defer(defers && !fails);
                    while !ended.load(Ordering::SeqCst) {
                        let made = books.enter(by, &mut random, false);
                        let synced = !defers || fails || random(4) == 0 && log::sync_pending().is_ok();
                        if let (Ok(number), true) = (made, synced) {
                            told.fetch_max(number, Ordering::SeqCst);
                        }
                        if random(30) == 0 {
                            let _ = books.store.begin_checkpoint();
                        }
                    }
                    let _ = log::sync_pending();
                    log::defer(false);
                });
            }
            let mut copies = Vec::new();
            for at in 0..6 {
                std::thread::sleep(std::time::Duration::from_micros(200 + random(3000)));
                if fails && at == 3 {
                    sim.fail_after(1 + random(20));
                }
                let before = told.load(Ordering::SeqCst);
                copies.push((before, sim.crashed(&mut random)));
            }
            ended.store(true, Ordering::SeqCst);
            copies
        });
        drop(first);
        for (at, (before, crashed)) in copies.into_iter().enumerate() {
            let context = format!("seed {seed}, crash {at}");
            let directory = PathBuf::from(format!("/crash-{seed}"));
            let books = open(&crashed, &directory, settings).unwrap_or_else(|error| panic!("{context}: {error:#}"));
            let count = books.check(&context);
            assert!(
                count >= before,
                "{context}: {before} were told of, and {count} are there"
            );
            books.entries.check_indexes().unwrap();
            books.accounts.check_indexes().unwrap();
        }
    }
}

/// Each of two threads writes both stores, in the other order.
#[test]
fn a_deadlock_of_two_stores_undoes_one_transaction_and_the_other_commits() {
    shared::several();
    let sim = Sim::new();
    let settings = Settings {
        keep: None,
        segment: Segment::Bytes(1 << 20),
        archive: false,
    };
    let places = [PathBuf::from("/deadlock-a"), PathBuf::from("/deadlock-b")];
    let kept: Vec<_> = places
        .iter()
        .map(|place| open(&sim, place, settings).unwrap())
        .collect();
    for round in 1..=20 {
        let met = std::sync::Barrier::new(2);
        let outcomes: Vec<Result<i64>> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..2)
                .map(|by| {
                    let (sim, places, met) = (&sim, &places, &met);
                    scope.spawn(move || {
                        let mut random = generator(by as u64);
                        let own = open(sim, &places[by], settings)?;
                        let other = open(sim, &places[1 - by], settings)?;
                        met.wait();
                        own.store.transaction(|| {
                            own.enter(by as i64, &mut random, false)?;
                            met.wait();
                            other.enter(by as i64, &mut random, false)
                        })
                    })
                })
                .collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        let failed: Vec<_> = outcomes.iter().filter_map(|outcome| outcome.as_ref().err()).collect();
        assert_eq!(failed.len(), 1, "{outcomes:?}");
        assert!(format!("{:#}", failed[0]).contains("deadlock: "), "{:#}", failed[0]);
        for books in &kept {
            assert_eq!(books.check("after a deadlock"), round);
        }
    }
}

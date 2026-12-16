//! A store on a simulated disk, changed, failed and crashed at random, against a map of
//! what its acknowledged commits made. After a crash, the store must hold every
//! acknowledged commit and nothing else. A commit that failed may be there or not, as
//! a failed write or sync may still have reached the disk; see `disk::Sim`.

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{bail, Result};

use super::disk::Sim;
use super::{Durability, Put, Store, Table};
use crate::schema::{Index, Kind, Schema, Type};
use crate::value::Value;

/// The rows of the table, by `id`.
type Rows = BTreeMap<i64, String>;

/// A change a step makes, as the map makes it.
#[derive(Clone, Debug)]
enum Change {
    Put(i64, String),
    Delete(i64),
}

fn schema() -> Rc<Schema> {
    Rc::new(Schema {
        fields: vec![
            ("id".to_string(), Type::new(Kind::Integer)),
            ("v".to_string(), Type::new(Kind::Text)),
        ],
        strict: false,
        checks: Vec::new(),
        key: vec!["id".to_string()],
        indexes: vec![Index {
            fields: vec!["v".to_string()],
            unique: false,
            filter: None,
        }],
        description: None,
    })
}

fn open(sim: &Arc<Sim>) -> Result<(Store, Rc<Table>)> {
    let store = Store::open_on(Arc::new(sim.clone()), Some(Path::new("/store")), Durability::Commit)?;
    let table = store.table("t", schema())?;
    Ok((store, table))
}

/// The rows of `table`, once its index is checked to hold what the rows give.
fn rows(table: &Table) -> Rows {
    table.check_indexes().unwrap();
    let mut rows = BTreeMap::new();
    table
        .scan(|_, row| {
            let (Value::Int(id), Value::Str(text)) = (&row[0], &row[1]) else {
                panic!("a row of the table is (id, v)");
            };
            rows.insert(*id, text.to_string());
            Ok(true)
        })
        .unwrap();
    rows
}

/// The rows that differ between `a` and `b`, with the text cut short, for a message.
fn differences(a: &Rows, b: &Rows) -> String {
    let short = |text: Option<&String>| text.map(|text| text.chars().take(12).collect::<String>());
    let ids: std::collections::BTreeSet<_> = a.keys().chain(b.keys()).collect();
    let differing: Vec<_> = ids
        .into_iter()
        .filter(|id| a.get(id) != b.get(id))
        .map(|id| format!("{id}: {:?} / {:?}", short(a.get(id)), short(b.get(id))))
        .collect();
    differing.join(", ")
}

/// Asserts that `rows` are `expected`, naming the rows that are not.
fn same(rows: &Rows, expected: &Rows, context: &str) {
    assert!(rows == expected, "{context}: {}", differences(rows, expected));
}

fn apply(rows: &mut Rows, changes: &[Change]) {
    for change in changes {
        match change {
            Change::Put(id, text) => rows.insert(*id, text.clone()),
            Change::Delete(id) => rows.remove(id),
        };
    }
}

/// Makes `changes` as one commit, or as a transaction that fails at its end when
/// `failing`.
fn commit(store: &Store, table: &Rc<Table>, changes: &[Change], failing: bool) -> Result<()> {
    let change = |change: &Change| -> Result<()> {
        match change {
            Change::Put(id, text) => {
                let row = vec![Value::Int(*id), Value::Str(text.clone().into())];
                store.put(table, row.into(), Put::Upsert)
            }
            Change::Delete(id) => {
                let key = table.key(&[Value::Int(*id), Value::Null])?;
                store.delete(table, key).map(|_| ())
            }
        }
    };
    match (changes, failing) {
        ([one], false) => change(one),
        _ => store.transaction(|| {
            for each in changes {
                change(each)?;
            }
            if failing {
                bail!("the transaction fails");
            }
            Ok(())
        }),
    }
}

/// A random number below the one it is given, from `seed`.
fn generator(mut seed: u64) -> impl FnMut(u64) -> u64 {
    move |below: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % below.max(1)
    }
}

/// Opens the store on a crashed copy of `sim`, failing an operation of the open at
/// random, which a second open must recover from.
fn recover(sim: &Arc<Sim>, random: &mut impl FnMut(u64) -> u64) -> (Arc<Sim>, Store, Rc<Table>) {
    let crashed = sim.crashed(random);
    if random(3) == 0 {
        crashed.fail_after(1 + random(6));
        let opened = open(&crashed);
        crashed.clear_failure();
        if let Ok((store, table)) = opened {
            return (crashed, store, table);
        }
    }
    let (store, table) = open(&crashed).expect("a store opens after a crash");
    (crashed, store, table)
}

/// How many runs a test makes: `HAWK_SEEDS` from the environment, or `default`. A
/// longer search sets it, e.g. `HAWK_SEEDS=5000 cargo test --release store::crash`.
pub fn seeds(default: u64) -> u64 {
    std::env::var("HAWK_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(default)
}

#[test]
fn a_store_keeps_what_it_acknowledged_through_failures_and_crashes() {
    for seed in 0..seeds(60) {
        let mut random = generator(seed);
        let mut sim = Sim::new();
        let (mut store, mut table) = open(&sim).unwrap();
        let mut model = Rows::new();
        for step in 0..120 {
            let changes: Vec<Change> = (0..1 + random(3) * random(3))
                .map(|_| match random(3) {
                    0 => Change::Delete(random(40) as i64),
                    _ => Change::Put(
                        random(40) as i64,
                        format!("{seed}.{step} {}", "x".repeat(random(300) as usize)),
                    ),
                })
                .collect();
            let context = format!("seed {seed}, step {step}");
            match random(20) {
                0 => store.checkpoint().unwrap(),
                1 => {
                    drop(table);
                    drop(store);
                    (store, table) = open(&sim).unwrap();
                    same(&rows(&table), &model, &format!("reopened, {context}"));
                }
                2 | 3 => {
                    (sim, store, table) = recover(&sim, &mut random);
                    same(&rows(&table), &model, &format!("crashed, {context}"));
                }
                4..=7 => {
                    sim.fail_after(1 + random(10));
                    let failing = random(4) == 0;
                    let result = commit(&store, &table, &changes, failing);
                    let mut changed = model.clone();
                    apply(&mut changed, &changes);
                    match &result {
                        Ok(()) => {
                            assert!(!failing, "{context}");
                            model = changed.clone();
                        }
                        Err(_) => same(&rows(&table), &model, &format!("undone after a failure, {context}")),
                    }
                    if random(4) == 0 {
                        let _ = store.checkpoint();
                        same(
                            &rows(&table),
                            &model,
                            &format!("after a checkpoint that may fail, {context}"),
                        );
                    }
                    sim.clear_failure();
                    (sim, store, table) = recover(&sim, &mut random);
                    let recovered = rows(&table);
                    let committed = result.is_err() && !failing && recovered == changed;
                    assert!(
                        recovered == model || committed,
                        "after a failure ({result:?}) and a crash, {context}: {}",
                        differences(&recovered, &model)
                    );
                    model = recovered;
                }
                _ => {
                    let failing = random(6) == 0;
                    let result = commit(&store, &table, &changes, failing);
                    assert_eq!(result.is_err(), failing, "{context}: {result:?}");
                    if !failing {
                        apply(&mut model, &changes);
                    }
                    same(&rows(&table), &model, &context);
                }
            }
        }
    }
}

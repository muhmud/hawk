//! Whose turn it is to write a store that several Luas have.
//!
//! Glossary:
//!   turn    the right to write a store. One thread has it at a time, from the start of a
//!           transaction until it is committed or undone, and those that wait get it in the
//!           order they asked
//!   cycle   threads that each wait for a turn that the next has, e.g. `api` has `shop` and
//!           waits for `stock`, which `cleanup` has while it waits for `shop`. None of them
//!           would ever go on, so the last to wait fails
//!
//! NOTE: the lock of `WAITS` is taken before that of a `Turn`, and never after it.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;

/// A thread that takes turns.
#[derive(Clone)]
struct Who {
    number: u64,
    name: Arc<str>,
}

thread_local! {
    static ME: RefCell<Who> = RefCell::new({
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let name = std::thread::current().name().map(str::to_string);
        Who { number, name: name.unwrap_or_else(|| format!("thread {number}")).into() }
    });
}

/// Has errors call this thread `name`, e.g. `api`.
pub fn call_me(name: &str) {
    ME.with_borrow_mut(|me| me.name = name.into());
}

/// The name of this thread in errors.
pub fn my_name() -> Arc<str> {
    ME.with_borrow(|me| me.name.clone())
}

/// Why a thread that would be in a cycle does not wait.
#[derive(Debug)]
pub struct Deadlock(String);

impl std::fmt::Display for Deadlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Deadlock {}

/// What each thread that waits is waiting for, by its number.
static WAITS: Mutex<Option<HashMap<u64, Arc<Turn>>>> = Mutex::new(None);

/// See the glossary.
pub struct Turn {
    /// The store, as errors name it.
    store: Mutex<String>,
    state: Mutex<State>,
    passed: Condvar,
}

#[derive(Default)]
struct State {
    /// NOTE: no thread waits while there is none.
    owner: Option<Who>,
    waiting: VecDeque<Who>,
}

/// How often a thread that waits looks for a cancelled entry of the REPL or Ctrl-C.
const WOKEN: Duration = Duration::from_millis(100);

impl Turn {
    pub fn new(store: String) -> Arc<Turn> {
        Arc::new(Turn {
            store: Mutex::new(store),
            state: Mutex::default(),
            passed: Condvar::new(),
        })
    }

    /// Has errors name the store `store`.
    pub fn call_it(&self, store: &str) {
        *self.store.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = store.to_string();
    }

    pub fn store(&self) -> String {
        self.store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn owner(&self) -> Option<Who> {
        self.state().owner.clone()
    }

    /// Waits for the turn. Fails with a `Deadlock` if that would make a cycle, or as `io::check()`
    /// does.
    ///
    /// NOTE: a thread that has the turn cannot take it again.
    pub fn take(self: &Arc<Self>) -> Result<()> {
        let me = ME.with_borrow(Clone::clone);
        let mut state = self.state();
        if state.owner.is_none() {
            state.owner = Some(me);
            return Ok(());
        }
        state.waiting.push_back(me.clone());
        drop(state);
        let outcome = self.wait(&me);
        waits(|waits| waits.remove(&me.number));
        if outcome.is_err() {
            let mut state = self.state();
            state.waiting.retain(|who| who.number != me.number);
            if state.owner.as_ref().is_some_and(|owner| owner.number == me.number) {
                drop(state);
                self.pass();
            }
        }
        outcome
    }

    fn wait(self: &Arc<Self>, me: &Who) -> Result<()> {
        waits(|waits| -> Result<()> {
            self.in_cycle(me, waits)?;
            waits.insert(me.number, self.clone());
            Ok(())
        })?;
        let mut state = self.state();
        while state.owner.as_ref().is_none_or(|owner| owner.number != me.number) {
            let (woken, timed_out) = self
                .passed
                .wait_timeout(state, WOKEN)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = woken;
            if timed_out.timed_out() {
                drop(state);
                crate::io::check()?;
                state = self.state();
            }
        }
        Ok(())
    }

    /// Fails if `me`, which is about to wait for this turn, would be in a cycle.
    fn in_cycle(self: &Arc<Self>, me: &Who, waits: &HashMap<u64, Arc<Turn>>) -> Result<()> {
        let mut told = Vec::new();
        let mut turn = self.clone();
        while let Some(owner) = turn.owner() {
            if owner.number == me.number {
                // A first owner that is `me` was passed the turn since it asked.
                return match told.is_empty() {
                    true => Ok(()),
                    false => Err(anyhow::Error::new(Deadlock(format!(
                        "deadlock: {} waits for {}, so its transaction is undone and may be run again",
                        me.name,
                        told.join(", ")
                    )))),
                };
            }
            let Some(next) = waits.get(&owner.number).filter(|next| !Arc::ptr_eq(next, &turn)) else {
                return Ok(());
            };
            told.push(format!(
                "{}, which {} has while it waits for {}",
                turn.store(),
                owner.name,
                next.store()
            ));
            turn = next.clone();
        }
        Ok(())
    }

    /// Gives the turn to the thread that has waited longest.
    pub fn pass(&self) {
        let mut state = self.state();
        state.owner = state.waiting.pop_front();
        let waits = state.owner.is_some();
        drop(state);
        if waits {
            self.passed.notify_all();
        }
    }
}

fn waits<T>(with: impl FnOnce(&mut HashMap<u64, Arc<Turn>>) -> T) -> T {
    let mut waits = WAITS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    with(waits.get_or_insert_default())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Barrier;

    use super::*;

    #[test]
    fn one_thread_at_a_time_has_the_turn() {
        let turn = Turn::new("shop".to_string());
        let (inside, count) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..2000 {
                        turn.take().unwrap();
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                        count.fetch_add(1, Ordering::SeqCst);
                        inside.fetch_sub(1, Ordering::SeqCst);
                        turn.pass();
                    }
                });
            }
        });
        assert_eq!(count.into_inner(), 16_000);
    }

    /// Each of three threads has a turn and asks for the next one's. One fails, and the
    /// others then go on.
    #[test]
    fn the_last_thread_of_a_cycle_fails_and_the_others_go_on() {
        for _ in 0..50 {
            let turns: Vec<_> = ["a", "b", "c"].map(|name| Turn::new(name.to_string())).into();
            let (held, failed) = (Barrier::new(3), Mutex::new(Vec::new()));
            std::thread::scope(|scope| {
                for at in 0..3 {
                    let (turns, held, failed) = (&turns, &held, &failed);
                    scope.spawn(move || {
                        call_me(&format!("part{at}"));
                        turns[at].take().unwrap();
                        held.wait();
                        match turns[(at + 1) % 3].take() {
                            Ok(()) => turns[(at + 1) % 3].pass(),
                            Err(error) => failed.lock().unwrap().push(error.to_string()),
                        }
                        turns[at].pass();
                    });
                }
            });
            let failed = failed.into_inner().unwrap();
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(failed[0].starts_with("deadlock: part"), "{failed:?}");
            assert!(turns.iter().all(|turn| turn.owner().is_none()));
        }
    }
}

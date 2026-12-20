//! Whose turn it is to use what several Luas share: a store, one of its partitions or tables.
//!
//! Glossary:
//!   turn      the right to use one of those. A thread has it alone, or together with others that
//!             only need that nobody has it alone. It keeps it until its transaction is committed
//!             or undone. Those that wait get it in the order they asked
//!   raise     to ask for a turn alone that one has together with others. It goes before those
//!             that wait, as they wait for it
//!   blockers  whom a thread that waits for a turn waits for: those that have it, and those that
//!             asked before
//!   cycle     threads that each wait for the next, e.g. `api` has `shop` and waits for `stock`,
//!             which `cleanup` has while it waits for `shop`. None of them would ever go on, so
//!             the last to wait fails
//!
//! NOTE: the lock of `WAITS` is taken before that of a `Turn`, and never after it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// How many turns this thread has.
    static HELD: Cell<usize> = const { Cell::new(0) };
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

/// How a thread has a turn; see the glossary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Together,
    Alone,
}

/// See the glossary.
pub struct Turn {
    /// What it is of, as errors name it, e.g. the store.
    name: Mutex<String>,
    state: Mutex<State>,
    passed: Condvar,
}

/// NOTE: no thread waits that could have the turn.
#[derive(Default)]
struct State {
    /// Those that have the turn: one alone, or any number together.
    holders: Vec<Who>,
    alone: bool,
    waiting: VecDeque<(Who, Mode)>,
}

impl State {
    fn has(&self, who: u64) -> bool {
        self.holders.iter().any(|holder| holder.number == who)
    }

    /// Whether nobody that has the turn keeps `who` from it.
    fn admits(&self, who: u64, mode: Mode) -> bool {
        match mode {
            Mode::Together => !self.alone,
            Mode::Alone => self.holders.iter().all(|holder| holder.number == who),
        }
    }

    fn admit(&mut self, who: Who, mode: Mode) {
        if !self.has(who.number) {
            self.holders.push(who);
        }
        self.alone = mode == Mode::Alone;
    }

    /// Gives the turn to those that wait, in order, for as long as it admits them.
    fn go_on(&mut self) -> bool {
        let mut any = false;
        while self
            .waiting
            .front()
            .is_some_and(|(who, mode)| self.admits(who.number, *mode))
        {
            let (who, mode) = self.waiting.pop_front().expect("one waits");
            self.admit(who, mode);
            any = true;
        }
        any
    }

    fn waits(&self, who: u64) -> bool {
        self.waiting.iter().any(|(waiting, _)| waiting.number == who)
    }

    /// See the glossary. Each comes with whether it has the turn.
    fn blockers(&self, who: u64) -> Vec<(Who, bool)> {
        let Some(place) = self.waiting.iter().position(|(waiting, _)| waiting.number == who) else {
            return Vec::new();
        };
        let mode = self.waiting[place].1;
        let keeps = |holder: &&Who| holder.number != who && (self.alone || mode == Mode::Alone);
        let holders = self.holders.iter().filter(keeps).map(|holder| (holder.clone(), true));
        let before = self
            .waiting
            .iter()
            .take(place)
            .map(|(waiting, _)| (waiting.clone(), false));
        holders.chain(before).collect()
    }
}

/// How often a thread that waits looks for a cancelled entry of the REPL or Ctrl-C.
const WOKEN: Duration = Duration::from_millis(100);

/// How many turns this thread has, of any store.
pub fn held() -> usize {
    HELD.get()
}

impl Turn {
    pub fn new(name: String) -> Arc<Turn> {
        Arc::new(Turn {
            name: Mutex::new(name),
            state: Mutex::default(),
            passed: Condvar::new(),
        })
    }

    /// Has errors call it `name`.
    pub fn call_it(&self, name: &str) {
        *self.name.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = name.to_string();
    }

    pub fn name(&self) -> String {
        self.name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits for the turn. Fails with a `Deadlock` if that would make a cycle, or as `io::check()`
    /// does.
    ///
    /// NOTE: a thread that has the turn can only raise it. If that fails, it has it as before.
    pub fn take(self: &Arc<Self>, mode: Mode) -> Result<()> {
        let me = ME.with_borrow(Clone::clone);
        let mut state = self.state();
        let raises = state.has(me.number);
        if state.admits(me.number, mode) && (raises || state.waiting.is_empty()) {
            state.admit(me, mode);
            drop(state);
            HELD.set(HELD.get() + !raises as usize);
            return Ok(());
        }
        match raises {
            true => state.waiting.push_front((me.clone(), mode)),
            false => state.waiting.push_back((me.clone(), mode)),
        }
        drop(state);
        let outcome = self.wait(&me);
        waits(|waits| waits.remove(&me.number));
        if outcome.is_err() {
            let mut state = self.state();
            match state.waits(me.number) {
                true => state.waiting.retain(|(who, _)| who.number != me.number),
                // It was given the turn meanwhile.
                false if raises => state.alone = false,
                false => state.holders.retain(|who| who.number != me.number),
            }
            self.gone_on(state);
            return outcome;
        }
        HELD.set(HELD.get() + !raises as usize);
        Ok(())
    }

    fn wait(self: &Arc<Self>, me: &Who) -> Result<()> {
        waits(|waits| -> Result<()> {
            waits.insert(me.number, self.clone());
            let mut told = Vec::new();
            match self.leads_to(me.number, me.number, waits, &mut HashSet::new(), &mut told) {
                false => Ok(()),
                true => Err(anyhow::Error::new(Deadlock(format!(
                    "deadlock: {} waits for {}, so its transaction is undone and may be run again",
                    me.name,
                    told.join(", ")
                )))),
            }
        })?;
        let mut state = self.state();
        while state.waits(me.number) {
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

    /// Whether `who`, which waits for this turn, waits for `me` in the end. `told` then says by
    /// what way. `seen` has the threads that do not.
    fn leads_to(
        &self,
        me: u64,
        who: u64,
        waits: &HashMap<u64, Arc<Turn>>,
        seen: &mut HashSet<u64>,
        told: &mut Vec<String>,
    ) -> bool {
        let blockers = self.state().blockers(who);
        for (blocker, has) in blockers {
            if blocker.number == me {
                return true;
            }
            let Some(next) = waits.get(&blocker.number).filter(|_| seen.insert(blocker.number)) else {
                continue;
            };
            told.push(format!(
                "{}, which {} {} while it waits for {}",
                self.name(),
                blocker.name,
                if has { "has" } else { "asked for before" },
                next.name()
            ));
            if next.leads_to(me, blocker.number, waits, seen, told) {
                return true;
            }
            told.pop();
        }
        false
    }

    /// Passes on the turn, which this thread has.
    pub fn pass(&self) {
        let me = ME.with_borrow(|me| me.number);
        let mut state = self.state();
        state.holders.retain(|who| who.number != me);
        state.alone = false;
        self.gone_on(state);
        HELD.set(HELD.get() - 1);
    }

    fn gone_on(&self, mut state: MutexGuard<'_, State>) {
        let any = state.go_on();
        drop(state);
        if any {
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
                        turn.take(Mode::Alone).unwrap();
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
                        turns[at].take(Mode::Alone).unwrap();
                        held.wait();
                        match turns[(at + 1) % 3].take(Mode::Alone) {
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
            assert!(turns.iter().all(|turn| turn.state().holders.is_empty()));
        }
    }

    /// Threads have the turn together or alone, and some raise it. Nobody has it while another
    /// has it alone, and all end.
    #[test]
    fn a_turn_is_had_by_one_alone_or_by_any_together() {
        let turn = Turn::new("rates".to_string());
        let (alone, together, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let most = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for by in 0..6 {
                let (turn, alone, together, failed, most) = (&turn, &alone, &together, &failed, &most);
                scope.spawn(move || {
                    let by_itself = || {
                        assert_eq!(alone.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(together.load(Ordering::SeqCst), 0);
                        alone.fetch_sub(1, Ordering::SeqCst);
                    };
                    for round in 0..2000 {
                        if (round + by) % 5 == 0 {
                            turn.take(Mode::Alone).unwrap();
                            by_itself();
                            turn.pass();
                            continue;
                        }
                        turn.take(Mode::Together).unwrap();
                        most.fetch_max(together.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        assert_eq!(alone.load(Ordering::SeqCst), 0);
                        std::thread::yield_now();
                        together.fetch_sub(1, Ordering::SeqCst);
                        if (round + by) % 7 == 0 {
                            match turn.take(Mode::Alone) {
                                Ok(()) => by_itself(),
                                Err(error) => {
                                    assert!(error.is::<Deadlock>(), "{error:#}");
                                    failed.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                        turn.pass();
                    }
                    assert_eq!(held(), 0);
                });
            }
        });
        assert!(most.into_inner() > 1);
        assert!(turn.state().holders.is_empty() && turn.state().waiting.is_empty());
    }

    /// Two that have a turn together both raise it: one fails, and the other then has it.
    #[test]
    fn of_two_that_raise_a_turn_one_fails() {
        let turn = Turn::new("rates".to_string());
        for _ in 0..50 {
            let both = Barrier::new(2);
            let raised: Vec<bool> = std::thread::scope(|scope| {
                let raises = || {
                    turn.take(Mode::Together).unwrap();
                    both.wait();
                    let raised = turn.take(Mode::Alone).is_ok();
                    turn.pass();
                    raised
                };
                let threads = [scope.spawn(raises), scope.spawn(raises)];
                threads.map(|thread| thread.join().unwrap()).into()
            });
            assert_eq!(raised.iter().filter(|raised| **raised).count(), 1);
        }
    }

    /// One that waits behind another waits for it too: `b` asks for the turn behind `w`, which
    /// waits for `a`, which then asks for what `b` has.
    #[test]
    fn a_cycle_through_one_that_asked_before_is_found() {
        let (rates, stock) = (Turn::new("rates".to_string()), Turn::new("stock".to_string()));
        let until = |count: usize| {
            while rates.state().waiting.len() < count {
                std::thread::yield_now();
            }
        };
        std::thread::scope(|scope| {
            rates.take(Mode::Together).unwrap();
            scope.spawn(|| {
                rates.take(Mode::Alone).unwrap();
                rates.pass();
            });
            until(1);
            scope.spawn(|| {
                stock.take(Mode::Alone).unwrap();
                rates.take(Mode::Together).unwrap();
                rates.pass();
                stock.pass();
            });
            until(2);
            let error = stock.take(Mode::Alone).unwrap_err().to_string();
            rates.pass();
            assert!(error.contains("asked for before while it waits for rates"), "{error}");
        });
    }
}

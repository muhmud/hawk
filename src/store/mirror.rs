//! A store that other hawks keep copies of, and the copies.
//!
//! Glossary:
//!   primary      the store that takes writes. Its log is what its mirrors copy
//!   mirror       a copy of the primary's log and of its tables, which takes no writes
//!   logged       the last LSN in a store's log
//!   confirmed    the LSN up to which commits stand. With `confirm` of 1 or more, a commit
//!                stands once that many mirrors have it on disk, and until then it can be
//!                undone. Nobody is shown a commit past it
//!   tail         the commits of a log past `confirmed`. A mirror has them in its log, and
//!                does not apply them to its tables until the primary confirms them
//!   term         a number that rises when a mirror is promoted, and when a primary undoes
//!                commits. Two logs that hold a record of the same LSN and term are the
//!                same up to it, as a term's records come from one store's log alone
//!   reign        the terms of one primary from its promotion on: the first, and those that
//!                its undos begin. It is the part of a term above `UNDOS`
//!   terms        the first LSN of each term, e.g. `[(1, 1), (2, 40)]`
//!   promised     the highest term a store has been told of. A mirror takes no records of
//!                a primary with a lower one, and a primary with a lower one is deposed
//!   claim        what a mirror says it has as it connects
//!   base         the primary's manifest and data file, which a mirror takes when the log
//!                no longer holds what it lacks, or it has commits the primary never had
//!   bare         a table of a mirror that its program has not declared, made from the
//!                table's shape
//!
//! NOTE: a reign begins with a record of its own, and the records before it are confirmed
//! only with it. Without that, enough mirrors could have a record of an earlier reign, and
//! a mirror with a later but shorter log could still be promoted over them.
//!
//! NOTE: the standing is on disk before it counts: before a promise is given, and before
//! the log is cut for an undo. Otherwise a crash could give two records one LSN and term.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Weak;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};

use super::codec::{self, Reader};
use super::disk::{Disk, Handle};
use super::feed::{self, Encoded};
use super::locked::Locked;
use super::log::{self, Log, Op, Record};
use super::{entry, manifested, shape, Durability, Kept, Put, Store, Table, Undo};

/// The bits of a term that count a primary's undos, and those above them that tell apart
/// two mirrors that are promoted without knowing of each other.
const UNDOS: u32 = 12;
const APART: u32 = 12;

/// The term of a mirror that is promoted when the highest term known is `highest`.
pub fn next_term(highest: u64, random: u64) -> u64 {
    let number = (highest >> (UNDOS + APART)) + 1;
    ((number << APART) | (random & ((1 << APART) - 1))) << UNDOS
}

/// `next_term()` with bits of its own.
pub fn new_term(highest: u64) -> u64 {
    next_term(highest, super::new_id() as u64)
}

/// `term` as people are told it: how many times the store's mirrors were promoted, from 1.
pub fn shown(term: u64) -> u64 {
    term >> (UNDOS + APART)
}

/// How a store's commits wait for its mirrors; see `confirmed` in the glossary.
#[derive(Clone, Copy, Debug)]
pub struct Confirm {
    /// How many mirrors must have a commit, or 0 to wait for none.
    pub count: usize,
    /// Whether a mirror must also have applied it before its caller is told.
    pub applied: bool,
    pub timeout: Duration,
}

impl Default for Confirm {
    fn default() -> Confirm {
        Confirm {
            count: 0,
            applied: false,
            timeout: Duration::from_secs(5),
        }
    }
}

/// What a store is to the others with its id, kept in the file `standing`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Standing {
    pub mirror: bool,
    /// Whether the store is the primary because it was promoted.
    pub promoted: bool,
    /// The term of the next commit.
    pub term: u64,
    pub promised: u64,
    /// For a mirror, how many mirrors its primary has confirm each commit.
    pub confirm: u64,
}

impl Standing {
    /// A store that has never had a mirror.
    pub const FIRST: Standing = Standing {
        mirror: false,
        promoted: false,
        term: 1 << (UNDOS + APART),
        promised: 1 << (UNDOS + APART),
        confirm: 0,
    };

    pub fn read(disk: &dyn Disk, directory: &Path) -> Result<Standing> {
        let path = directory.join("standing");
        if !disk.exists(&path) {
            return Ok(Standing::FIRST);
        }
        let bytes = disk.read(&path)?;
        let (payload, _) = log::framed(&bytes).with_context(|| format!("{} is damaged", path.display()))?;
        let mut reader = Reader::new(payload);
        let role = reader.byte()?;
        Ok(Standing {
            mirror: role == 1,
            promoted: role == 2,
            term: reader.u64()?,
            promised: reader.u64()?,
            confirm: reader.u64()?,
        })
    }

    fn write(self, disk: &dyn Disk, directory: &Path) -> Result<()> {
        let mut payload = vec![match (self.mirror, self.promoted) {
            (true, _) => 1,
            (false, true) => 2,
            (false, false) => 0,
        }];
        for number in [self.term, self.promised, self.confirm] {
            payload.extend_from_slice(&number.to_le_bytes());
        }
        replace(disk, directory, "standing", &log::frame(&payload))
    }
}

/// Puts `bytes` in the file `name` of `directory`, whole or not at all.
fn replace(disk: &dyn Disk, directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let temporary = directory.join(format!("{name}.tmp"));
    write(disk, &temporary, bytes)?;
    disk.rename(&temporary, &directory.join(name))?;
    disk.sync_dir(directory)?;
    Ok(())
}

fn write(disk: &dyn Disk, path: &Path, bytes: &[u8]) -> Result<()> {
    let file = disk.open(path)?;
    file.set_len(0)?;
    file.write_at(bytes, 0)?;
    file.sync(true)?;
    Ok(())
}

/// See the glossary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Claim {
    /// The store's id, or 0 for a mirror that has nothing yet.
    pub store: u128,
    /// The last LSN of its log, and the last it has applied.
    pub logged: u64,
    pub applied: u64,
    /// The terms of the records of its log.
    pub terms: Vec<(u64, u64)>,
    pub promised: u64,
}

impl Claim {
    pub fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.store.to_le_bytes());
        for number in [self.logged, self.applied, self.promised, self.terms.len() as u64] {
            codec::varint(out, number);
        }
        for (term, first) in &self.terms {
            codec::varint(out, *term);
            codec::varint(out, *first);
        }
    }

    /// The term and the LSN of its last record. Of two mirrors, the one for which this is
    /// greater has every confirmed commit that the other has.
    pub fn rank(&self) -> (u64, u64) {
        (self.terms.last().map_or(0, |(term, _)| *term), self.logged)
    }

    /// The last LSN up to which its log and one that ends at `last` with `terms` are the
    /// same.
    fn shared(&self, terms: &[(u64, u64)], last: u64) -> u64 {
        let end = |terms: &[(u64, u64)], at: usize, last| terms.get(at + 1).map_or(last, |(_, first)| first - 1);
        let ours = terms.iter().enumerate().rev();
        for (at, (term, _)) in ours {
            if let Some(theirs) = self.terms.iter().position(|(known, _)| known == term) {
                return end(terms, at, last).min(end(&self.terms, theirs, self.logged));
            }
        }
        0
    }

    pub fn read(reader: &mut Reader<'_>) -> Result<Claim> {
        let store = u128::from(reader.u64()?) | (u128::from(reader.u64()?) << 64);
        Ok(Claim {
            store,
            logged: reader.varint()?,
            applied: reader.varint()?,
            promised: reader.varint()?,
            terms: (0..reader.count()?)
                .map(|_| Ok((reader.varint()?, reader.varint()?)))
                .collect::<Result<_>>()?,
        })
    }
}

/// What the primary answers a claim with, before the records.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub term: u64,
    /// How many mirrors are to confirm each commit.
    pub confirm: u64,
    /// The last LSN of the primary's log.
    pub last: u64,
    pub start: Start,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Start {
    /// The mirror cuts its log after this LSN, and the records after it follow.
    After(u64),
    /// The base follows: its manifest, then this many bytes of its data file.
    Base {
        size: u64,
        /// Whether the mirror has commits that the primary never had.
        diverged: bool,
    },
}

impl Answer {
    pub fn encoded(&self) -> Vec<u8> {
        let mut out = self.term.to_le_bytes().to_vec();
        out.extend_from_slice(&self.confirm.to_le_bytes());
        out.extend_from_slice(&self.last.to_le_bytes());
        match self.start {
            Start::After(lsn) => {
                out.push(0);
                out.extend_from_slice(&lsn.to_le_bytes());
            }
            Start::Base { size, diverged } => {
                out.push(1 + diverged as u8);
                out.extend_from_slice(&size.to_le_bytes());
            }
        }
        out
    }

    pub fn decoded(bytes: &[u8]) -> Result<Answer> {
        let mut reader = Reader::new(bytes);
        let (term, confirm, last) = (reader.u64()?, reader.u64()?, reader.u64()?);
        let (kind, number) = (reader.byte()?, reader.u64()?);
        let start = match kind {
            0 => Start::After(number),
            _ => Start::Base {
                size: number,
                diverged: kind == 2,
            },
        };
        Ok(Answer {
            term,
            confirm,
            last,
            start,
        })
    }
}

/// A base as its primary sends it. The data file only grows until a compaction makes
/// another, so `data` can be read while the store takes commits.
pub struct Base {
    pub manifest: Vec<u8>,
    pub data: Arc<dyn Handle>,
    pub size: u64,
}

/// A commit that can still be undone, or a commit of the tail that cannot.
pub(super) struct Unconfirmed {
    pub lsn: u64,
    /// What it replaced. None for one that nobody was told of and that stays: a commit
    /// from before the store was opened or served, or one that changes a table's schema.
    pub undo: Option<Vec<Undo>>,
    /// The readers whose positions it logged.
    pub readers: Vec<String>,
    pub deadline: Instant,
}

/// The commits up to an LSN that something was shown, which waits until they are
/// confirmed; see `Store::seen()`.
#[derive(Clone)]
pub struct Seen {
    store: Arc<Store>,
    lsn: u64,
    /// How many undos the store had done.
    undone: usize,
    /// When the caller is told that it waited too long, which happens only if the store
    /// holds commits that cannot be undone.
    pub until: Instant,
}

/// What has come of the commits of a `Seen`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Waiting,
    Confirmed,
    Undone,
}

impl Seen {
    /// Why the caller is not shown what it asked for, once commits were undone or it has
    /// waited too long.
    pub fn error(&self) -> anyhow::Error {
        match self.outcome() {
            Outcome::Undone => not_confirmed(self.store.options.confirm.count),
            _ => anyhow!(UNCONFIRMED),
        }
    }

    pub fn outcome(&self) -> Outcome {
        let undone = self.store.undone.borrow();
        if undone[self.undone..].iter().any(|from| *from <= self.lsn) {
            return Outcome::Undone;
        }
        match self.store.waits_from(true).is_none_or(|from| from > self.lsn) {
            true => Outcome::Confirmed,
            false => Outcome::Waiting,
        }
    }
}

/// Called, on any thread, as a commit is confirmed.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

thread_local! {
    /// The stores of this thread whose commits wait for mirrors, and what they call as
    /// commits are confirmed, once the program serves.
    static CONFIRMING: RefCell<(Vec<Weak<Store>>, Option<Wake>)> = RefCell::default();
}

fn confirming() -> Vec<Arc<Store>> {
    CONFIRMING.with_borrow_mut(|(stores, _)| {
        stores.retain(|store| store.strong_count() > 0);
        stores.iter().filter_map(Weak::upgrade).collect()
    })
}

/// Notes `store` among those whose commits wait for mirrors, if they do.
pub fn watch(store: &Arc<Store>) {
    if store.options.confirm.count == 0 {
        return;
    }
    let wake = CONFIRMING.with_borrow_mut(|(stores, wake)| {
        stores.push(Arc::downgrade(store));
        wake.clone()
    });
    if let Some(wake) = wake {
        store.serves(move || wake());
    }
}

/// Says that the program now answers others; see `Store::serves()`.
pub fn serves(wake: Wake) {
    for store in confirming() {
        let wake = wake.clone();
        store.serves(move || wake());
    }
    CONFIRMING.with_borrow_mut(|(_, known)| *known = Some(wake));
}

/// What a caller has been shown of the stores that have commits not yet confirmed.
pub fn seen() -> Vec<Seen> {
    confirming().iter().filter_map(Store::seen).collect()
}

/// Runs `Store::settle()` for every store, and gives the first error.
pub fn settle() -> Result<()> {
    let settled: Vec<Result<()>> = confirming().iter().map(|store| store.settle()).collect();
    settled.into_iter().collect()
}

/// When the next commit is to be undone if it is not confirmed.
pub fn deadline() -> Option<Instant> {
    confirming().iter().filter_map(|store| store.deadline()).min()
}

/// Undoes the commits that have waited too long, and gives an error for each store that
/// had any.
pub fn expire() -> Vec<anyhow::Error> {
    let expired = |store: &Arc<Store>| match store.expire() {
        Ok(false) => None,
        Ok(true) => Some(not_confirmed(store.options.confirm.count)),
        Err(error) => Some(error),
    };
    confirming().iter().filter_map(expired).collect()
}

/// Runs `Store::dispatch()` for every store, whose listeners are given commits once they
/// are confirmed. Gives each error.
pub fn dispatch() -> Vec<anyhow::Error> {
    confirming().iter().filter_map(|store| store.dispatch().err()).collect()
}

/// The error of a commit that was undone.
pub fn not_confirmed(count: usize) -> anyhow::Error {
    anyhow!(
        "the commit was not confirmed by {count} {} in time, so it is undone. A mirror that is promoted may still have it, so a retry has to be safe to repeat",
        if count == 1 { "mirror" } else { "mirrors" }
    )
}

/// A mirror as `Store::mirrors()` describes it.
#[derive(Clone, Debug)]
pub struct Described {
    pub name: String,
    pub connected: bool,
    pub logged: u64,
    pub applied: u64,
}

impl Store {
    pub fn is_mirror(&self) -> bool {
        self.standing.get().mirror
    }

    pub fn standing(&self) -> Standing {
        self.standing.get()
    }

    /// Writes `standing` to disk and takes it.
    fn stand(&self, standing: Standing) -> Result<()> {
        if let Some(files) = self.files.as_ref().filter(|files| !files.memory) {
            standing
                .write(&*files.disk, &files.directory)
                .context("cannot write the store's standing")?;
        }
        self.standing.set(standing);
        Ok(())
    }

    /// Notes that the record `lsn` has the term `term`.
    pub(super) fn in_term(&self, term: u64, lsn: u64) {
        let mut terms = self.terms.borrow_mut();
        if terms.last().is_none_or(|(last, _)| *last != term) {
            terms.push((term, lsn));
        }
    }

    fn log(&self) -> Result<&Locked<Log>> {
        let files = self.files.as_ref();
        files
            .and_then(|files| files.log.as_ref())
            .ok_or_else(|| anyhow!("the store keeps no log, as log = false asks"))
    }

    #[cfg(test)]
    pub fn log_for_test(&self) -> &Locked<Log> {
        self.log().unwrap()
    }

    /// The LSN of the first commit that waits for mirrors, if any does. With `told`, also
    /// one that they are only still to apply; see `Confirm::applied`.
    pub(super) fn waits_from(&self, told: bool) -> Option<u64> {
        self.log().ok()?.borrow().tail().waits_from(told)
    }

    /// The LSN of the last commit that stands; see `confirmed` in the glossary.
    pub fn confirmed(&self) -> u64 {
        self.waits_from(false).map_or(self.lsn.get(), |from| from - 1)
    }

    /// What a caller has been shown if the store has commits that are not confirmed.
    pub fn seen(self: &Arc<Self>) -> Option<Seen> {
        self.waits_from(true).map(|_| Seen {
            store: self.clone(),
            lsn: self.lsn.get(),
            undone: self.undone.borrow().len(),
            until: Instant::now() + self.options.confirm.timeout,
        })
    }

    /// Says that the program now answers others, from when a commit that mirrors do not
    /// confirm is refused or undone. `wake` is called, on any thread, as commits are
    /// confirmed.
    pub fn serves(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.serving.set(true);
        if let Ok(log) = self.log() {
            log.borrow().tail().wakes(self.lua, Box::new(wake));
        }
    }

    /// Fails if the store cannot take a write now: a mirror, a deposed primary, or one
    /// with too few mirrors connected.
    pub(super) fn stands(&self) -> Result<()> {
        let standing = self.standing.get();
        if standing.mirror {
            bail!("the store is a mirror, which takes no writes until it is promoted");
        }
        if standing.promised > standing.term {
            bail!("a mirror of the store was promoted, so this store takes no more writes; open it with mirror()");
        }
        let confirm = self.options.confirm.count;
        if confirm > 0 && self.serving.get() {
            let connected = self.log()?.borrow().tail().connected();
            if connected < confirm {
                bail!("a commit needs {confirm} mirrors to confirm it, and {connected} are connected");
            }
        }
        Ok(())
    }

    /// Drops what was kept to undo the commits that are confirmed now.
    pub(super) fn settled(&self) {
        let from = self.waits_from(false);
        let mut unconfirmed = self.unconfirmed.borrow_mut();
        while unconfirmed
            .front()
            .is_some_and(|commit| from.is_none_or(|from| commit.lsn < from))
        {
            unconfirmed.pop_front();
        }
    }

    /// When the first commit that can be undone is to be, if it is not confirmed.
    pub fn deadline(&self) -> Option<Instant> {
        self.settled();
        let unconfirmed = self.unconfirmed.borrow();
        let mut last = None;
        for commit in unconfirmed.iter().rev().take_while(|commit| commit.undo.is_some()) {
            last = Some(commit.deadline);
        }
        last
    }

    /// Undoes the commits from the first that has waited too long on, if one has. Gives
    /// whether it undid any.
    pub fn expire(&self) -> Result<bool> {
        let due = || self.deadline().is_some_and(|deadline| deadline <= Instant::now());
        if !due() {
            return Ok(false);
        }
        let _turn = self.turn()?;
        if !due() {
            return Ok(false);
        }
        let from = {
            let unconfirmed = self.unconfirmed.borrow();
            let last = unconfirmed
                .iter()
                .rev()
                .take_while(|commit| commit.undo.is_some())
                .last();
            last.expect("a commit has a deadline").lsn
        };
        self.undo_from(from)?;
        Ok(true)
    }

    /// Waits until every commit is confirmed, or undoes those that are not in time and
    /// fails.
    pub fn settle(&self) -> Result<()> {
        if self.waits_from(false).is_none() {
            self.settled();
            return Ok(());
        }
        log::sync_pending().context("cannot sync the store's log")?;
        let tail = self.log()?.borrow().tail().clone();
        let until = Instant::now() + self.options.confirm.timeout;
        if tail.wait(self.viewed(), until) {
            self.settled();
            return Ok(());
        }
        let _turn = self.turn()?;
        let undoable = self.deadline().is_some();
        if undoable {
            let from = {
                let unconfirmed = self.unconfirmed.borrow();
                let last = unconfirmed
                    .iter()
                    .rev()
                    .take_while(|commit| commit.undo.is_some())
                    .last();
                last.expect("a commit can be undone").lsn
            };
            self.undo_from(from)?;
        }
        Err(match undoable {
            true => not_confirmed(self.options.confirm.count),
            false => anyhow!(UNCONFIRMED),
        })
    }

    /// Undoes the commits from LSN `from` on, last first. Their LSNs are given again, in a
    /// new term, by which a mirror that has them knows to cut them.
    fn undo_from(&self, from: u64) -> Result<()> {
        let _turn = self.turn()?;
        let standing = self.standing.get();
        let term = standing.term + 1;
        let cut = self
            .stand(Standing {
                term,
                promised: term.max(standing.promised),
                ..standing
            })
            .and_then(|()| self.log()?.borrow_mut().truncate(from - 1));
        if cut.is_err() {
            self.log()?.borrow().fail();
        }
        let mut unconfirmed = self.unconfirmed.borrow_mut();
        while let Some(commit) = unconfirmed.pop_back_if(|commit| commit.lsn >= from) {
            self.undo_any(commit.undo.unwrap_or_default());
            for reader in commit.readers {
                // `once()` takes the position back with the transaction it names.
                if reader.starts_with(":once:") {
                    self.readers.borrow_mut().remove(&reader);
                } else {
                    self.unsaved.borrow_mut().insert(reader);
                }
            }
        }
        drop(unconfirmed);
        self.lsn.set(from - 1);
        self.terms.borrow_mut().retain(|(_, first)| *first < from);
        self.cut_queues(from);
        self.undone.borrow_mut().push(from);
        cut
    }

    /// The mirrors that have connected since the store was opened.
    pub fn mirrors(&self) -> Vec<Described> {
        match self.log() {
            Ok(log) => log.borrow().tail().mirrors(),
            Err(_) => Vec::new(),
        }
    }

    /// Takes the mirror `name` with `claim`: how it starts, the base if it needs one, the
    /// records that follow, and the number of its connection, which its acknowledgements
    /// come with.
    pub fn join(&self, name: &str, claim: Claim) -> Result<(Answer, Option<Base>, feed::Feed, u64)> {
        let _turn = self.turn()?;
        let standing = self.standing.get();
        ensure!(!standing.mirror, "{}", NOT_PRIMARY);
        if claim.promised > standing.term {
            self.stand(Standing {
                promised: claim.promised.max(standing.promised),
                ..standing
            })?;
            bail!("{}", DEPOSED);
        }
        ensure!(standing.promised <= standing.term, "{}", DEPOSED);
        ensure!(
            self.keeps_log(),
            "a store that is mirrored has to keep its log, e.g. store(\"data\", {{ keep = \"1d\" }})"
        );
        let files = self.files.as_ref().filter(|files| !files.memory && !files.read_only);
        let files = files.context("a store in memory, or opened read-only, has no mirrors")?;
        self.landed();
        ensure!(
            claim.store == 0 || claim.store == self.id.get(),
            "the mirror is of another store"
        );
        let log = self.log()?.borrow();
        let last = self.lsn.get();
        // NOTE: the mirror keeps every record that the two logs share. One that it cut could
        // be confirmed, and have no other copy if this store is then lost.
        let shared = claim.shared(&self.terms.borrow(), last);
        let diverged = claim.store != 0 && shared < claim.applied;
        let held = shared == last || log.start().is_some_and(|(start, _)| start <= shared + 1);
        let after = (claim.store != 0 && !diverged && held).then_some(shared);
        let (start, base) = match after {
            Some(lsn) => (Start::After(lsn), None),
            None => {
                // NOTE: the log holds every record after the manifest, as it has to for the
                // store to be opened again.
                let manifest = files.disk.read(&files.directory.join("manifest"))?;
                let data = files.data.borrow().1.clone();
                let size = data.size()?;
                let start = Start::Base { size, diverged };
                let base = Base { manifest, data, size };
                (start, Some(base))
            }
        };
        let from = match &base {
            Some(base) => manifested(&base.manifest)?.lsn,
            None => after.expect("a mirror without a base resumes"),
        };
        let connection = log.tail().joined(name, from);
        let feed = log.feed_mirror(from + 1);
        let answer = Answer {
            term: standing.term,
            confirm: self.options.confirm.count as u64,
            last,
            start,
        };
        Ok((answer, base, feed, connection))
    }

    /// What this store, as a mirror, has.
    pub fn claim(&self) -> Claim {
        let mut terms = self.terms.borrow().clone();
        for record in self.unapplied.borrow().iter() {
            if terms.last().is_none_or(|(term, _)| *term != record.term) {
                terms.push((record.term, record.lsn));
            }
        }
        Claim {
            store: self.id.get(),
            logged: self.logged(),
            applied: self.lsn.get(),
            terms,
            promised: self.standing.get().promised,
        }
    }

    /// The last LSN of the log; see the glossary.
    pub fn logged(&self) -> u64 {
        let unapplied = self.unapplied.borrow();
        unapplied.back().map_or(self.lsn.get(), |record| record.lsn)
    }

    /// Takes `answer`, of the primary that this mirror has joined, which sends no base.
    pub fn follows(&self, answer: &Answer) -> Result<()> {
        let _turn = self.turn()?;
        let standing = self.standing.get();
        ensure!(answer.term >= standing.promised, "{}", OLDER);
        let Start::After(last) = answer.start else {
            bail!("a base is taken by adopt()");
        };
        ensure!(
            last >= self.lsn.get(),
            "the primary would undo commits that were confirmed"
        );
        if last < self.logged() {
            self.log()?.borrow_mut().truncate(last)?;
            self.unapplied.borrow_mut().retain(|record| record.lsn <= last);
        }
        let standing = Standing {
            mirror: true,
            promoted: false,
            term: answer.term,
            promised: answer.term,
            confirm: answer.confirm,
        };
        // A store that is opened as a mirror is one on disk only once a primary has taken it.
        let files = self.files.as_ref().context("a mirror is on disk")?;
        if standing != self.standing.get() || standing != Standing::read(&*files.disk, &files.directory)? {
            self.stand(standing)?;
        }
        Ok(())
    }

    /// Logs `records` of the primary, and applies those up to `confirmed`. The log is
    /// synced as a commit's is; see `log::defer()`.
    pub fn receive(&self, records: &[Encoded], confirmed: u64) -> Result<()> {
        let _turn = self.turn()?;
        let standing = self.standing.get();
        ensure!(standing.mirror, "the store is no longer a mirror");
        ensure!(standing.term >= standing.promised, "{}", OLDER);
        for bytes in records {
            let record = log::decoded(bytes)?;
            if record.lsn <= self.logged() {
                continue;
            }
            ensure!(
                record.lsn == self.logged() + 1,
                "LSN {} came after LSN {}",
                record.lsn,
                self.logged()
            );
            let sync = self.sync == Durability::Commit;
            let catalog = || self.catalog_ahead();
            self.log()?
                .borrow_mut()
                .append_encoded(record.lsn, record.at, bytes, sync, &catalog)?;
            self.unapplied.borrow_mut().push_back(record);
        }
        self.apply(confirmed)
    }

    /// The tables as the records that are logged and not applied leave them.
    fn catalog_ahead(&self) -> log::Catalog {
        let mut catalog = self.named();
        for op in self.unapplied.borrow().iter().flat_map(|record| &record.ops) {
            match op {
                Op::Table { id, table } => {
                    catalog.retain(|_, entry| entry.name != table.name);
                    catalog.insert(*id, table.clone());
                }
                Op::Drop { id } => {
                    catalog.remove(id);
                }
                _ => {}
            }
        }
        catalog
    }

    /// Applies the logged records up to `confirmed`.
    fn apply(&self, confirmed: u64) -> Result<()> {
        while let Some(record) = self
            .unapplied
            .borrow_mut()
            .pop_front_if(|record| record.lsn <= confirmed)
        {
            let lsn = record.lsn;
            self.take(record).with_context(|| {
                format!("the record of LSN {lsn} cannot be applied, so the mirror has to be copied again")
            })?;
        }
        self.reload_columns(false)?;
        self.keep_up(true)
    }

    /// Applies `record` to the tables.
    fn take(&self, record: Record) -> Result<()> {
        let listened = !self.listeners.borrow().is_empty() || self.awaits();
        if listened || self.others_listen() {
            let tx = log::Tx::of(record.clone(), &mut self.named())?;
            if !tx.changes.is_empty() {
                let tx = Arc::new(tx);
                self.told.borrow_mut().push(tx.clone());
                if listened {
                    self.queue.borrow_mut().push_back((tx, None));
                }
            }
        }
        for (at, op) in record.ops.into_iter().enumerate() {
            match &op {
                Op::Table { id, table } => {
                    let known = self.catalog.borrow().get(&table.name).cloned();
                    let same = known.is_some_and(|known| known.id == *id && known.entry(&table.name) == *table);
                    if !same && self.tables.borrow().contains_key(&table.name) {
                        // The tables are written as the record before this one left them.
                        ensure!(at == 0, "a table changes in the middle of a record");
                        self.retire(&table.name)?;
                    }
                }
                Op::Put { id, .. } | Op::Delete { id, .. } => {
                    if let Some(table) = self.of_id(*id) {
                        put_back(&table, op)?;
                        continue;
                    }
                }
                _ => {}
            }
            self.replay(op)?;
        }
        self.lsn.set(record.lsn);
        self.time.set(self.time.get().max(record.at));
        self.in_term(record.term, record.lsn);
        Ok(())
    }

    pub(super) fn of_id(&self, id: u64) -> Option<Arc<Table>> {
        self.tables.borrow().values().find(|table| table.id == id).cloned()
    }

    /// Makes the tables that a mirror's program has not declared; see `bare`.
    pub(super) fn complete(&self) -> Result<()> {
        if !self.is_mirror() && (self.options.shared || self.bare.borrow().is_empty()) {
            return Ok(());
        }
        let lacks = || {
            let (catalog, tables) = (self.catalog.borrow(), self.tables.borrow());
            catalog.keys().any(|name| !tables.contains_key(name))
        };
        if !lacks() {
            return Ok(());
        }
        let _turn = self.turn()?;
        let missing: Vec<(String, String)> = {
            let (catalog, tables) = (self.catalog.borrow(), self.tables.borrow());
            let missing = catalog.iter().filter(|(name, _)| !tables.contains_key(*name));
            missing
                .map(|(name, known)| (name.clone(), known.shape.clone()))
                .collect()
        };
        for (name, text) in missing {
            let schema = shape::schema(&serde_json::from_str(&text)?).with_context(|| name.clone())?;
            self.declared_as(&name, Arc::new(schema), false, &[])?;
            self.bare.borrow_mut().insert(name);
        }
        Ok(())
    }

    /// Puts the declared table `name` back among those the store holds for a declaration
    /// to come. What the program has of it takes no more reads.
    pub(super) fn retire(&self, name: &str) -> Result<()> {
        self.complete()?;
        self.write_pages(true)?;
        let Some(table) = self.tables.borrow_mut().remove(name) else {
            return Ok(());
        };
        let mut kept = self.kept.borrow_mut();
        for (stored, fields, tree) in table.manifested() {
            let pages = tree.pages.borrow();
            let pages = pages.iter();
            let pages = pages
                .map(|(first, slot)| (first.to_vec(), slot.place().expect("the pages were written")))
                .collect();
            kept.insert(stored, Kept { fields, pages });
        }
        table.retired.set(true);
        self.bare.borrow_mut().remove(name);
        Ok(())
    }

    /// Takes the base in the directory `incoming` of the store's, as `Incoming` wrote it,
    /// in place of all that this mirror holds. The tables that the program declared go on
    /// with the rows of the base, if it has them with the same schema.
    pub fn adopt(&self, answer: &Answer) -> Result<()> {
        let _turn = self.turn()?;
        ensure!(answer.term >= self.standing.get().promised, "{}", OLDER);
        let files = self.files.as_ref().context("a mirror is on disk")?;
        self.landed();
        self.stand(Standing {
            mirror: true,
            promoted: false,
            term: answer.term,
            promised: answer.term,
            confirm: answer.confirm,
        })?;
        swap(&*files.disk, &files.directory)?;
        let bytes = files.disk.read(&files.directory.join("manifest"))?;
        let manifest = manifested(&bytes)?;
        let data = files.disk.open(&files.directory.join(&manifest.data))?;
        *files.data.borrow_mut() = (manifest.data.clone(), data);
        let (log, _) = Log::open(
            files.disk.clone(),
            &files.directory.join("log"),
            manifest.id,
            self.options.log,
            manifest.lsn,
        )?;
        *self.log()?.borrow_mut() = log;
        self.id.set(manifest.id);
        self.lsn.set(manifest.lsn);
        self.time.set(manifest.time);
        *self.terms.borrow_mut() = manifest.terms;
        *self.readers.borrow_mut() = manifest.readers;
        *self.prepared.borrow_mut() = manifest.prepared;
        *self.kept.borrow_mut() = manifest.kept;
        self.pending.borrow_mut().clear();
        self.unapplied.borrow_mut().clear();
        self.cut_queues(0);
        self.adopted.set(self.adopted.get() + 1);
        let before = std::mem::replace(&mut *self.catalog.borrow_mut(), manifest.catalog);
        let tables: BTreeMap<String, Arc<Table>> = self.tables.borrow().clone();
        for (name, table) in tables {
            let known = self.catalog.borrow().get(&name).cloned();
            let same = match (before.get(&name), &known) {
                (Some(was), Some(now)) => was.id == now.id && was.entry(&name) == now.entry(&name),
                _ => false,
            };
            if !same {
                self.tables.borrow_mut().remove(&name);
                self.bare.borrow_mut().remove(&name);
                table.retired.set(true);
                continue;
            }
            let mut kept = self.kept.borrow_mut();
            for (stored, _, tree) in table.manifested() {
                *tree.pages.borrow_mut() = Default::default();
                if let Some(pages) = kept.remove(&stored) {
                    tree.load(&pages.pages, &self.data());
                    if let Some(indexed) = table
                        .indexes
                        .iter()
                        .find(|indexed| indexed.stored_name(&name) == stored)
                    {
                        indexed.built.set(true);
                    }
                } else if let Some(indexed) = table
                    .indexes
                    .iter()
                    .find(|indexed| indexed.stored_name(&name) == stored)
                {
                    indexed.built.set(false);
                }
            }
            kept.retain(|stored, _| !stored.starts_with(&format!("{name}\0")));
            drop(kept);
            for (at, indexed) in table.indexes.iter().enumerate() {
                if !indexed.built.get() {
                    table.build(at)?;
                    indexed.built.set(true);
                }
            }
        }
        self.reload_columns(true)
    }

    /// Promises to take no records of a term below `term`, and gives what the store has.
    /// Fails if it has promised as much already.
    pub fn promise(&self, term: u64) -> Result<Claim> {
        let _turn = self.turn()?;
        let standing = self.standing.get();
        ensure!(
            term > standing.promised,
            "the store has already promised term {}",
            standing.promised
        );
        self.stand(Standing {
            promised: term,
            ..standing
        })?;
        Ok(self.claim())
    }

    /// What tells the store's mirrors apart from the Lua thread; see `feed::Tail`.
    pub fn tail(&self) -> Result<Arc<feed::Tail>> {
        Ok(self.log()?.borrow().tail().clone())
    }

    /// Makes this mirror the primary, in `term`, which the other mirrors have promised.
    /// The records it has logged and not applied are kept, as they may have been confirmed.
    pub fn promoted(&self, term: u64) -> Result<()> {
        let _turn = self.turn()?;
        ensure!(self.is_mirror(), "the store is not a mirror");
        ensure!(term > self.standing.get().promised, "another mirror was promoted");
        self.complete()?;
        let confirmed = self.lsn.get();
        self.apply(u64::MAX)?;
        self.stand(Standing {
            mirror: false,
            promoted: true,
            term,
            promised: term,
            confirm: 0,
        })?;
        for table in self.declared() {
            self.serials(&table)?;
        }
        self.await_tail(confirmed)?;
        self.begin_reign()
    }

    /// Has the commits after `confirmed`, as a store that opens finds them, wait for
    /// mirrors again, if the store's commits do.
    pub(super) fn reopened(&self, confirmed: u64) -> Result<()> {
        let waits = self.options.confirm.count > 0 && confirmed < self.lsn.get();
        self.await_tail(confirmed)?;
        match waits && self.reigns_from().is_none() {
            true => self.begin_reign(),
            false => Ok(()),
        }
    }

    /// The first LSN of the reign, if it has a record; see the glossary.
    fn reigns_from(&self) -> Option<u64> {
        let reign = self.standing.get().term >> UNDOS;
        let terms = self.terms.borrow();
        terms
            .iter()
            .find(|(term, _)| term >> UNDOS == reign)
            .map(|(_, first)| *first)
    }

    /// Has the commits after `confirmed` wait for mirrors, if the store's commits do.
    fn await_tail(&self, confirmed: u64) -> Result<()> {
        let confirm = self.options.confirm;
        if confirm.count == 0 {
            return Ok(());
        }
        let last = self.lsn.get();
        let reigns = self.reigns_from().unwrap_or(last + 1);
        for lsn in confirmed + 1..=last {
            self.await_one(lsn, lsn.max(reigns))?;
        }
        Ok(())
    }

    /// Has the commit `lsn`, which is never undone, wait until enough mirrors have the log
    /// up to `needs`.
    fn await_one(&self, lsn: u64, needs: u64) -> Result<()> {
        let confirm = self.options.confirm;
        let log = self.log()?.borrow();
        log.tail().waits(lsn, needs, confirm.count, confirm.applied);
        self.unconfirmed.borrow_mut().push_back(Unconfirmed {
            lsn,
            undo: None,
            readers: Vec::new(),
            deadline: Instant::now(),
        });
        Ok(())
    }

    /// Logs a record without a change, the first of the store's reign.
    fn begin_reign(&self) -> Result<()> {
        let (lsn, at) = (self.lsn.get() + 1, super::now().max(self.time.get()));
        if self.options.confirm.count > 0 {
            self.await_one(lsn, lsn)?;
        }
        let record = Record {
            lsn,
            at,
            term: self.standing.get().term,
            confirmed: self.waits_from(false).map_or(lsn, |from| from - 1),
            tag: None,
            ops: Vec::new(),
        };
        let sync = self.sync == Durability::Commit;
        self.log()?.borrow_mut().append(&record, sync, &|| self.named())?;
        self.lsn.set(lsn);
        self.time.set(at);
        self.in_term(record.term, lsn);
        Ok(())
    }
}

/// Why a store does not take a mirror. A mirror goes on to another address after either.
pub const NOT_PRIMARY: &str = "the store is a mirror itself";
pub const DEPOSED: &str = "a mirror of the store was promoted, so it is no longer the primary";
/// Why a caller is not answered when commits that cannot be undone are in the way.
const UNCONFIRMED: &str = "the store holds commits that its mirrors have not confirmed yet";
/// Why a mirror does not follow a store.
pub const OLDER: &str = "the store is of an older term than one this mirror has promised";

/// Applies `op`, a row put or deleted on the primary, to `table`.
fn put_back(table: &Arc<Table>, op: Op) -> Result<()> {
    let (key, row) = table.changed_by(&op)?.expect("the change is of the table");
    match row {
        Some(row) => table.put(key.clone(), entry(&key, &row), Put::Replay).map(|_| ()),
        None => table.remove(&key).map(|_| ()),
    }
}

/// A base as a mirror writes it, in the directory `incoming` of its store's, where it can
/// be written while the store is read.
pub struct Incoming {
    disk: Arc<dyn Disk>,
    directory: PathBuf,
    data: Arc<dyn Handle>,
    written: u64,
    manifest: Vec<u8>,
}

impl Incoming {
    /// For the mirror in `directory` of `disk`, with the base's manifest.
    pub fn begin(disk: Arc<dyn Disk>, directory: &Path, manifest: Vec<u8>) -> Result<Incoming> {
        manifested(&manifest)?;
        let incoming = directory.join("incoming");
        disk.create_dir_all(&incoming)
            .with_context(|| format!("cannot make {}", incoming.display()))?;
        let data = disk.open(&incoming.join("data"))?;
        data.set_len(0)?;
        Ok(Incoming {
            disk,
            directory: directory.to_path_buf(),
            data,
            written: 0,
            manifest,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.data.write_at(bytes, self.written)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Finishes the base, which `adopt()` or the next open of the store then takes. Its
    /// data file gets a name that no data file of the store has.
    pub fn finish(self) -> Result<()> {
        self.data.sync(true)?;
        let names = self.disk.list(&self.directory)?;
        let numbers = names
            .iter()
            .filter_map(|name| name.strip_prefix("data.")?.parse::<u64>().ok());
        let name = format!("data.{}", numbers.max().map_or(0, |number| number + 1));
        let (payload, _) = log::framed(&self.manifest).context("the base's manifest is damaged")?;
        // The data file's name follows the magic, the LSN, the id and the time.
        let before = super::MAGIC.len() + 8 + 16 + 8;
        let mut reader = Reader::new(&payload[before..]);
        reader.text()?;
        let mut renamed = payload[..before].to_vec();
        codec::text(&mut renamed, &name);
        renamed.extend_from_slice(reader.rest());
        let incoming = self.directory.join("incoming");
        write(&*self.disk, &incoming.join("manifest"), &log::frame(&renamed))?;
        self.disk.sync_dir(&incoming)?;
        replace(&*self.disk, &incoming, "whole", name.as_bytes())
    }
}

/// Puts a whole base in place of the store in `directory`, if `incoming` holds one. Each
/// step can be done again, so a crash in it leaves it to the next open.
pub(super) fn swap(disk: &dyn Disk, directory: &Path) -> Result<()> {
    let incoming = directory.join("incoming");
    let whole = incoming.join("whole");
    if !disk.exists(&whole) {
        return Ok(());
    }
    let name = String::from_utf8(disk.read(&whole)?).context("the base's name is damaged")?;
    if disk.exists(&incoming.join("data")) {
        disk.rename(&incoming.join("data"), &directory.join(&name))?;
        disk.sync_dir(directory)?;
    }
    let log = directory.join("log");
    if disk.exists(&incoming.join("manifest")) {
        // NOTE: the log goes first, as its records belong to the manifest it replaces.
        if disk.list(&log).is_ok() {
            for (_, path) in log::segments(disk, &log)?.into_iter().rev() {
                disk.remove(&path)?;
            }
            disk.sync_dir(&log)?;
        }
        disk.rename(&incoming.join("manifest"), &directory.join("manifest"))?;
        disk.sync_dir(directory)?;
    }
    for old in disk.list(directory)? {
        if old.starts_with("data.") && old != name {
            disk.remove(&directory.join(old))?;
        }
    }
    disk.remove(&whole)?;
    disk.sync_dir(&incoming)?;
    Ok(())
}

/// The records of a log that a mirror has logged and not applied.
pub(super) type Unapplied = VecDeque<Record>;

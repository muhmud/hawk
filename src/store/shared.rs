//! A store that several Luas of the program have, each on a thread of its own.
//!
//! Glossary:
//!   several  whether the program has more than one Lua. The stores of one that has a single
//!            Lua take no turns and hand nothing over
//!   current  the tables' pages as of the last commit
//!   pull     to have the tables of this Lua hold the pages of `current`
//!   push     to have `current` hold those of this Lua's tables
//!   live     a table as `current` has it
//!   made     the number of a table's layout: its id, key and indexes. The tables by which
//!            Luas have one live table have the same, and only those can hold its pages
//!
//! A Lua that takes the turn pulls, and pushes before it passes it on, when its transaction is
//! committed or undone. A Lua that only reads pulls before it does, unless a stream is being
//! run. So each sees whole commits, and never a transaction that another runs.
//!
//! In a store that has tables divided into partitions, a Lua may take the turns of some
//! partitions alone; see `portions`.
//!
//! A table that only another Lua has declared is a bare one in this Lua, as those of a mirror
//! are; see `bare` in `mirror`. It is written to disk with the rest by whichever Lua does so.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use anyhow::{bail, Result};

use super::columns::{Before, LiveColumns};
use super::disk::{Disk, Real};
use super::locked::Locked;
use super::mirror::Wake;
use super::parts::Held;
use super::{log, published, shape, turn, undo, Core, Options, Queue, Store, Table, Undo};
use crate::schema::{Fill, Index, Schema};

/// See the glossary.
static SEVERAL: AtomicBool = AtomicBool::new(false);

/// Says that the program has several Luas. NOTE: it does before any of them opens a store.
pub fn several() {
    SEVERAL.store(true, Ordering::SeqCst);
}

/// Whether the program has several Luas.
pub fn are_several() -> bool {
    SEVERAL.load(Ordering::SeqCst)
}

/// What the Luas that have a store share of its tables, and what each of them waits for.
pub(super) struct Sharing {
    turn: Arc<turn::Turn>,
    /// The turns of the store's partitions, or none while no table is divided. A Lua that has
    /// the store's turn has these too.
    pub(super) portions: Locked<Arc<Vec<Arc<turn::Turn>>>>,
    /// Held for the part of a commit that gives it its place among the others: its LSN, its
    /// record in the log, and its pages in `current`.
    ///
    /// NOTE: it is taken after any turn, and before the lock of the log.
    pub(super) section: parking_lot::Mutex<()>,
    /// The number of `current`.
    number: AtomicU64,
    current: Locked<Arc<Current>>,
    /// NOTE: one is added or removed under the lock of `OPEN`.
    luas: Locked<Vec<Joined>>,
}

/// A Lua that has the store.
struct Joined {
    lua: u64,
    /// The commits for its listeners.
    queue: Arc<Locked<Queue>>,
    listens: bool,
    archives: bool,
    /// Whether it publishes the store's versions; see `readers::show()`.
    shows: bool,
    /// The readers and schedules that it runs, which no other may run too.
    runs: Vec<String>,
    /// Has the Lua take a `server::Event::Committed`.
    wake: Option<Wake>,
}

impl Sharing {
    /// The store, as errors name it.
    pub(super) fn called(&self) -> String {
        self.turn.store()
    }

    pub(super) fn new(store: String) -> Sharing {
        Sharing {
            turn: turn::Turn::new(store),
            portions: Locked::default(),
            section: Default::default(),
            number: AtomicU64::new(0),
            current: Locked::default(),
            luas: Locked::default(),
        }
    }
}

/// See the glossary.
#[derive(Clone, Default)]
pub(super) struct Current {
    number: u64,
    lsn: u64,
    tables: BTreeMap<String, Arc<Live>>,
    columns: BTreeMap<String, Arc<LiveColumns>>,
    /// How many times a mirror took a base in place of all it held.
    adopted: u64,
}

#[derive(Clone)]
struct Live {
    made: u64,
    id: u64,
    /// The table's schema without functions.
    schema: Arc<Schema>,
    /// Whether threads that only read can have the table; see `published`.
    plain: bool,
    /// None for a table that no Lua has declared.
    declaration: Option<Arc<Declaration>>,
    /// The counters of its serial fields.
    serials: Vec<(String, Arc<AtomicI64>)>,
    parts: Vec<Arc<Held>>,
}

/// How a Lua declared a table, which every other that declares it has to do too.
pub(super) struct Declaration {
    /// The name of the Lua, e.g. `api`.
    by: Arc<str>,
    shape: serde_json::Value,
    indexes: Vec<Index>,
    /// The `order` of a column table.
    order: Option<String>,
    /// What `Schema::functions()` gives, with the `up` and `down` of a version.
    functions: Vec<(String, Option<u128>)>,
}

impl Declaration {
    pub(super) fn of(schema: &Schema, order: Option<&str>, converters: &[(String, Option<u128>)]) -> Declaration {
        let mut functions = schema.functions();
        functions.extend_from_slice(converters);
        Declaration {
            by: turn::my_name(),
            shape: shape::of(schema),
            indexes: schema.indexes.clone(),
            order: order.map(str::to_string),
            functions,
        }
    }

    /// Fails if `other`, by which this Lua declares the table `name`, differs.
    ///
    /// NOTE: a function that has no fingerprint passes; see `schema::Callback`.
    pub(super) fn check(&self, name: &str, other: &Declaration) -> Result<()> {
        let differs = |what: &str| {
            Err(anyhow::anyhow!(
                "{name}: {what} differs between {} and {}, which both declare the table. Declare it in one file \
                 that each of them loads with require()",
                self.by,
                other.by
            ))
        };
        let shape = shape::compare(&self.shape, &other.shape);
        let parts = [
            shape.added,
            shape.filled,
            shape.loosened,
            shape.tightened,
            shape.refused,
        ];
        if let Some(change) = parts.iter().flatten().next() {
            return differs(&format!("the schema ({change} in {})", other.by));
        }
        if self.order != other.order {
            return differs("the order");
        }
        if self.indexes.len() != other.indexes.len() || !self.indexes.iter().all(|index| other.indexes.contains(index))
        {
            return differs("the indexes");
        }
        let lacks = |one: &Declaration, than: &Declaration| {
            let has = |what: &String| one.functions.iter().any(|(known, _)| known == what);
            than.functions
                .iter()
                .find(|(what, _)| !has(what))
                .map(|(what, _)| what.clone())
        };
        if let Some(what) = lacks(self, other).or_else(|| lacks(other, self)) {
            return differs(&what);
        }
        for (what, print) in &self.functions {
            let theirs = other.functions.iter().find(|(known, _)| known == what);
            if let (Some(print), Some((_, Some(theirs)))) = (print, theirs) {
                if print != theirs {
                    return differs(what);
                }
            }
        }
        Ok(())
    }
}

impl Live {
    fn of(table: &Table) -> Live {
        let plain = table
            .plain
            .get_or_init(|| published::plain(&table.schema).map(Arc::new));
        let schema = plain.clone().unwrap_or_else(|| {
            let bare = shape::schema(&shape::of(&table.schema)).expect("the shape of a schema gives one");
            Arc::new(Schema {
                indexes: table.schema.indexes.clone(),
                ..bare
            })
        });
        let serials = table
            .schema
            .fields
            .iter()
            .filter_map(|(name, kind)| match &kind.default {
                Some(Fill::Serial(next)) => Some((name.clone(), next.clone())),
                _ => None,
            });
        Live {
            made: table.made,
            id: table.id,
            schema,
            plain: plain.is_some(),
            declaration: table.declaration.clone(),
            serials: serials.collect(),
            parts: table.parts.iter().map(|part| Arc::new(part.held())).collect(),
        }
    }

    /// Whether `table` adds nothing to this.
    fn is(&self, table: &Table) -> bool {
        self.fits(table)
            && (self.declaration.is_some() || table.declaration.is_none())
            && table.parts.iter().zip(&self.parts).all(|(part, held)| part.is(held))
    }

    /// Whether `table` can hold its pages.
    fn fits(&self, table: &Table) -> bool {
        self.made == table.made
    }

    fn give(&self, table: &Table) {
        for (part, held) in table.parts.iter().zip(&self.parts) {
            part.give(held);
        }
    }

    /// `give()` where this differs from `was`, whose pages the table has, and but for the
    /// partitions `kept` if the table is divided.
    fn renew(&self, table: &Table, was: Option<&Live>, kept: &[usize]) {
        let was = was.filter(|was| was.made == self.made);
        for (at, (part, held)) in table.parts.iter().zip(&self.parts).enumerate() {
            let same = was.is_some_and(|was| Arc::ptr_eq(&was.parts[at], held));
            if !same && !(table.schema.partition.is_some() && kept.contains(&at)) {
                part.give(held);
            }
        }
    }

    /// The table of a Lua that has not declared it.
    fn bare(&self, name: &str) -> Arc<Table> {
        let table = Table::new(name, self.id, self.schema.clone(), None, self.made);
        let _ = table.plain.set(self.plain.then(|| self.schema.clone()));
        table.indexes.iter().for_each(|indexed| indexed.built.set(true));
        self.give(&table);
        Arc::new(table)
    }
}

thread_local! {
    /// The stores of this thread that other Luas may have too.
    static MINE: RefCell<Vec<Weak<Store>>> = const { RefCell::new(Vec::new()) };
    /// How many streams are being run, one within another.
    static RUNNING: Cell<usize> = const { Cell::new(0) };
    /// See `wakes()`.
    static WAKE: RefCell<Option<Wake>> = const { RefCell::new(None) };
}

fn mine() -> Vec<Arc<Store>> {
    MINE.with_borrow_mut(|stores| {
        stores.retain(|store| store.strong_count() > 0);
        stores.iter().filter_map(Weak::upgrade).collect()
    })
}

/// Runs `body`, which runs a stream, with what the stores of this thread hold as it begins.
pub fn reading<T>(body: impl FnOnce() -> T) -> T {
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            RUNNING.set(RUNNING.get() - 1);
        }
    }
    if !are_several() {
        return body();
    }
    mine().iter().for_each(|store| store.refresh());
    RUNNING.set(RUNNING.get() + 1);
    let _ends = Ends;
    body()
}

/// Takes the turns that a read of `table` needs, if a transaction runs; see `Store::reads()`.
pub fn reads(table: &Arc<Table>, only: Option<usize>) -> Result<()> {
    let has = |store: &&Arc<Store>| {
        store
            .tables
            .borrow()
            .get(&table.name)
            .is_some_and(|own| Arc::ptr_eq(own, table))
    };
    if !are_several() {
        return Ok(());
    }
    match mine().iter().filter(|store| store.in_portions()).find(has) {
        Some(store) => store.reads(table, only),
        None => Ok(()),
    }
}

/// `reads()` of a column table.
pub fn reads_columns(table: &Arc<super::columns::Appended>) -> Result<()> {
    if !are_several() {
        return Ok(());
    }
    let stores = mine();
    let mut stores = stores.iter().filter(|store| store.in_portions());
    let has = |store: &&Arc<Store>| {
        store
            .column_table(&table.name)
            .is_some_and(|own| Arc::ptr_eq(&own, table))
    };
    match stores.find(has) {
        Some(store) => store.turn().map(drop),
        None => Ok(()),
    }
}

/// Has `wake` called, on any thread, when another Lua has made a commit that this one has
/// something to do for; see `committed()`.
pub fn wakes(wake: Wake) {
    for store in mine() {
        store.joined(|joined| joined.wake = Some(wake.clone()));
    }
    WAKE.set(Some(wake));
}

/// Does what the commits of other Luas call for: gives them to the listeners of this one, and
/// the closed segments to the archiver. Gives the errors.
pub fn committed() -> Vec<anyhow::Error> {
    mine().iter().filter_map(|store| store.dispatch().err()).collect()
}

/// Whether this Lua has a listener or an archiver, for which commits of others may come.
pub fn listens() -> bool {
    let waits = |joined: &mut Joined| joined.listens || joined.archives;
    mine().iter().any(|store| store.joined(waits).unwrap_or(false))
}

/// The stores of this Lua that others may have too.
pub fn stores() -> Vec<Arc<Store>> {
    mine()
}

/// A store that a Lua of the program has open.
struct Open {
    place: Place,
    core: Weak<Core>,
}

#[derive(Clone, PartialEq)]
enum Place {
    Directory(PathBuf),
    /// A store in memory that has a name.
    Memory(String),
}

impl Place {
    fn name(&self) -> String {
        match self {
            Place::Directory(directory) => directory.display().to_string(),
            Place::Memory(name) => format!("{MEMORY}{name}"),
        }
    }
}

static OPEN: Mutex<Vec<Open>> = Mutex::new(Vec::new());

fn open() -> MutexGuard<'static, Vec<Open>> {
    OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What starts the name of a store in memory that Luas share, e.g. `memory:sessions`.
pub const MEMORY: &str = "memory:";

/// Whether `directory` names a store in memory.
pub fn is_memory(directory: &Path) -> bool {
    directory.to_str().is_some_and(|name| name.starts_with(MEMORY))
}

impl Options {
    /// Whether `other` opens a store the same way.
    fn same(&self, other: &Options) -> bool {
        let of = |options: &Options| {
            let log = options.log;
            let sync = matches!(options.sync, super::Durability::Commit);
            let segment = match log.segment {
                log::Segment::Bytes(bytes) => (Some(bytes), None),
                log::Segment::Period(period) => (None, Some(period)),
            };
            let flags = (options.logged, options.read_only, options.mirror);
            let confirm = options.confirm;
            let confirm = (confirm.count, confirm.applied, confirm.timeout);
            (sync, log.keep, segment, options.ahead, flags, confirm)
        };
        of(self) == of(other)
    }
}

impl Store {
    /// The store in `directory`, or the one in memory called by its name after `MEMORY`, or a
    /// new one in memory for `None`. One that another Lua has open is shared with it. `given`
    /// is whether the program gave `options`, which then have to be those it is open with.
    pub fn share(directory: Option<&Path>, options: Options, given: bool) -> Result<Arc<Store>> {
        Store::share_on(Arc::new(Real), directory, options, given)
    }

    /// `share()` on `disk`.
    pub(super) fn share_on(
        disk: Arc<dyn Disk>,
        directory: Option<&Path>,
        options: Options,
        given: bool,
    ) -> Result<Arc<Store>> {
        let named = directory.and_then(|directory| directory.to_str()?.strip_prefix(MEMORY));
        let Some(place) = directory.filter(|_| named.is_some() || are_several()) else {
            return Ok(Arc::new(Store::open_on(disk, directory, options)?));
        };
        let place = || match named {
            Some(name) => Place::Memory(name.to_string()),
            None => Place::Directory(place.canonicalize().unwrap_or_else(|_| place.to_path_buf())),
        };
        // NOTE: it is held until the store is open, so that two Luas do not open it at once.
        let mut open = open();
        let known = place();
        let known = open.iter().find(|open| open.place == known);
        if let Some(core) = known.and_then(|open| open.core.upgrade()) {
            if options.log.archive {
                bail!("another part of the program has the store open, so archive has to be given there, or that part has to come later");
            }
            if given && !core.options.same(&options) {
                bail!("another part of the program has the store open with other options");
            }
            if let Some(own) = mine().into_iter().find(|store| Arc::ptr_eq(&store.core, &core)) {
                return Ok(own);
            }
            let store = Arc::new(Store::of(core));
            store.join_luas();
            store.refresh();
            return Ok(store);
        }
        let options = Options {
            shared: true,
            ..options
        };
        let store = Arc::new(Store::open_on(disk, directory.filter(|_| named.is_none()), options)?);
        if named.is_some() {
            store.sharing.turn.call_it(&place().name());
        }
        store.join_luas();
        open.retain(|open| open.core.strong_count() > 0);
        open.push(Open {
            place: place(),
            core: Arc::downgrade(&store.core),
        });
        Ok(store)
    }

    fn join_luas(self: &Arc<Self>) {
        self.sharing.luas.borrow_mut().push(Joined {
            lua: self.lua,
            queue: self.queue.clone(),
            listens: false,
            archives: false,
            shows: false,
            runs: Vec::new(),
            wake: WAKE.with_borrow(Clone::clone),
        });
        MINE.with_borrow_mut(|stores| stores.push(Arc::downgrade(self)));
    }

    /// Ends what this Lua has of the store. `last` is called if no other has it, with the
    /// tables as of the last commit, and no Lua can open it again until that returns.
    pub(super) fn leave(&self, last: impl FnOnce()) {
        if !self.options.shared {
            return last();
        }
        let mut open = open();
        let mut luas = self.sharing.luas.borrow_mut();
        luas.retain(|joined| joined.lua != self.lua);
        let left = luas.len();
        drop(luas);
        if left == 0 {
            self.pull();
            last();
            open.retain(|open| !std::ptr::eq(open.core.as_ptr(), Arc::as_ptr(&self.core)));
        }
    }

    /// Runs `with` on what the others know of this Lua, if the store is shared.
    fn joined<T>(&self, with: impl FnOnce(&mut Joined) -> T) -> Option<T> {
        let mut luas = self.sharing.luas.borrow_mut();
        luas.iter_mut().find(|joined| joined.lua == self.lua).map(with)
    }

    /// Takes the turn to write the store, for which it waits, unless this Lua has it; see
    /// `turn`. What is read while it is held stays as it is until this Lua changes it.
    pub fn turn(&self) -> Result<Having<'_>> {
        if !self.options.shared {
            return Ok(Having(None));
        }
        if !self.holding.borrow().whole {
            self.take_all()?;
        }
        Ok(self.holds_on())
    }

    /// Counts one more `Having` of this Lua.
    pub(super) fn holds_on(&self) -> Having<'_> {
        self.turns.set(self.turns.get() + 1);
        Having(Some(self))
    }

    /// Takes the turns that this Lua lacks of the store and its partitions.
    fn take_all(&self) -> Result<()> {
        let kept = self.holding.borrow().portions.clone();
        loop {
            let portions = self.sharing.portions.borrow().clone();
            let lacks = portions.iter().enumerate().filter(|(at, _)| !kept.contains(at));
            let turns = std::iter::once(&self.sharing.turn).chain(lacks.map(|(_, turn)| turn));
            let had = self.take_turns(&turns.collect::<Vec<_>>())?;
            // Another Lua may have made them while this one waited for the store's turn.
            if Arc::ptr_eq(&portions, &self.sharing.portions.borrow()) {
                break;
            }
            self.pass_from(had);
        }
        self.holding.borrow_mut().whole = true;
        self.pull_but(&kept);
        Ok(())
    }

    /// Takes `turns`, all or none, and gives how many this Lua had.
    ///
    /// One that has none has read nothing yet, so if it would be in a deadlock by those it has
    /// just taken, it passes them on and begins again, with the turn that it has to wait for.
    pub(super) fn take_turns(&self, turns: &[&Arc<turn::Turn>]) -> Result<usize> {
        let had = self.holding.borrow().taken.len();
        let mut first = None;
        'again: loop {
            let rest = turns
                .iter()
                .filter(|turn| !first.is_some_and(|first| Arc::ptr_eq(first, turn)));
            for turn in first.iter().chain(rest) {
                let Err(error) = turn.take() else {
                    self.holding.borrow_mut().taken.push((*turn).clone());
                    continue;
                };
                let took = self.pass_from(had);
                if had == 0 && took && error.is::<turn::Deadlock>() {
                    first = Some(turn);
                    continue 'again;
                }
                return Err(error);
            }
            return Ok(had);
        }
    }

    /// Passes on the turns that this Lua took after its first `had`, and gives whether there
    /// were any.
    fn pass_from(&self, had: usize) -> bool {
        let taken = self.holding.borrow_mut().taken.split_off(had);
        taken.iter().for_each(|turn| turn.pass());
        !taken.is_empty()
    }

    /// Has the tables hold the last commit, before a read. Does nothing while this Lua has
    /// the turn or runs a stream.
    pub fn refresh(&self) {
        if self.options.shared && self.turns.get() == 0 && RUNNING.get() == 0 {
            self.pull();
        }
    }

    /// The LSN of the last commit that the tables hold.
    pub fn viewed(&self) -> u64 {
        match self.options.shared && self.turns.get() == 0 {
            true => self.view.borrow().lsn,
            false => self.lsn.get(),
        }
    }

    /// See the glossary.
    pub(super) fn pull(&self) {
        self.pull_but(&[]);
    }

    /// Pulls the partition `at` of each divided table.
    pub(super) fn pull_portion(&self, at: usize) {
        let current = self.sharing.current.borrow().clone();
        let tables = self.tables.borrow();
        for (name, table) in tables.iter().filter(|(_, table)| table.schema.partition.is_some()) {
            if let Some(live) = current.tables.get(name).filter(|live| live.fits(table)) {
                table.parts[at].give(&live.parts[at]);
            }
        }
    }

    /// Pulls, but for the partitions `kept`, which this Lua has the turns of and may have
    /// changed.
    fn pull_but(&self, kept: &[usize]) {
        if self.view.borrow().number == self.sharing.number.load(Ordering::Acquire) {
            return;
        }
        let current = self.sharing.current.borrow().clone();
        let view = self.view.borrow().clone();
        let mut changed = false;
        let mut tables = self.tables.borrow_mut();
        let mut bare = self.bare.borrow_mut();
        tables.retain(|name, table| {
            let kept = current.tables.contains_key(name);
            if !kept {
                changed = true;
                bare.remove(name);
                // A table of a mirror goes with the base it was in, and of another store only
                // as it is upgraded.
                match self.is_mirror() {
                    true => table.retired.set(true),
                    false => self.gone(table),
                }
            }
            kept
        });
        for (name, live) in &current.tables {
            if let Some(table) = tables.get(name) {
                if live.fits(table) {
                    let was = view.tables.get(name);
                    if !was.is_some_and(|was| Arc::ptr_eq(was, live)) {
                        live.renew(table, was.map(|was| &**was), kept);
                    }
                    continue;
                }
                table.retired.set(true);
            }
            changed = true;
            tables.insert(name.clone(), live.bare(name));
            bare.insert(name.clone());
        }
        drop((tables, bare));
        if changed {
            // Another Lua may have declared a version that this one has not.
            self.whole.borrow_mut().clear();
        }
        let again = view.adopted != current.adopted;
        for table in self.column_tables() {
            match current.columns.get(&table.name) {
                _ if self.is_mirror() => {
                    if let Err(error) = self.reload(&table, again) {
                        eprintln!("hawk: warning: {}: the table is not up to date: {error:#}", table.name);
                    }
                }
                Some(live) => table.hold(live),
                None => {}
            }
        }
        self.view.set(current);
    }

    /// Takes `table`, which another Lua has upgraded, from its family.
    fn gone(&self, table: &Table) {
        table.upgraded.set(true);
        if let Some((family, version)) = self.families.borrow_mut().remove(&table.name) {
            if let Some(versions) = self.versions.borrow_mut().get_mut(&family) {
                versions.remove(&version);
            }
        }
    }

    /// See the glossary. Gives whether there was anything to push.
    fn push(&self) -> bool {
        let was = self.view.borrow().clone();
        let mut changed = was.lsn != self.lsn.get();
        let mut tables = BTreeMap::new();
        for (name, table) in self.tables.borrow().iter() {
            let before = was.tables.get(name);
            if let Some(same) = before.filter(|before| before.is(table)) {
                tables.insert(name.clone(), same.clone());
                continue;
            }
            changed = true;
            let mut live = Live::of(table);
            if let Some(before) = before.filter(|before| before.made == live.made && before.declaration.is_some()) {
                live.declaration = before.declaration.clone();
                live.serials = before.serials.clone();
            }
            tables.insert(name.clone(), Arc::new(live));
        }
        changed |= tables.len() != was.tables.len();
        let mut columns = was.columns.clone();
        for table in self.column_tables() {
            if !columns.get(&table.name).is_some_and(|live| table.is(live)) {
                changed = true;
                columns.insert(table.name.clone(), Arc::new(table.live()));
            }
        }
        for (name, before) in self.foreign.borrow_mut().drain(..) {
            if let Some(live) = columns.get(&name) {
                changed = true;
                let live = Arc::new(live.restored(before));
                columns.insert(name, live);
            }
        }
        let adopted = self.adopted.get();
        if !changed && adopted == was.adopted {
            return false;
        }
        let number = self.sharing.number.load(Ordering::Relaxed) + 1;
        let current = Arc::new(Current {
            number,
            lsn: self.lsn.get(),
            tables,
            columns,
            adopted,
        });
        self.view.set(current.clone());
        self.sharing.current.set(current);
        self.sharing.number.store(number, Ordering::Release);
        true
    }

    /// Puts `portions`, pages of a commit with the LSN `lsn`, in `current`, beside what it has
    /// of the other partitions.
    ///
    /// NOTE: the caller has the turns of those partitions, and the commits' section.
    pub(super) fn push_portions(&self, lsn: u64, portions: Vec<Portion>) {
        let was = self.sharing.current.borrow().clone();
        let mut next = Current {
            number: was.number + 1,
            lsn,
            ..Current::clone(&was)
        };
        for portion in portions {
            let live = next.tables.get_mut(&portion.table.name);
            let live = live.expect("a table is in `current` from when it is declared");
            let mut changed = Live::clone(live);
            changed.parts[portion.at] = portion.held;
            *live = Arc::new(changed);
        }
        let next = Arc::new(next);
        // Otherwise the tables lack a commit of another Lua, which the next pull gives them.
        if self.view.borrow().number == was.number {
            self.view.set(next.clone());
        }
        let number = next.number;
        self.sharing.current.set(next);
        self.sharing.number.store(number, Ordering::Release);
    }

    /// What another Lua has of the table `name` that this one is about to declare by
    /// `declaration`: its schema gets the counters of that Lua's serial fields. Fails if that
    /// Lua declared it otherwise, and gives none if no other did.
    pub(super) fn shares(&self, name: &str, declaration: &Declaration, schema: &mut Arc<Schema>) -> Result<bool> {
        let view = self.view.borrow();
        let Some(live) = view.tables.get(name) else {
            return Ok(false);
        };
        let Some(other) = &live.declaration else {
            return Ok(false);
        };
        other.check(name, declaration)?;
        if !live.serials.is_empty() {
            let mut counted = Schema::clone(schema);
            for (field, kind) in &mut counted.fields {
                if let Some(Fill::Serial(next)) = &mut kind.default {
                    if let Some((_, shared)) = live.serials.iter().find(|(name, _)| name == field) {
                        *next = shared.clone();
                    }
                }
            }
            *schema = Arc::new(counted);
        }
        Ok(true)
    }

    /// The column table `name` as the other Luas have it, if one does.
    pub(super) fn live_columns(&self, name: &str) -> Option<Arc<LiveColumns>> {
        self.view.borrow().columns.get(name).cloned()
    }

    /// Whether another Lua has a column table that this one does not.
    pub(super) fn lacks_columns(&self) -> bool {
        let columns = self.columns.borrow();
        self.view
            .borrow()
            .columns
            .keys()
            .any(|name| !columns.contains_key(name))
    }

    /// Undoes the changes of a commit that any Lua may have made, in the tables of this one.
    pub(super) fn undo_any(&self, undone: Vec<Undo>) {
        if !self.options.shared {
            return undo(undone);
        }
        for undone in undone.into_iter().rev() {
            let undone = match undone {
                Undo::Row(table, key, entry) => {
                    let own = self.tables.borrow().get(&table.name).cloned();
                    Undo::Row(own.unwrap_or(table), key, entry)
                }
                Undo::Columns(table, before) => match self.column_table(&table.name) {
                    Some(own) => Undo::Columns(own, before),
                    None => {
                        self.foreign.borrow_mut().push((table.name.clone(), before));
                        continue;
                    }
                },
                prepared => prepared,
            };
            undo(vec![undone]);
        }
    }

    /// Has the commits of every Lua queued for this one, whose listeners `dispatch()` gives
    /// them to.
    pub(super) fn listen(&self) {
        self.joined(|joined| joined.listens = true);
    }

    /// Says that this Lua has the store's archiver.
    pub(super) fn archives(&self) {
        self.joined(|joined| joined.archives = true);
    }

    /// Says that this Lua publishes the store.
    pub fn shows(&self) {
        self.joined(|joined| joined.shows = true);
    }

    /// Whether `other` is the same store, as another Lua may have it.
    pub fn is(&self, other: &Store) -> bool {
        Arc::ptr_eq(&self.core, &other.core)
    }

    /// Notes that this Lua runs the reader or the schedule `name`. Fails if another does.
    pub(super) fn run_alone(&self, name: &str) -> Result<()> {
        let luas = self.sharing.luas.borrow();
        let runs = |joined: &Joined| joined.lua != self.lua && joined.runs.iter().any(|known| known == name);
        if luas.iter().any(runs) {
            bail!("another part of the program has {name:?} already");
        }
        drop(luas);
        self.joined(|joined| joined.runs.push(name.to_string()));
        Ok(())
    }

    /// The readers and schedules that the Luas run.
    pub(super) fn runs(&self) -> Vec<String> {
        let luas = self.sharing.luas.borrow();
        luas.iter().flat_map(|joined| joined.runs.clone()).collect()
    }

    /// Whether the commits made in this turn are to be told to another Lua.
    pub(super) fn others_listen(&self) -> bool {
        let others = |joined: &Joined| joined.lua != self.lua && joined.listens;
        self.options.shared && self.sharing.luas.borrow().iter().any(others)
    }

    /// Whether this Lua is given commits though it has no listener yet, as `follow()` is
    /// catching up.
    pub(super) fn awaits(&self) -> bool {
        self.options.shared && self.joined(|joined| joined.listens).unwrap_or(false)
    }

    /// Gives the commits made in this turn to the others, and wakes those with something to
    /// do for them.
    pub(super) fn tell_others(&self) {
        let told = std::mem::take(&mut *self.told.borrow_mut());
        let log = self.files.as_ref().and_then(|files| files.log.as_ref());
        let archivable = || log.is_some_and(|log| !log.borrow().unarchived().is_empty());
        let mut wakes = Vec::new();
        for joined in self
            .sharing
            .luas
            .borrow()
            .iter()
            .filter(|joined| joined.lua != self.lua)
        {
            if joined.listens {
                let told = told.iter().map(|tx| (tx.clone(), None));
                joined.queue.borrow_mut().extend(told);
            }
            // A Lua that defers its syncs publishes every store itself; see `readers`.
            if joined.shows && !log::deferring()
                || joined.listens && !told.is_empty()
                || joined.archives && archivable()
            {
                wakes.extend(joined.wake.clone());
            }
        }
        wakes.iter().for_each(|wake| wake());
    }

    /// Keeps, of the commits queued for every Lua, those before LSN `from`.
    pub(super) fn cut_queues(&self, from: u64) {
        self.queue.borrow_mut().retain(|(tx, _)| tx.lsn < from);
        for joined in self
            .sharing
            .luas
            .borrow()
            .iter()
            .filter(|joined| joined.lua != self.lua)
        {
            joined.queue.borrow_mut().retain(|(tx, _)| tx.lsn < from);
        }
    }
}

/// The pages of the partition `at` of a table.
pub(super) struct Portion {
    pub table: Arc<Table>,
    pub at: usize,
    pub held: Arc<Held>,
}

/// The turns that a Lua has.
#[derive(Default)]
pub(super) struct Holding {
    /// Whether it has the store's turn, and so every other.
    pub whole: bool,
    /// The partitions whose turns it took by themselves.
    pub portions: Vec<usize>,
    pub taken: Vec<Arc<turn::Turn>>,
}

/// The turns of a Lua, which it passes on once the first of these that it got is dropped.
pub struct Having<'s>(Option<&'s Store>);

impl Drop for Having<'_> {
    fn drop(&mut self) {
        let Some(store) = self.0 else {
            return;
        };
        let turns = store.turns.get() - 1;
        if turns == 0 {
            // It is left by a panic within the transaction.
            if let Some(left) = store.transaction.borrow_mut().take() {
                undo(left.undo);
            }
            // Commits made with the turns of partitions alone are pushed as they are made.
            if store.holding.borrow().whole && store.push() {
                store.tell_others();
            }
        }
        store.turns.set(turns);
        if turns == 0 {
            let holding = std::mem::take(&mut *store.holding.borrow_mut());
            holding.taken.iter().for_each(|turn| turn.pass());
            store.catch_up();
        }
    }
}

/// The changes undone in column tables that this Lua has not declared, by their names.
pub(super) type Foreign = Vec<(String, Before)>;

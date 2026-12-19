//! The columns of blocks held in memory, for all snapshots of a run together, and the
//! clean pages of stores, within the budget that `--memory` sets.
//!
//! Glossary:
//!   budget     the bytes that columns and pages held here may take; see `set_budget()`
//!   entry      one column of one block, or one page of a store, and when it was last
//!              used
//!   page       rows of a store's table as they are in its data file. An evicted page
//!              is read from the file again, so only clean pages are held here; see
//!              `crate::store`
//!   evict      to let go of the least recently used entry, after writing its block's
//!              file if the block has none yet, and no source
//!
//! A column that is fetched from a file comes back here, so the columns that replays
//! use stay in memory, whichever snapshot and block they are of.
//!
//! NOTE: an evicted column stays in memory while a `Columns` view still holds it, so
//! memory can pass the budget by the columns of the blocks being replayed.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};

use anyhow::Result;

use super::{bytes, spill, Column, Stored};

type Key = (u64, usize);

/// The columns held in memory, and where blocks are written when they are let go.
pub struct Cache {
    budget: AtomicUsize,
    directory: Mutex<Option<PathBuf>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    resident: usize,
    /// The count of uses, which orders entries by when they were last used.
    tick: u64,
    entries: HashMap<Key, Entry, foldhash::fast::FixedState>,
    /// The entries by when they were last used, least recent first.
    order: BTreeMap<u64, Key>,
    /// The blocks with an entry, to write a block's file when its first column goes.
    blocks: HashMap<u64, Weak<Stored>, foldhash::fast::FixedState>,
}

struct Entry {
    held: Held,
    bytes: usize,
    used: u64,
}

enum Held {
    Column(Arc<Column>),
    Page(Arc<dyn Any + Send + Sync>),
}

/// The position in an entry's key that marks a page, as a page has no columns.
const PAGE: usize = usize::MAX;

/// The cache of the run, which `--memory` and `--temp-dir` set up.
static GLOBAL: LazyLock<Cache> = LazyLock::new(|| Cache::new(usize::MAX));

/// The number of the next block.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// The cache of the run.
pub(super) fn global() -> &'static Cache {
    &GLOBAL
}

/// Sets the budget of the run's cache.
pub fn set_budget(bytes: usize) {
    GLOBAL.set_budget(bytes);
}

/// Sets the directory that the run's cache writes blocks under, which is `--temp-dir`.
pub fn set_directory(directory: PathBuf) {
    GLOBAL.set_directory(directory);
}

/// The directory that the run writes temporary files under: `--temp-dir`, or the
/// system's.
pub(crate) fn directory() -> PathBuf {
    lock(&GLOBAL.directory).clone().unwrap_or_else(std::env::temp_dir)
}

/// The bytes the run's cache holds, and its budget.
pub fn held() -> (usize, usize) {
    (lock(&GLOBAL.state).resident, GLOBAL.budget.load(Ordering::Relaxed))
}

/// A number for a new block or page, which no other block or page of the run has.
pub(crate) fn number() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The page numbered `id`, if it is held, which counts as a use.
pub(crate) fn page(id: u64) -> Option<Arc<dyn Any + Send + Sync>> {
    match GLOBAL.used(id, PAGE)? {
        Held::Page(page) => Some(page),
        Held::Column(_) => None,
    }
}

/// Holds `page`, a clean page of `bytes`, and evicts until what is held fits the budget.
pub(crate) fn hold_page(id: u64, page: Arc<dyn Any + Send + Sync>, bytes: usize) -> Result<()> {
    let mut state = lock(&GLOBAL.state);
    GLOBAL.held(&mut state, (id, PAGE), Held::Page(page), bytes);
    GLOBAL.evict(&mut state)
}

/// Lets go of the page numbered `id`, which nothing reads any more.
pub(crate) fn forget_page(id: u64) {
    let mut state = lock(&GLOBAL.state);
    if let Some(entry) = state.entries.remove(&(id, PAGE)) {
        state.order.remove(&entry.used);
        state.resident -= entry.bytes;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Cache {
    pub(super) fn new(budget: usize) -> Cache {
        Cache {
            budget: AtomicUsize::new(budget),
            directory: Mutex::new(None),
            state: Mutex::default(),
        }
    }

    pub(super) fn set_budget(&self, bytes: usize) {
        self.budget.store(bytes, Ordering::Relaxed);
    }

    pub(super) fn set_directory(&self, directory: PathBuf) {
        *lock(&self.directory) = Some(directory);
    }

    /// The column at `position` of block `block`, if it is held, which counts as a use.
    pub(super) fn get(&self, block: u64, position: usize) -> Option<Arc<Column>> {
        match self.used(block, position)? {
            Held::Column(column) => Some(column),
            Held::Page(_) => None,
        }
    }

    /// The entry at `block` and `position`, if it is held, which counts as a use.
    fn used(&self, block: u64, position: usize) -> Option<Held> {
        let mut state = lock(&self.state);
        state.tick += 1;
        let tick = state.tick;
        let entry = state.entries.get_mut(&(block, position))?;
        let used = std::mem::replace(&mut entry.used, tick);
        let held = match &entry.held {
            Held::Column(column) => Held::Column(column.clone()),
            Held::Page(page) => Held::Page(page.clone()),
        };
        state.order.remove(&used);
        state.order.insert(tick, (block, position));
        Some(held)
    }

    /// Adds an entry, as the most recently used, in place of any at `key`.
    fn held(&self, state: &mut State, key: Key, held: Held, bytes: usize) {
        state.tick += 1;
        let entry = Entry {
            held,
            bytes,
            used: state.tick,
        };
        state.resident += entry.bytes;
        state.order.insert(entry.used, key);
        if let Some(old) = state.entries.insert(key, entry) {
            state.order.remove(&old.used);
            state.resident -= old.bytes;
        }
    }

    /// Holds `columns` of `block`, and then evicts until the columns held fit the
    /// budget.
    ///
    /// NOTE: a block that has no source and whose file is not written must have every column
    /// held, as evicting one of them writes the file from them. A new block gives all its
    /// columns at once.
    pub(super) fn insert(&self, block: &Arc<Stored>, columns: Vec<(usize, Arc<Column>)>) -> Result<()> {
        let mut state = lock(&self.state);
        state.blocks.insert(block.id, Arc::downgrade(block));
        for (position, column) in columns {
            let size = bytes(&column);
            self.held(&mut state, (block.id, position), Held::Column(column), size);
        }
        self.evict(&mut state)
    }

    /// Lets go of the columns of a block that is dropped, which has `width` columns.
    pub(super) fn forget(&self, block: u64, width: usize) {
        let mut state = lock(&self.state);
        for position in 0..width {
            if let Some(entry) = state.entries.remove(&(block, position)) {
                state.order.remove(&entry.used);
                state.resident -= entry.bytes;
            }
        }
        state.blocks.remove(&block);
    }

    fn evict(&self, state: &mut State) -> Result<()> {
        let budget = self.budget.load(Ordering::Relaxed);
        let over = state.resident > budget;
        while state.resident > budget {
            let Some((_, &key)) = state.order.first_key_value() else {
                break;
            };
            let (id, _) = key;
            if let Some(block) = state.blocks.get(&id).and_then(Weak::upgrade) {
                if block.path.get().is_none() && block.source.get().is_none() {
                    let columns: Vec<Arc<Column>> = (0..block.kept.len())
                        .map(|position| {
                            state
                                .entries
                                .get(&(id, position))
                                .and_then(|entry| match &entry.held {
                                    Held::Column(column) => Some(column.clone()),
                                    Held::Page(_) => None,
                                })
                                .expect("a block without a file has every column held")
                        })
                        .collect();
                    let directory = lock(&self.directory).clone().unwrap_or_else(std::env::temp_dir);
                    let _ = block.path.set(spill::write(&directory, &columns, block.rows)?);
                }
            }
            let entry = state.entries.remove(&key).expect("every key in order has an entry");
            state.order.remove(&entry.used);
            state.resident -= entry.bytes;
        }
        if over {
            give_back();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn holds(&self, block: u64, position: usize) -> bool {
        lock(&self.state).entries.contains_key(&(block, position))
    }
}

/// Gives memory that was freed back to the system, as the budget is reached. glibc
/// keeps what a thread frees in that thread's arena, so a snapshot built on threads
/// holds about its chunks in flight on each thread, past the budget, without this.
fn give_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: `malloc_trim()` only returns free memory of the heap to the system.
        unsafe {
            malloc_trim(0);
        }
    }
}

//! The columns of blocks held in memory, for all snapshots of a run together, within
//! the budget that `--memory` sets.
//!
//! Glossary:
//!   budget     the bytes that columns held here may take; see `set_budget()`
//!   entry      one column of one block, and when it was last used
//!   evict      to let go of the least recently used entry, after writing its block's
//!              file if the block has none yet
//!
//! A column that is fetched from a file comes back here, so the columns that replays
//! use stay in memory, whichever snapshot and block they are of.
//!
//! NOTE: an evicted column stays in memory while a `Columns` view still holds it, so
//! memory can pass the budget by the columns of the blocks being replayed.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak};

use anyhow::Result;

use super::{bytes, spill, Column, Stored};

type Key = (u64, usize);

#[derive(Default)]
struct Cache {
    budget: Option<usize>,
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
    column: Rc<Column>,
    bytes: usize,
    used: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
    /// The number of the next block.
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

/// Sets the budget for the rest of the run.
pub fn set_budget(bytes: usize) {
    CACHE.with_borrow_mut(|cache| cache.budget = Some(bytes));
}

/// A number for a new block, which no other block of the run has.
pub(super) fn number() -> u64 {
    let number = NEXT.get();
    NEXT.set(number + 1);
    number
}

/// The column at `position` of block `block`, if it is held, which counts as a use.
pub(super) fn get(block: u64, position: usize) -> Option<Rc<Column>> {
    CACHE.with_borrow_mut(|cache| {
        cache.tick += 1;
        let tick = cache.tick;
        let entry = cache.entries.get_mut(&(block, position))?;
        cache.order.remove(&entry.used);
        entry.used = tick;
        cache.order.insert(tick, (block, position));
        Some(entry.column.clone())
    })
}

/// Holds `columns` of `block`, and then evicts until the columns held fit the budget.
///
/// NOTE: a block whose file is not written must have every column held, as evicting
/// one of them writes the file from them. A new block gives all its columns at once.
pub(super) fn insert(block: &Rc<Stored>, columns: Vec<(usize, Rc<Column>)>) -> Result<()> {
    CACHE.with_borrow_mut(|cache| {
        cache.blocks.insert(block.id, Rc::downgrade(block));
        for (position, column) in columns {
            cache.tick += 1;
            let entry = Entry {
                bytes: bytes(&column),
                column,
                used: cache.tick,
            };
            cache.resident += entry.bytes;
            cache.order.insert(entry.used, (block.id, position));
            if let Some(old) = cache.entries.insert((block.id, position), entry) {
                cache.order.remove(&old.used);
                cache.resident -= old.bytes;
            }
        }
        cache.evict()
    })
}

/// Lets go of the columns of a block that is dropped, which has `width` columns.
pub(super) fn forget(block: u64, width: usize) {
    // A block is dropped by its snapshot, never while the cache is in use.
    let _ = CACHE.try_with(|cache| {
        let Ok(mut cache) = cache.try_borrow_mut() else {
            return;
        };
        for position in 0..width {
            if let Some(entry) = cache.entries.remove(&(block, position)) {
                cache.order.remove(&entry.used);
                cache.resident -= entry.bytes;
            }
        }
        cache.blocks.remove(&block);
    });
}

impl Cache {
    fn evict(&mut self) -> Result<()> {
        let budget = self.budget.unwrap_or(usize::MAX);
        while self.resident > budget {
            let Some((_, &key)) = self.order.first_key_value() else {
                break;
            };
            let (id, _) = key;
            if let Some(block) = self.blocks.get(&id).and_then(Weak::upgrade) {
                if block.path.borrow().is_none() {
                    let columns: Vec<Rc<Column>> = (0..block.kept.len())
                        .map(|position| {
                            self.entries
                                .get(&(id, position))
                                .map(|entry| entry.column.clone())
                                .expect("a block without a file has every column held")
                        })
                        .collect();
                    let path = spill::write(&columns, block.rows)?;
                    *block.path.borrow_mut() = Some(path);
                }
            }
            let entry = self.entries.remove(&key).expect("every key in order has an entry");
            self.order.remove(&entry.used);
            self.resident -= entry.bytes;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn held(block: u64, position: usize) -> bool {
    CACHE.with_borrow(|cache| cache.entries.contains_key(&(block, position)))
}

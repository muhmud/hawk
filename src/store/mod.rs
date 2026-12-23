//! Stores: a directory of tables, each holding rows by key in pages, with one
//! write-ahead log for them all, so a commit that changes several tables is replayed
//! whole or not at all.
//!
//! Glossary:
//!   store       the directory: `manifest`, the data file it names, the `log`
//!               directory of segments and `lock`. It has an id, made with it, which
//!               the manifest and each segment's header hold
//!   table       rows of one schema, ordered by the schema's key
//!   page        rows of a table with neighbouring keys, at most `PAGE_BYTES` written
//!   entry       a row in a page as the data file holds it: its key's length as a
//!               varint, the key, the count of fields as a varint, then each field
//!               as `codec::put()` writes it
//!   slot        a page's place in its table: in the data file, or dirty in memory
//!   dirty       changed since it was written. A dirty page is held by its slot until a
//!               checkpoint writes it; a clean one is held by the run's cache, which
//!               may let it go, as it can be read again; see `crate::blocks::cache`
//!   version     the index of a table as a read began, which writes do not change. A
//!               write copies whatever a version still holds of what it changes; see
//!               `index`
//!   checkpoint  writing the dirty pages at the end of the data file, then a new
//!               manifest that names every page, swapped in by a rename, and then
//!               removing the log's segments that `log::Settings` no longer keeps. It is
//!               done beside the program; see `checkpoint`
//!   pending     changes in the log to a table the program has not declared yet
//!   catalog     each table's id, the fields its rows are logged with and its key
//!               fields, e.g. `orders = { id = 3, fields = [id, total], key = [id] }`.
//!               The manifest holds it, and the log's `Table` ops change it
//!   partition   a share of a table's rows, which a hash of one field chooses; see `parts`
//!   family      the versions of a table's schema that `Store::version()` declares,
//!               each a table of its own: `orders` is version 1, `orders@2` version 2.
//!               A read of one gives the others' rows too, converted by the `up` and
//!               `down` of each version between, and a key is in one version at most.
//!               Versions whose key fields are the same, with the same kinds, hold a
//!               row by the same key bytes, so a delete by key reaches each of them.
//!               A unique index that versions share, the same index on fields of the
//!               same kinds, holds its values once across them. The catalog's names
//!               record which versions the store holds, e.g. `orders@2` and `orders@3`
//!               once `Store::upgrade()` has moved version 1's rows into version 2.
//!               A table is used only once the program declares every version held
//!
//! Opening rolls forward only: the manifest, then the log records after its LSN. Only
//! committed changes are logged, so nothing is undone. A transaction's changes are
//! undone in memory if it fails.
//!
//! A commit logs the net effect of its changes: one change for each key it touched,
//! from the row it found to the row it left. Replaying them in any order gives the
//! rows the commit left. A unique index may refuse a step on the way, e.g. two rows
//! that swap an indexed value, so replay checks no unique index; see `Put::Replay`.
//!
//! NOTE: everything here runs on the program's thread, but for what `checkpoint` writes. A
//! `Table` is not shared with other threads, which read what `published` gives them.

pub mod archive;
pub mod base;
mod checkpoint;
pub mod codec;
pub mod columns;
#[cfg(test)]
mod crash;
pub mod disk;
#[cfg(test)]
mod failover;
pub mod feed;
mod index;
mod locked;
pub mod log;
pub mod mirror;
mod parts;
pub mod plan;
mod portions;
pub mod prepared;
pub mod published;
pub mod remote;
pub mod schedule;
pub mod shape;
pub mod shared;
#[cfg(test)]
mod threads;
pub mod turn;

use std::any::Any;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{anyhow, bail, Context, Result};

use self::codec::Reader;
use self::disk::{Disk, Handle, Real};
use self::index::{Index, Key};
use self::locked::{Locked, Word};
use self::log::{Before, Log, Op, Record};
use self::shared::{Declaration, Sharing};
use crate::bits::Bits;
use crate::blocks::cache;
use crate::record::Layout;
use crate::schema::{Fill, Kind, Problem, Schema};
use crate::stage::Slice;
use crate::value::Value;

/// A row of a table, with the fields of its schema in their order.
pub type Row = Arc<[Value<'static>]>;

/// The most bytes of entries a page holds before it is split.
const PAGE_BYTES: usize = 32 << 10;

/// The dirty pages past which they are written, which bounds the memory they take: an eighth of
/// `--memory`, from 64 MB to 1 GB, or half of it if that is less. They are measured every 1024
/// commits, and every 1024 changes of a transaction of a store in memory.
///
/// A change to one row makes a page of `PAGE_BYTES` dirty, so with a low limit, changes to
/// random rows write a page each.
fn dirty_limit() -> usize {
    dirty_limit_of(cache::held().1)
}

fn dirty_limit_of(memory: usize) -> usize {
    (memory / 8).clamp(64 << 20, 1 << 30).min(memory / 2)
}

/// What a manifest starts with: `HAWKST` and the version of the store's files.
const MAGIC: &[u8; 8] = b"HAWKST08";

/// How far behind the last commit's time the clock may be before a commit warns; see
/// `Store::commit()`.
const BEHIND: i64 = 60_000_000;

/// How a store is opened.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub sync: Durability,
    pub log: log::Settings,
    /// How many microseconds the last commit's time may be ahead of the clock as the
    /// store opens, or `None` for any. Commits take that time until the clock catches
    /// up; see `Store::commit()`.
    pub ahead: Option<i64>,
    /// Whether a store in memory keeps a log, which it holds in memory; see
    /// `disk::Memory`. A store on disk always does.
    pub logged: bool,
    /// Whether the store is opened only to be read, as while another process writes
    /// it; see `Store::open_on()`.
    pub read_only: bool,
    /// Whether the store is opened as a mirror; see `mirror`.
    pub mirror: bool,
    pub confirm: mirror::Confirm,
    /// Whether several Luas may have the store; see `shared`.
    pub shared: bool,
}

impl Options {
    pub fn new(sync: Durability) -> Options {
        Options {
            sync,
            log: log::Settings::default(),
            ahead: Some(3_600_000_000),
            logged: true,
            read_only: false,
            mirror: false,
            confirm: mirror::Confirm::default(),
            shared: false,
        }
    }
}

/// A place in the log: an LSN, or a time; see `time` in `log`.
#[derive(Clone, Copy, Debug)]
pub enum Position {
    Lsn(u64),
    Time(i64),
}

/// Whether the table `name` is one that hawk keeps for itself, which readers of the log and
/// peers are not shown.
pub fn hidden(name: &str) -> bool {
    name.starts_with(':')
}

/// Ends the process at once, with no destructors run, when the variable `HAWK_CRASH`
/// names `point`, for tests of what a crash there leaves. E.g. `HAWK_CRASH=applied:3`
/// ends it the third time the point `applied` is passed, with the status 70.
pub fn crash_point(point: &str) {
    static PASSED: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());
    let Ok(wanted) = std::env::var("HAWK_CRASH") else {
        return;
    };
    let (name, count) = wanted.split_once(':').unwrap_or((&wanted, "1"));
    if name != point {
        return;
    }
    let mut passed = PASSED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = passed.iter().position(|(name, _)| name == point).unwrap_or_else(|| {
        passed.push((point.to_string(), 0));
        passed.len() - 1
    });
    passed[index].1 += 1;
    if count.parse() == Ok(passed[index].1) {
        std::process::exit(70);
    }
}

/// The time now; see `time` in `log`.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_microsecond()
}

/// A random id, e.g. for a new store, which nothing else is likely to have.
pub fn new_id() -> u128 {
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_i64(now());
        hasher.write_u32(std::process::id());
        hasher.finish()
    };
    u128::from(half()) | (u128::from(half()) << 64)
}

/// The entries of a page in one buffer, and the place of each in key order.
///
/// A change adds the new entry at the end of `data` and moves `slots`, leaving a gap
/// where an entry was replaced or removed; see `closed()`. The data file is written
/// the entries in key order, with no gaps.
#[derive(Clone, Debug, Default)]
pub struct Page {
    data: Vec<u8>,
    /// The start and length in `data` of each entry, in key order.
    slots: Vec<(u32, u32)>,
    /// The bytes of `data` that no slot holds.
    gaps: usize,
}

impl Page {
    /// The page that the data file holds as `payload`, in either of two forms:
    /// - a 0 byte, the count of entries as a varint, the end of each entry as 4 bytes
    ///   little-endian, counted from the end of those ends, then the entries in key
    ///   order, which `encoded()` writes;
    /// - the count of entries as a varint, then the entries in key order.
    ///
    /// NOTE: a page is never empty, so the second form never starts with a 0 byte.
    fn parsed(payload: Vec<u8>) -> Result<Page> {
        let mut reader = Reader::new(&payload);
        let ended = payload.first() == Some(&0);
        if ended {
            reader.byte()?;
        }
        let count = reader.count()?;
        let mut slots = Vec::with_capacity(count);
        if ended {
            let ends = reader.take(count * 4)?;
            let base = (payload.len() - reader.rest().len()) as u32;
            let mut start = base;
            for end in ends.as_chunks::<4>().0 {
                let end = base + u32::from_le_bytes(*end);
                if end < start || end as usize > payload.len() {
                    bail!("an entry ends outside its page");
                }
                // `entry_key()` takes every entry to start with its key.
                Reader::new(&payload[start as usize..end as usize]).bytes()?;
                slots.push((start, end - start));
                start = end;
            }
        } else {
            let mut start = payload.len() - reader.rest().len();
            for _ in 0..count {
                reader.bytes()?;
                for _ in 0..reader.count()? {
                    reader.skip()?;
                }
                let end = payload.len() - reader.rest().len();
                slots.push((start as u32, (end - start) as u32));
                start = end;
            }
        }
        let gaps = payload.len() - slots.iter().map(|(_, length)| *length as usize).sum::<usize>();
        Ok(Page {
            data: payload,
            slots,
            gaps,
        })
    }

    /// The page as the data file holds it; see `parsed()`.
    fn encoded(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() - self.gaps + 4 * self.slots.len() + 8);
        out.push(0);
        codec::varint(&mut out, self.slots.len() as u64);
        let mut end = 0u32;
        for (_, length) in &self.slots {
            end += length;
            out.extend_from_slice(&end.to_le_bytes());
        }
        for at in 0..self.slots.len() {
            out.extend_from_slice(self.entry(at));
        }
        out
    }

    fn len(&self) -> usize {
        self.slots.len()
    }

    /// The bytes of memory the page holds, which the run's cache counts against
    /// `--memory`.
    fn bytes(&self) -> usize {
        size_of::<Page>() + self.data.capacity() + self.slots.capacity() * size_of::<(u32, u32)>()
    }

    fn entry(&self, at: usize) -> &[u8] {
        let (start, length) = self.slots[at];
        &self.data[start as usize..(start + length) as usize]
    }

    fn key(&self, at: usize) -> &[u8] {
        entry_key(self.entry(at))
    }

    /// Where the entry with `key` is, or where it would go.
    fn find(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        // A key past the last, as appends are, needs one comparison.
        match self.slots.len() {
            0 => Err(0),
            count if self.key(count - 1) < key => Err(count),
            _ => self.slots.binary_search_by(|(start, length)| {
                entry_key(&self.data[*start as usize..(start + length) as usize]).cmp(key)
            }),
        }
    }

    /// Adds `entry` to the end of `data`, and gives its slot.
    fn append(&mut self, entry: &[u8]) -> (u32, u32) {
        let start = self.data.len() as u32;
        self.data.extend_from_slice(entry);
        (start, entry.len() as u32)
    }

    fn insert(&mut self, at: usize, entry: &[u8]) {
        let slot = self.append(entry);
        self.slots.insert(at, slot);
    }

    /// Puts `entry` in place of the entry at `at`, and gives that one.
    fn replace(&mut self, at: usize, entry: &[u8]) -> Vec<u8> {
        let old = self.entry(at).to_vec();
        self.gaps += old.len();
        let slot = self.append(entry);
        self.slots[at] = slot;
        self.closed();
        old
    }

    /// Removes the entry at `at`, and gives it.
    fn remove(&mut self, at: usize) -> Vec<u8> {
        let old = self.entry(at).to_vec();
        self.gaps += old.len();
        self.slots.remove(at);
        self.closed();
        old
    }

    /// Removes the entries whose keys are in `keys`, which are in key order, and
    /// gives each with its key.
    fn remove_sorted(&mut self, keys: &[Vec<u8>]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(self.slots.len());
        let mut keys = keys.iter().peekable();
        for at in 0..self.slots.len() {
            let key = self.key(at);
            while keys.next_if(|wanted| wanted.as_slice() < key).is_some() {}
            if keys.next_if(|wanted| wanted.as_slice() == key).is_some() {
                removed.push((key.to_vec(), self.entry(at).to_vec()));
                self.gaps += self.slots[at].1 as usize;
            } else {
                kept.push(self.slots[at]);
            }
        }
        self.slots = kept;
        self.closed();
        removed
    }

    /// Puts each of `entries`, a key and its entry in key order, in place of the entry
    /// with that key. Gives the entries replaced, or `Err` with the first key that the
    /// page does not hold, having changed nothing.
    fn replace_sorted(&mut self, entries: &[(Vec<u8>, Vec<u8>)]) -> std::result::Result<Vec<Vec<u8>>, Vec<u8>> {
        let mut places = Vec::with_capacity(entries.len());
        let mut at = 0;
        for (key, _) in entries {
            while at < self.slots.len() && self.key(at) < key.as_slice() {
                at += 1;
            }
            if at == self.slots.len() || self.key(at) != key.as_slice() {
                return Err(key.clone());
            }
            places.push(at);
        }
        let mut old = Vec::with_capacity(entries.len());
        for ((_, entry), at) in entries.iter().zip(places) {
            old.push(self.entry(at).to_vec());
            self.gaps += self.slots[at].1 as usize;
            self.slots[at] = self.append(entry);
        }
        self.closed();
        Ok(old)
    }

    /// The page as pages of at most `PAGE_BYTES` of entries, but for a page of one.
    fn pieces(mut self) -> Vec<Page> {
        match self.split() {
            None => vec![self],
            Some(second) => {
                let mut pieces = self.pieces();
                pieces.extend(second.pieces());
                pieces
            }
        }
    }

    /// Closes the gaps once they pass 4 KB and half of `data`.
    fn closed(&mut self) {
        if self.gaps > 4096 && self.gaps * 2 > self.data.len() {
            *self = self.part(0..self.slots.len());
        }
    }

    /// The entries `range`, as a page with no gaps.
    fn part(&self, range: std::ops::Range<usize>) -> Page {
        let mut page = Page {
            data: Vec::with_capacity(range.clone().map(|at| self.slots[at].1 as usize).sum()),
            slots: Vec::with_capacity(range.len()),
            gaps: 0,
        };
        for at in range {
            let slot = page.append(self.entry(at));
            page.slots.push(slot);
        }
        page
    }

    /// The second half of the page once its entries pass `PAGE_BYTES`, which this
    /// one then no longer holds.
    fn split(&mut self) -> Option<Page> {
        if self.data.len() - self.gaps <= PAGE_BYTES || self.slots.len() < 2 {
            return None;
        }
        let half = self.slots.len() / 2;
        let second = self.part(half..self.slots.len());
        *self = self.part(0..half);
        Some(second)
    }
}

fn entry_key(entry: &[u8]) -> &[u8] {
    Reader::new(entry).bytes().expect("a page's entry starts with its key")
}

/// The entry of `row`, whose key is `key`; see the glossary.
pub fn entry(key: &[u8], row: &[Value<'_>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 16 * row.len() + 8);
    codec::varint(&mut out, key.len() as u64);
    out.extend_from_slice(key);
    codec::varint(&mut out, row.len() as u64);
    for value in row {
        codec::put(&mut out, value);
    }
    out
}

/// Where a page is in the data file.
#[derive(Clone, Copy, Debug)]
struct Place {
    offset: u64,
    length: u32,
}

struct Slot {
    /// The page's number in the run's cache.
    id: u64,
    held: Mutex<Held>,
}

/// Where a slot's page is. A slot has a place, a dirty page or both, but for one that a
/// write has taken the page of; see `Tree::writable()`.
#[derive(Default)]
struct Held {
    /// Where the page was last written, if it was, and the file that is in, which stays
    /// readable for as long as a version holds the slot, though a compaction removed it.
    place: Option<(Place, Arc<dyn Handle>)>,
    dirty: Option<Arc<Page>>,
}

impl Slot {
    fn new(held: Held) -> Arc<Slot> {
        Arc::new(Slot {
            id: cache::number(),
            held: Mutex::new(held),
        })
    }

    fn dirty(page: Page) -> Arc<Slot> {
        Slot::new(Held {
            place: None,
            dirty: Some(Arc::new(page)),
        })
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Where the page was last written, if it was.
    fn place(&self) -> Option<Place> {
        self.held().place.as_ref().map(|(place, _)| *place)
    }

    /// The page, of the tree called `tree`, read from the data file if the cache has let it go.
    fn page(&self, tree: &str) -> Result<Arc<Page>> {
        let place = {
            let held = self.held();
            if let Some(page) = &held.dirty {
                return Ok(page.clone());
            }
            held.place.clone()
        };
        if let Some(page) = cache::page(self.id).and_then(|page| page.downcast::<Page>().ok()) {
            return Ok(page);
        }
        let (place, file) = place.expect("a clean page has a place");
        let payload = read(&*file, place)?;
        let page = Arc::new(Page::parsed(payload).with_context(|| format!("{tree}: a page is damaged"))?);
        cache::hold_page(self.id, page.clone() as Arc<dyn Any + Send + Sync>, page.bytes())?;
        Ok(page)
    }

    /// Takes `page`, which has changed.
    fn put(&self, page: Page) {
        self.held().dirty = Some(Arc::new(page));
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        cache::forget_page(self.id);
    }
}

type Pages = Index<Arc<Slot>>;

/// The files of a store, which its tables read pages from. A store in memory has a
/// data file in a directory of its own under `--temp-dir`, removed when it is dropped,
/// and no log, lock or manifest.
struct Files {
    disk: Arc<dyn Disk>,
    directory: PathBuf,
    /// The data file's name and the file.
    data: Locked<(String, Arc<dyn Handle>)>,
    /// Whether the store is in memory, whose files are removed with it.
    memory: bool,
    /// See `Options::read_only`.
    read_only: bool,
    /// The log, which a store in memory without one lacks; see `Options::logged`.
    log: Option<Locked<Log>>,
    /// Data files that a compaction replaced, removed once a manifest no longer names
    /// them.
    old: Locked<Vec<PathBuf>>,
    /// Held for as long as the store is open, so that no other process opens it.
    lock: Locked<Option<Box<dyn Any + Send + Sync>>>,
}

impl Drop for Files {
    fn drop(&mut self) {
        if self.memory {
            let _ = self.disk.remove_dir_all(&self.directory);
        }
    }
}

pub struct Table {
    pub name: String,
    /// The number the log names the table by; see `catalog` in the glossary.
    id: u64,
    pub schema: Arc<Schema>,
    parts: Vec<parts::Part>,
    /// The place in the key of the field that divides the table into `parts`.
    divider: usize,
    /// The table's indexes, in the schema's order.
    indexes: Vec<Indexed>,
    /// The names of the schema's fields, by which an index's test reads a row.
    layout: Layout,
    /// Whether `Store::upgrade()` has moved the rows into the next version and dropped
    /// the table, which then takes no reads or writes.
    upgraded: Word<bool>,
    /// Whether a mirror took another table in its place; see `Store::retire()`.
    retired: Word<bool>,
    /// The schema that other threads are given, once it is asked for, if they can read the
    /// table; see `published`.
    plain: OnceLock<Option<Arc<Schema>>>,
    /// See `shared`.
    made: u64,
    /// How this Lua declared the table, if others may too.
    declaration: Option<Arc<Declaration>>,
}

/// An index of a table, whose entries hold no fields. An entry's key is the indexed
/// form of the row's values for the index's fields, as `codec::indexed()` writes them,
/// followed by the row's key.
struct Indexed {
    index: crate::schema::Index,
    /// The positions of the index's fields in the schema.
    positions: Vec<usize>,
    /// Whether its trees hold an entry for every row they should. They do once the table
    /// is declared; see `Store::table()`.
    built: Word<bool>,
    /// Whether the entries were made from the rows as the table was declared. Then
    /// `Store::version()` checks the other versions for its values.
    fresh: Word<bool>,
}

impl Indexed {
    /// The name of the index's pages in the manifest, to which `Table::stored_index()` adds
    /// the partition: the table's name, a NUL, then a form of the index that changes whenever
    /// its entries would, so that an index changed in the schema is built again.
    fn stored_name(&self, table: &str) -> String {
        let filter = self.index.filter.as_ref().map(ToString::to_string).unwrap_or_default();
        format!(
            "{table}\0{INDEXED}\x1f{}\x1f{}\x1f{filter}",
            self.index.unique as u8,
            self.index.fields.join("\x1e")
        )
    }
}

/// The version of `codec::indexed()`, which is in each index's stored name. NOTE:
/// change it with the indexed form, so that every index is built again.
const INDEXED: u32 = 2;

/// A write that would give the values of a unique index to a second row.
#[derive(Debug)]
pub struct Taken {
    pub fields: Vec<String>,
}

impl std::fmt::Display for Taken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "a row has this {}", self.fields.join(", "))
    }
}

impl std::error::Error for Taken {}

/// Entries in pages, by key: a table's rows, or an index's entries.
struct Tree {
    /// What its errors name, e.g. `orders` or `orders: the index on customer`.
    name: String,
    /// The pages by their first key. A read clones it; see `version` in the glossary.
    pages: Locked<Pages>,
}

/// How a write treats a row whose key the table has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Put {
    /// Fails if the key is there.
    Insert,
    /// Fails if it is not.
    Update,
    Upsert,
    /// An upsert that no unique index refuses, as replay and undo put rows that were
    /// committed, or were before a failure, in an order that may differ from theirs.
    Replay,
}

impl Table {
    /// A table with no rows, whose indexes are yet to be built.
    fn new(name: &str, id: u64, schema: Arc<Schema>, declaration: Option<Arc<Declaration>>, made: u64) -> Table {
        let position = |field: &String| schema.fields.iter().position(|(name, _)| name == field);
        let indexes = schema.indexes.iter().map(|index| Indexed {
            positions: index
                .fields
                .iter()
                .map(position)
                .collect::<Option<_>>()
                .expect("a schema's index names its fields"),
            index: index.clone(),
            built: Word::new(false),
            fresh: Word::new(false),
        });
        let (parts, divider) = parts::parts(name, &schema);
        Table {
            name: name.to_string(),
            id,
            parts,
            divider,
            indexes: indexes.collect(),
            layout: Layout::named(schema.fields.iter().map(|(name, _)| name.clone())),
            upgraded: Word::new(false),
            retired: Word::new(false),
            plain: OnceLock::new(),
            made,
            declaration,
            schema,
        }
    }

    /// The row whose key is `key`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Row>> {
        let rows = &self.part(key)?.rows;
        let pages = rows.pages.borrow().clone();
        match rows.find(&pages, key)? {
            Some((page, at)) => Ok(Some(self.row(page.entry(at))?)),
            None => Ok(None),
        }
    }

    /// Calls `each` with the key and fields of every row in key order, as the table is
    /// when the call begins. Text is borrowed from the page.
    pub fn scan(&self, mut each: impl FnMut(&[u8], &[Value<'_>]) -> Result<bool>) -> Result<()> {
        self.scan_from(&[], &mut each)
    }

    /// `scan()` from the first row whose key is `from` or after it.
    fn scan_from(&self, from: &[u8], mut each: impl FnMut(&[u8], &[Value<'_>]) -> Result<bool>) -> Result<()> {
        let [part] = &self.parts[..] else {
            return self.entries_from(&self.parts, from, |entry| {
                let mut values = Vec::with_capacity(self.schema.fields.len());
                let key = self.values(entry, &mut values)?;
                each(key, &values)
            });
        };
        let pages = part.rows.pages.borrow().clone();
        for (_, slot) in pages.from(from) {
            let page = part.rows.page(slot)?;
            let mut values = Vec::with_capacity(self.schema.fields.len());
            let first = page.find(from).unwrap_or_else(|at| at);
            for at in first..page.len() {
                let key = self.values(page.entry(at), &mut values)?;
                if !each(key, &values)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Calls `each` with the rows of every page in key order, as columns, as the table
    /// is when the call begins.
    pub fn pages(&self, each: impl FnMut(&Columns<'_>) -> Result<bool>) -> Result<()> {
        self.pages_within(None, &[], None, each)
    }

    /// Calls `each` with the rows of the pages that hold keys from `lower` on, and
    /// before `upper` if there is one, as `pages()` does, but for the rows of each page
    /// outside the bounds. With `only`, it gives those of that partition.
    pub fn pages_within(
        &self,
        only: Option<usize>,
        lower: &[u8],
        upper: Option<&[u8]>,
        mut each: impl FnMut(&Columns<'_>) -> Result<bool>,
    ) -> Result<()> {
        let mut give = |page: &Page| {
            let from = match lower.is_empty() {
                true => 0,
                false => page.find(lower).unwrap_or_else(|at| at),
            };
            let to = upper.map_or(page.len(), |upper| page.find(upper).unwrap_or_else(|at| at));
            let columns = Columns::new(self, page, from..to.max(from))?;
            let more = each(&columns);
            match columns.failure.take() {
                Some(error) => Err(error),
                None => more,
            }
        };
        let [part] = self.taken(only) else {
            return self.merged(&self.parts, lower, upper, give);
        };
        let pages = part.rows.pages.borrow().clone();
        for (first, slot) in pages.from(lower) {
            if upper.is_some_and(|upper| **first >= *upper) {
                break;
            }
            if !give(&*part.rows.page(slot)?)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// `value`, a field of the kind of `field` in the schema, as the stream gives it:
    /// a stored enum, list or object is made one again.
    fn field<'e>(&self, field: usize, value: Value<'e>) -> Result<Value<'e>> {
        let Some((_, kind)) = self.schema.fields.get(field) else {
            return Ok(value);
        };
        match (&kind.kind, value) {
            (
                Kind::Enum(_) | Kind::List(_) | Kind::Object(_),
                value @ (Value::Str(_) | Value::Array(_) | Value::Object(_)),
            ) => kind
                .converted(value.owned())
                .map_err(|message| anyhow!("{}: a stored value {message}", self.name)),
            (_, value) => Ok(value),
        }
    }

    /// Reads the fields of `entry` into `values`, and gives its key. A stored enum,
    /// list or object is made one again by the schema.
    fn values<'e>(&self, entry: &'e [u8], values: &mut Vec<Value<'e>>) -> Result<&'e [u8]> {
        values.clear();
        let mut reader = Reader::new(entry);
        let key = reader.bytes()?;
        let width = reader.varint()? as usize;
        for field in 0..width.min(self.schema.fields.len()) {
            values.push(self.field(field, reader.borrowed()?)?);
        }
        // A row stored before fields were added lacks them; see `store::shape`.
        values.resize(self.schema.fields.len(), Value::Null);
        Ok(key)
    }

    fn row(&self, entry: &[u8]) -> Result<Row> {
        let mut values = Vec::new();
        self.values(entry, &mut values)?;
        Ok(values.iter().map(Value::owned).collect())
    }

    /// Puts `entry`, whose key is `key`, as `put` says, and gives the entry it
    /// replaced. Each index is changed to match. A row that would give a unique index's
    /// values to a second row fails with `Taken`, having changed nothing.
    ///
    /// NOTE: undoing a change puts back the entry it replaced through here, which puts
    /// back the index entries of that row too.
    fn put(&self, key: Vec<u8>, entry: Vec<u8>, put: Put) -> Result<Option<Vec<u8>>> {
        let part = self.part(&key)?;
        if self.indexes.is_empty() {
            return part.rows.put(key, entry, put);
        }
        let new = self.indexed(&entry)?;
        if put != Put::Replay {
            self.unique(part, &key, &new)?;
        }
        let old = part.rows.put(key.clone(), entry, put)?;
        let old_keys = match &old {
            Some(old) => self.indexed(old)?,
            None => vec![None; self.indexes.len()],
        };
        self.reindex(part, &key, &old_keys, &new)?;
        Ok(old)
    }

    /// Removes the rows whose keys are in `keys`, which are in key order, a page at a
    /// time, and gives the key and entry of each row there was.
    fn remove_sorted(&self, keys: &[Vec<u8>]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let removed = match &self.parts[..] {
            [part] => part.rows.remove_sorted(keys)?,
            parts => {
                let mut divided = vec![Vec::new(); parts.len()];
                for key in keys {
                    divided[self.part_of(key)?].push(key.clone());
                }
                let mut removed = Vec::with_capacity(keys.len());
                for (part, keys) in parts.iter().zip(divided) {
                    removed.extend(part.rows.remove_sorted(&keys)?);
                }
                removed.sort_unstable();
                removed
            }
        };
        if !self.indexes.is_empty() {
            for (key, entry) in &removed {
                self.unindex(key, entry)?;
            }
        }
        Ok(removed)
    }

    /// Puts each of `entries`, a key and its entry in key order, in place of the row
    /// with that key. Gives the entries replaced, in order, and the first key that has
    /// no row, if one has none, which stops it. A table with indexes or partitions puts
    /// them one at a time, as each may fail a unique index. Then those already put are put
    /// back.
    fn replace_sorted(&self, entries: &[(Vec<u8>, Vec<u8>)]) -> Result<Replaced> {
        if let ([part], true) = (&self.parts[..], self.indexes.is_empty()) {
            return part.rows.replace_sorted(entries);
        }
        let mut replaced = Vec::with_capacity(entries.len());
        for (key, entry) in entries {
            let rows = &self.part(key)?.rows;
            let pages = rows.pages.borrow().clone();
            let held = rows.find(&pages, key)?.is_some();
            drop(pages);
            if !held {
                return Ok((replaced, Some(key.clone())));
            }
            match self.put(key.clone(), entry.clone(), Put::Update) {
                Ok(old) => replaced.push(old.expect("an update replaces a row")),
                Err(error) => {
                    for ((key, _), old) in entries.iter().zip(replaced).rev() {
                        let _ = self.put(key.clone(), old, Put::Upsert);
                    }
                    return Err(error);
                }
            }
        }
        Ok((replaced, None))
    }

    /// Removes the row whose key is `key`, and gives its entry.
    fn remove(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let old = self.part(key)?.rows.remove(key)?;
        if let Some(entry) = &old {
            if !self.indexes.is_empty() {
                self.unindex(key, entry)?;
            }
        }
        Ok(old)
    }

    /// The bytes of dirty pages.
    fn dirty(&self) -> usize {
        self.trees().map(Tree::dirty).sum()
    }

    /// The key in each index of the row that `entry` holds, without the row's key, or
    /// `None` where the index's test leaves the row out.
    fn indexed(&self, entry: &[u8]) -> Result<Vec<Option<Vec<u8>>>> {
        let mut values = Vec::with_capacity(self.schema.fields.len());
        self.values(entry, &mut values)?;
        self.indexes
            .iter()
            .map(|indexed| self.index_key(indexed, &values))
            .collect()
    }

    /// The key in the index `indexed` of the row of `values`; see `indexed()`.
    fn index_key(&self, indexed: &Indexed, values: &Vec<Value<'_>>) -> Result<Option<Vec<u8>>> {
        if let Some(test) = &indexed.index.filter {
            let row = crate::record::Row {
                layout: &self.layout,
                record: values,
            };
            match crate::native::value(test, row) {
                Some(Value::Null | Value::Bool(false)) => return Ok(None),
                Some(_) => {}
                None => bail!(
                    "the test of the index on {}, {test}, cannot be worked out for a row",
                    indexed.index.name()
                ),
            }
        }
        let mut key = Vec::new();
        for at in &indexed.positions {
            codec::indexed(&mut key, values.get(*at).unwrap_or(&Value::Null))?;
        }
        Ok(Some(key))
    }

    /// Takes the entries `old` gives out of each index, and puts those `new` gives in,
    /// for the row of `part` with `key`, where the two differ.
    fn reindex(&self, part: &parts::Part, key: &[u8], old: &[Option<Vec<u8>>], new: &[Option<Vec<u8>>]) -> Result<()> {
        for ((tree, old), new) in part.indexes.iter().zip(old).zip(new) {
            if old == new {
                continue;
            }
            if let Some(old) = old {
                tree.remove(&[old.as_slice(), key].concat())?;
            }
            if let Some(new) = new {
                let full = [new.as_slice(), key].concat();
                tree.put(full.clone(), entry(&full, &[]), Put::Upsert)?;
            }
        }
        Ok(())
    }

    /// Takes the entries of the row with `key`, which `entry` holds, out of each index.
    fn unindex(&self, key: &[u8], entry: &[u8]) -> Result<()> {
        let old = self.indexed(entry)?;
        self.reindex(self.part(key)?, key, &old, &vec![None; self.indexes.len()])
    }

    /// Fails with `Taken` if a unique index holds the values that `new` gives it for a
    /// row other than the one with `key`, whose partition is `part`. The values have the
    /// field that divides the table, so a row of another partition cannot have them.
    fn unique(&self, part: &parts::Part, key: &[u8], new: &[Option<Vec<u8>>]) -> Result<()> {
        for ((indexed, tree), new) in self.indexes.iter().zip(&part.indexes).zip(new) {
            let (true, Some(new)) = (indexed.index.unique, new) else {
                continue;
            };
            let pages = tree.pages.borrow().clone();
            let mut taken = false;
            tree.keys_from(&pages, new, |found| {
                if !found.starts_with(new) {
                    return Ok(false);
                }
                taken = &found[new.len()..] != key;
                Ok(!taken)
            })?;
            if taken {
                return Err(Taken {
                    fields: indexed.index.fields.clone(),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Fails with `Taken` if `other`, another version of the table, holds a row with
    /// the values that `row` gives a unique index the two share; see `family` in the
    /// glossary.
    ///
    /// NOTE: a row of `other` by `row`'s key counts too, so `Store::put()` moves that
    /// row out of `other` first.
    fn taken_in(&self, other: &Table, row: &[Value<'_>]) -> Result<()> {
        let pairs = shared_unique(self, other);
        if pairs.is_empty() {
            return Ok(());
        }
        let values = row.to_vec();
        for (own, theirs) in pairs {
            let Some(new) = self.index_key(&self.indexes[own], &values)? else {
                continue;
            };
            if other.holds(theirs, &new)? {
                return Err(Taken {
                    fields: self.indexes[own].index.fields.clone(),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Fails if a row of the table and one of `other`, another version of it, give the
    /// same values to a unique index the two share.
    fn taken_across(&self, other: &Table) -> Result<()> {
        let pairs = shared_unique(self, other);
        let mut taken = None;
        self.scan(|_, values| {
            let values = values.to_vec();
            for (own, theirs) in &pairs {
                let Some(new) = self.index_key(&self.indexes[*own], &values)? else {
                    continue;
                };
                if other.holds(*theirs, &new)? {
                    taken = Some(self.indexes[*own].index.name());
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        match taken {
            Some(index) => bail!(
                "the unique index on {index} is shared with {}, which has a row with the same values",
                other.name
            ),
            None => Ok(()),
        }
    }

    /// Whether the index at `at` holds an entry for a row with the values `new`.
    fn holds(&self, at: usize, new: &[u8]) -> Result<bool> {
        let mut held = false;
        for part in &self.parts {
            let tree = &part.indexes[at];
            let pages = tree.pages.borrow().clone();
            tree.keys_from(&pages, new, |found| {
                held = found.starts_with(new);
                Ok(false)
            })?;
            if held {
                break;
            }
        }
        Ok(held)
    }

    /// Fails if an index holds entries other than those its rows give, or a partition rows of
    /// another.
    #[cfg(test)]
    pub fn check_indexes(&self) -> Result<()> {
        for (at, part) in self.parts.iter().enumerate() {
            let pages = part.rows.pages.borrow().clone();
            part.rows.keys_from(&pages, &[], |key| {
                anyhow::ensure!(
                    self.part_of(key)? == at,
                    "{}: partition {at} holds a row of another",
                    self.name
                );
                Ok(true)
            })?;
        }
        for (at, indexed) in self.indexes.iter().enumerate() {
            let mut expected = Vec::new();
            self.scan(|key, values| {
                if let Some(indexed_key) = self.index_key(indexed, &values.to_vec())? {
                    expected.push([indexed_key, key.to_vec()].concat());
                }
                Ok(true)
            })?;
            expected.sort();
            let mut held = Vec::new();
            for part in &self.parts {
                let pages = part.indexes[at].pages.borrow().clone();
                part.indexes[at].keys_from(&pages, &[], |key| {
                    held.push(key.to_vec());
                    Ok(true)
                })?;
            }
            held.sort();
            if held != expected {
                bail!(
                    "{}: the index on {} holds {} entries, where its rows give {}",
                    self.name,
                    indexed.index.name(),
                    held.len(),
                    expected.len()
                );
            }
        }
        Ok(())
    }

    /// Puts an entry for each row into the index at `at`. An entry it holds already is
    /// put again, as the log may have put it while the table was declared.
    fn build(&self, at: usize) -> Result<()> {
        self.parts.iter().try_for_each(|part| self.build_in(part, at))
    }

    fn build_in(&self, part: &parts::Part, at: usize) -> Result<()> {
        let indexed = &self.indexes[at];
        let mut found = Vec::new();
        let pages = part.rows.pages.borrow().clone();
        for slot in pages.values() {
            let page = part.rows.page(slot)?;
            let mut values = Vec::with_capacity(self.schema.fields.len());
            for row in 0..page.len() {
                let key = self.values(page.entry(row), &mut values)?;
                if let Some(indexed_key) = self.index_key(indexed, &values)? {
                    found.push((indexed_key, key.to_vec()));
                }
            }
        }
        drop(pages);
        found.sort_unstable();
        if indexed.index.unique && found.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            bail!(
                "cannot build the unique index on {}, as two rows have the same values",
                indexed.index.name()
            );
        }
        for (indexed_key, key) in found {
            let full = [indexed_key, key].concat();
            part.indexes[at].put(full.clone(), entry(&full, &[]), Put::Upsert)?;
        }
        Ok(())
    }
}

impl Tree {
    fn new(name: String) -> Tree {
        Tree {
            name,
            pages: Locked::default(),
        }
    }

    /// Takes the pages of the manifest, each by its first key and place in `data`.
    fn load(&self, pages: &[(Vec<u8>, Place)], data: &Arc<dyn Handle>) {
        let slots = pages.iter().map(|(first, place)| {
            let slot = Slot::new(Held {
                place: Some((*place, data.clone())),
                dirty: None,
            });
            (first.as_slice().into(), slot)
        });
        *self.pages.borrow_mut() = slots.collect();
    }

    /// The page and place of the entry with `key` in `pages`, a version of the tree.
    fn find(&self, pages: &Pages, key: &[u8]) -> Result<Option<(Arc<Page>, usize)>> {
        let Some((_, slot)) = pages.floor(key) else {
            return Ok(None);
        };
        let page = self.page(slot)?;
        Ok(page.find(key).ok().map(|at| (page, at)))
    }

    /// The pages that hold keys from `lower` on, and before `upper` if there is one, and
    /// all of the tree's pages, which are one at least.
    fn within(&self, lower: &[u8], upper: Option<&[u8]>) -> (usize, usize) {
        let pages = self.pages.borrow();
        let total = pages.len().max(1);
        if upper.is_some_and(|upper| upper <= lower) {
            return (0, total);
        }
        // The page that `lower` falls in, and those that start after it.
        let after = pages
            .from(lower)
            .skip_while(|(first, _)| ***first <= *lower)
            .take_while(|(first, _)| upper.is_none_or(|upper| ***first < *upper))
            .count();
        ((after + 1).min(total), total)
    }

    /// Calls `each` with the key of each entry of `pages`, a version of the tree, from
    /// the first at or after `from`, in key order, until it gives false.
    fn keys_from(&self, pages: &Pages, from: &[u8], mut each: impl FnMut(&[u8]) -> Result<bool>) -> Result<()> {
        for (_, slot) in pages.from(from) {
            let page = self.page(slot)?;
            let (Ok(start) | Err(start)) = page.find(from);
            for at in start..page.len() {
                if !each(page.key(at))? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn page(&self, slot: &Slot) -> Result<Arc<Page>> {
        slot.page(&self.name)
    }

    /// Puts `entry`, whose key is `key`, as `put` says, and gives the entry it
    /// replaced.
    fn put(&self, key: Vec<u8>, entry: Vec<u8>, put: Put) -> Result<Option<Vec<u8>>> {
        let mut pages = self.pages.borrow_mut();
        let index = &mut *pages;
        // A key at or past the first of the last page, as appends are, needs one
        // comparison here and no search.
        let placed = match index.last() {
            Some((first, slot)) if *key >= **first => Some((first, slot)),
            _ => index.floor(&key).or_else(|| index.first()),
        };
        let (first, slot) = match placed {
            Some((first, slot)) => (first.clone(), slot.clone()),
            None => {
                if put == Put::Update {
                    bail!("no row has this key");
                }
                let mut page = Page::default();
                page.insert(0, &entry);
                index.insert(key.into(), Slot::dirty(page));
                return Ok(None);
            }
        };
        let found = self.page(&slot)?.find(&key);
        match (found, put) {
            (Ok(_), Put::Insert) => bail!("a row has this key"),
            (Err(_), Put::Update) => bail!("no row has this key"),
            _ => {}
        }
        let (mut page, slot) = self.writable(index, &first, slot)?;
        let old = match found {
            Ok(at) => Some(page.replace(at, &entry)),
            Err(at) => {
                page.insert(at, &entry);
                None
            }
        };
        let split = page.split();
        let starts: Key = page.key(0).into();
        if starts == first {
            slot.put(page);
        } else {
            index.remove(&first);
            slot.put(page);
            index.insert(starts, slot);
        }
        if let Some(page) = split {
            index.insert(page.key(0).into(), Slot::dirty(page));
        }
        Ok(old)
    }

    /// Removes the rows whose keys are in `keys`, which are in key order, a page at a
    /// time, and gives the key and entry of each row there was.
    fn remove_sorted(&self, keys: &[Vec<u8>]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut pages = self.pages.borrow_mut();
        let index = &mut *pages;
        let mut removed = Vec::new();
        let mut keys = keys;
        while let Some(key) = keys.first() {
            let Some((first, slot)) = index.floor(key).map(|(first, slot)| (first.clone(), slot.clone())) else {
                keys = &keys[1..];
                continue;
            };
            // The keys that this page holds, if any: those before the next page's first.
            let taken = match index.after(&first) {
                Some((next, _)) => keys.partition_point(|key| **key < **next),
                None => keys.len(),
            };
            let (mine, rest) = keys.split_at(taken.max(1));
            keys = rest;
            let (mut page, slot) = self.writable(index, &first, slot)?;
            removed.extend(page.remove_sorted(mine));
            match page.len() {
                0 => {
                    index.remove(&first);
                }
                _ if *page.key(0) == *first => slot.put(page),
                _ => {
                    let starts = page.key(0).into();
                    index.remove(&first);
                    slot.put(page);
                    index.insert(starts, slot);
                }
            }
        }
        Ok(removed)
    }

    /// Puts each of `entries`, a key and its entry in key order, in place of the row
    /// with that key, a page at a time. Gives the entries replaced, in order, and the
    /// first key that has no row, if one has none, which stops it.
    fn replace_sorted(&self, entries: &[(Vec<u8>, Vec<u8>)]) -> Result<Replaced> {
        let mut pages = self.pages.borrow_mut();
        let index = &mut *pages;
        let mut replaced = Vec::with_capacity(entries.len());
        let mut entries = entries;
        while let Some((key, _)) = entries.first() {
            let Some((first, slot)) = index.floor(key).map(|(first, slot)| (first.clone(), slot.clone())) else {
                return Ok((replaced, Some(key.clone())));
            };
            let taken = match index.after(&first) {
                Some((next, _)) => entries.partition_point(|(key, _)| **key < **next),
                None => entries.len(),
            };
            let (mine, rest) = entries.split_at(taken.max(1));
            entries = rest;
            let (mut page, slot) = self.writable(index, &first, slot)?;
            let old = page.replace_sorted(mine);
            let mut pieces = page.pieces().into_iter();
            slot.put(pieces.next().expect("a page has a piece"));
            for piece in pieces {
                index.insert(piece.key(0).into(), Slot::dirty(piece));
            }
            match old {
                Ok(old) => replaced.extend(old),
                Err(missing) => return Ok((replaced, Some(missing))),
            }
        }
        Ok((replaced, None))
    }

    /// Removes the row whose key is `key`, and gives its entry.
    fn remove(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut pages = self.pages.borrow_mut();
        let index = &mut *pages;
        let Some((first, slot)) = index.floor(key).map(|(first, slot)| (first.clone(), slot.clone())) else {
            return Ok(None);
        };
        let Ok(at) = self.page(&slot)?.find(key) else {
            return Ok(None);
        };
        let (mut page, slot) = self.writable(index, &first, slot)?;
        let old = page.remove(at);
        match page.len() {
            0 => {
                index.remove(&first);
            }
            _ if *page.key(0) == *first => slot.put(page),
            _ => {
                let starts = page.key(0).into();
                index.remove(&first);
                slot.put(page);
                index.insert(starts, slot);
            }
        }
        Ok(Some(old))
    }

    /// The page of `slot`, which starts at `first`, taken to be changed, and the slot
    /// to give it back to. `slot` is the index's, cloned once, so a slot that a version
    /// holds too has more than two owners once `Index::own()` has copied its path: it is
    /// replaced by a new one, so that the version keeps its page. A page that a reader
    /// holds is copied.
    ///
    /// NOTE: the slot holds no page until the caller gives it back, so a caller fails
    /// before it calls this, not after.
    fn writable(&self, index: &mut Pages, first: &Key, slot: Arc<Slot>) -> Result<(Page, Arc<Slot>)> {
        index.own(first);
        if Arc::strong_count(&slot) > 2 {
            let page = (*self.page(&slot)?).clone();
            let fresh = Slot::new(Held::default());
            index.insert(first.clone(), fresh.clone());
            return Ok((page, fresh));
        }
        let taken = slot.held().dirty.take();
        let page = match taken {
            Some(page) => page,
            None => {
                let page = self.page(&slot)?;
                cache::forget_page(slot.id);
                page
            }
        };
        Ok((Arc::try_unwrap(page).unwrap_or_else(|page| (*page).clone()), slot))
    }

    /// The bytes of dirty pages.
    fn dirty(&self) -> usize {
        self.pages
            .borrow()
            .values()
            .filter_map(|slot| slot.held().dirty.as_ref().map(|page| page.bytes()))
            .sum()
    }
}

impl Table {
    /// The key of `row`, a row of this table.
    pub fn key(&self, row: &[Value<'_>]) -> Result<Vec<u8>> {
        self.key_of(|at| row[at].borrowed())
    }

    /// The key of the row whose field at each position `field` gives.
    pub fn key_of<'v>(&self, field: impl Fn(usize) -> Value<'v>) -> Result<Vec<u8>> {
        let mut key = Vec::new();
        for name in &self.schema.key {
            let at = self
                .schema
                .fields
                .iter()
                .position(|(field, _)| field == name)
                .expect("a schema's key names its fields");
            codec::key(&mut key, &field(at)).with_context(|| format!("{}: {name}", self.name))?;
        }
        Ok(key)
    }

    /// The names of the table's fields.
    pub fn fields(&self) -> Vec<String> {
        self.schema.fields.iter().map(|(name, _)| name.clone()).collect()
    }
}

/// A tag of `row` that changes whenever the row does, as crud's `ETag` gives it.
pub fn tag(row: &[Value<'static>]) -> String {
    use std::hash::{Hash, Hasher};
    let mut bytes = Vec::new();
    for value in row {
        codec::put(&mut bytes, value);
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

/// The rows of a page, by column; see `Table::pages()`. A field is decoded when it is
/// asked for: a column of numbers once for every row, any other value row by row.
pub struct Columns<'p> {
    table: &'p Table,
    page: &'p Page,
    /// The fields of the schema, which every row has, though an entry written before
    /// a field was added holds fewer.
    width: usize,
    /// The rows, which may be some of the page's.
    count: usize,
    /// Where each field of each row starts in `page.data`, `width` to a row, with
    /// `u32::MAX` for a field the entry does not hold.
    starts: Vec<u32>,
    numbers: Vec<OnceCell<Option<Numbers>>>,
    /// The first value that could not be decoded, for `Table::pages()` to give.
    failure: RefCell<Option<anyhow::Error>>,
}

/// A field of a page whose values are all integers, or all floats, but for nulls,
/// with 0 in place of a null.
enum Numbers {
    Int(Vec<i64>, Option<Bits>),
    Float(Vec<f64>, Option<Bits>),
}

/// A slice of `values` without the rows of `nulls`, as `Slice` holds a column with
/// nulls.
fn present<'a, T: Copy>(values: &'a [T], nulls: &Option<Bits>) -> Cow<'a, [T]> {
    match nulls {
        None => Cow::Borrowed(values),
        Some(nulls) => Cow::Owned(
            (0..values.len())
                .filter(|row| !nulls.get(*row))
                .map(|row| values[row])
                .collect(),
        ),
    }
}

impl<'p> Columns<'p> {
    /// The rows `within` of `page`.
    fn new(table: &'p Table, page: &'p Page, within: std::ops::Range<usize>) -> Result<Columns<'p>> {
        let width = table.schema.fields.len();
        let count = within.len();
        let mut starts = Vec::with_capacity(count * width);
        for at in within {
            let (start, _) = page.slots[at];
            let entry = page.entry(at);
            let mut reader = Reader::new(entry);
            reader.bytes()?;
            let held = reader.varint()? as usize;
            for field in 0..width {
                if field < held {
                    starts.push(start + (entry.len() - reader.rest().len()) as u32);
                    reader.skip()?;
                } else {
                    starts.push(u32::MAX);
                }
            }
        }
        Ok(Columns {
            table,
            page,
            width,
            count,
            starts,
            numbers: (0..width).map(|_| OnceCell::new()).collect(),
            failure: RefCell::new(None),
        })
    }

    pub fn rows(&self) -> usize {
        self.count
    }

    /// The value of `field` in row `row`, or null, with the failure kept, if it cannot
    /// be decoded.
    fn decoded(&self, field: usize, row: usize) -> Value<'p> {
        let start = self.starts[row * self.width + field];
        if start == u32::MAX {
            return Value::Null;
        }
        let page: &'p Page = self.page;
        let value = Reader::new(&page.data[start as usize..])
            .borrowed()
            .and_then(|value| self.table.field(field, value));
        value.unwrap_or_else(|error| {
            self.failure.borrow_mut().get_or_insert(error);
            Value::Null
        })
    }

    /// The field `field` as numbers, read from the tag and bytes of each value, which
    /// `Columns::new()` has checked are there.
    fn numbers(&self, field: usize) -> Option<&Numbers> {
        self.numbers[field]
            .get_or_init(|| {
                let rows = self.rows();
                let data = &self.page.data;
                let tag = |row: usize| match self.starts[row * self.width + field] {
                    u32::MAX => (0, 0),
                    start => {
                        let start = start as usize;
                        match data[start] {
                            tag @ (3 | 4) => {
                                let bytes = data[start + 1..start + 9].try_into().expect("a number is 8 bytes");
                                (tag, u64::from_le_bytes(bytes))
                            }
                            tag => (tag, 0),
                        }
                    }
                };
                let mut nulls = None::<Bits>;
                let kind = (0..rows).map(|row| tag(row).0).find(|tag| *tag != 0).unwrap_or(3);
                if kind != 3 && kind != 4 {
                    return None;
                }
                let mut bits = Vec::with_capacity(rows);
                for row in 0..rows {
                    match tag(row) {
                        (0, _) => {
                            nulls.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                            bits.push(0);
                        }
                        (tag, value) if tag == kind => bits.push(value),
                        _ => return None,
                    }
                }
                Some(match kind {
                    3 => Numbers::Int(bits.into_iter().map(|bits| bits as i64).collect(), nulls),
                    _ => Numbers::Float(bits.into_iter().map(f64::from_bits).collect(), nulls),
                })
            })
            .as_ref()
    }

    pub fn column(&self, field: usize) -> Slice<'_> {
        match self.numbers(field) {
            Some(Numbers::Int(values, nulls)) => Slice::Int64(present(values, nulls)),
            Some(Numbers::Float(values, nulls)) => Slice::Double(present(values, nulls)),
            None => Slice::Other(Box::new(move |row| self.decoded(field, row))),
        }
    }

    pub fn value(&self, field: usize, row: usize) -> Value<'_> {
        if field >= self.width {
            return Value::Null;
        }
        self.decoded(field, row)
    }

    pub fn nulls(&self, field: usize) -> Option<Bits> {
        match self.numbers(field)? {
            Numbers::Int(values, nulls) => Some(nulls.clone().unwrap_or_else(|| Bits::zeros(values.len()))),
            Numbers::Float(values, nulls) => Some(nulls.clone().unwrap_or_else(|| Bits::zeros(values.len()))),
        }
    }

    pub fn row(&self, row: usize) -> At<'_> {
        At { columns: self, row }
    }
}

pub struct At<'c> {
    columns: &'c Columns<'c>,
    row: usize,
}

impl crate::record::Record for At<'_> {
    fn len(&self) -> usize {
        self.columns.width
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.columns.value(position, self.row)
    }
}

/// A table in the manifest that the program has not declared, kept as it is.
#[derive(Clone)]
struct Kept {
    fields: Vec<String>,
    pages: Vec<(Vec<u8>, Place)>,
}

/// A table in the catalog; see the glossary.
#[derive(Clone)]
struct Known {
    id: u64,
    fields: Vec<String>,
    key: Vec<String>,
    /// See `store::shape`.
    shape: String,
    /// The LSN of the commit that last migrated the table, before which `at()` cannot
    /// reach, or 0.
    migrated: u64,
}

impl Known {
    fn entry(&self, name: &str) -> log::Entry {
        log::Entry {
            name: name.to_string(),
            fields: self.fields.clone(),
            key: self.key.clone(),
            shape: self.shape.clone(),
        }
    }
}

/// A change in the log to a table the program has not declared yet.
#[derive(Clone)]
enum Change {
    /// The row, as an object, which adds or replaces the row with its key.
    Put(Value<'static>),
    /// The removal of the row whose key fields are those of the object.
    Delete(Value<'static>),
}

/// When a commit waits for the log to reach the disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Durability {
    /// Before the commit returns.
    Commit,
    /// Never; the system writes it when it will.
    None,
}

/// The entries `Table::replace_sorted()` replaced, and the key that stopped it.
type Replaced = (Vec<Vec<u8>>, Option<Vec<u8>>);

/// A change's table and key, and the entry it replaced, if any.
/// What a change replaced, to put back if its transaction fails.
enum Undo {
    /// The entry with this key, or none.
    Row(Arc<Table>, Vec<u8>, Option<Vec<u8>>),
    /// The rows of a column table before an append.
    Columns(Arc<columns::Appended>, columns::Before),
    /// The transaction prepared with this id, or none.
    Prepared(prepared::Held, String, Option<Arc<prepared::Prepared>>),
}

#[derive(Default)]
struct Transaction {
    /// The changes to rows, each with the entry it replaced in `undo`.
    ops: Vec<Op>,
    tag: Option<String>,
    /// The entry each change replaced, to put back if the transaction fails.
    undo: Vec<Undo>,
    /// How many mirrors are to confirm it, if not as many as the store's `Confirm` says.
    confirm: Option<usize>,
}

/// The hasher of maps by a table's or family's name, which each read and write looks up.
type Named = foldhash::fast::FixedState;

/// What one Lua has of a store: the tables it has declared, whose schemas hold its functions,
/// and its listeners. The rest is the `Core`, which every Lua of the program shares.
pub struct Store {
    core: Arc<Core>,
    tables: Locked<BTreeMap<String, Arc<Table>>>,
    /// The column tables, whose names no table of rows has.
    columns: Locked<BTreeMap<String, Arc<columns::Appended>>>,
    transaction: Locked<Option<Transaction>>,
    listeners: Locked<Vec<Listener>>,
    /// The commits that `dispatch()` has yet to give the listeners, each with the id
    /// of the listener whose handler made it.
    queue: Arc<Locked<Queue>>,
    /// The listener whose handler is running, and the reader it is, if it is one.
    running: Locked<Option<(usize, Option<String>)>>,
    dispatching: Word<bool>,
    /// The id the next listener takes.
    listened: Word<usize>,
    archiver: Locked<Option<Archiver>>,
    schedules: Locked<Vec<Arc<schedule::Scheduled>>>,
    /// Whether `run_due()` is running, so that a schedule's writes do not run it again.
    scheduling: Word<bool>,
    /// The versions declared of each family, by its name; see `family` in the
    /// glossary.
    versions: Locked<HashMap<String, BTreeMap<u32, Version>, Named>>,
    /// The family and version of each table declared, by the table's name.
    families: Locked<HashMap<String, (String, u32), Named>>,
    /// The families whose stored versions the program has each declared; see
    /// `whole()`.
    whole: Locked<HashSet<String, Named>>,
    bare: Locked<BTreeSet<String>>,
    /// Set for the store of a `published::Reading`, which takes no writes and has no log:
    /// whether it was asked for either.
    refusing: Word<Option<bool>>,
    /// The number of this Lua.
    lua: u64,
    /// What `current` was as the tables last took its pages or gave it theirs; see `shared`.
    view: Locked<Arc<shared::Current>>,
    /// How many `Having` this Lua has.
    turns: Word<usize>,
    /// The commits made in the turn, for the listeners of other Luas.
    told: Locked<Vec<Arc<log::Tx>>>,
    foreign: Locked<shared::Foreign>,
    holding: Locked<shared::Holding>,
    /// Whether `keep_up()` is to be called once the turns of portions are passed on, and with
    /// what.
    late: Word<Option<bool>>,
    /// Whether the transaction that runs has moved a reader, which its commit then logs.
    sought: Word<bool>,
}

/// What the Luas that have a store share of it.
pub struct Core {
    files: Option<Arc<Files>>,
    sync: Durability,
    options: Options,
    /// See `store` in the glossary.
    id: Locked<u128>,
    /// The time of the last commit; see `time` in `log`.
    time: Word<i64>,
    /// Whether a commit has warned that the clock is behind the last commit's time.
    warned: Word<bool>,
    kept: Locked<BTreeMap<String, Kept>>,
    catalog: Locked<BTreeMap<String, Known>>,
    pending: Locked<HashMap<String, Vec<Change>>>,
    /// The LSN of the last commit.
    lsn: Word<u64>,
    /// The LSN each named reader has handled; see `reader` in `log`. The next commit
    /// logs the positions in `unsaved`.
    readers: Locked<BTreeMap<String, u64>>,
    unsaved: Locked<BTreeSet<String>>,
    /// How many peers follow as each reader; see `Store::followed()`.
    followed: Locked<BTreeMap<String, usize>>,
    /// What ends the feed of each reader that a peer follows as.
    feeds: Locked<BTreeMap<String, Box<dyn Fn() + Send + Sync>>>,
    /// The first LSN of the segment the archiver last failed on, so that it warns once
    /// for each.
    unarchived: Word<u64>,
    /// See `mirror` for these.
    standing: Locked<mirror::Standing>,
    terms: Locked<Vec<(u64, u64)>>,
    /// The commits that mirrors have yet to confirm, in LSN order.
    unconfirmed: Locked<VecDeque<mirror::Unconfirmed>>,
    /// The first LSN of each undo, in the order they were done.
    undone: Locked<Vec<u64>>,
    /// The records a mirror has logged and not applied.
    unapplied: Locked<mirror::Unapplied>,
    prepared: prepared::Held,
    /// Whether the program answers others; see `Store::serves()`.
    serving: Word<bool>,
    /// Whether writes are refused, as they are in a peer's `run()`; see `Store::reading()`.
    reading: Word<bool>,
    /// The checkpoint that runs.
    checkpointing: Locked<Option<(checkpoint::Checkpoint, checkpoint::Doing)>>,
    /// Whether a table is being declared, which no checkpoint is begun in, as the pages it
    /// takes are in neither `tables` nor `kept` alone.
    declaring: Word<bool>,
    sharing: Sharing,
    /// How many times `adopt()` took a base.
    adopted: Word<u64>,
}

/// Commits that wait for listeners; see `Store::queue`.
type Queue = VecDeque<(Arc<log::Tx>, Option<usize>)>;

impl std::ops::Deref for Store {
    type Target = Core;

    fn deref(&self) -> &Core {
        &self.core
    }
}

/// A function that converts a row, as an object, to the next version or back; see
/// `family` in the glossary.
pub type Convert = Arc<dyn Fn(Value<'static>) -> Result<Value<'static>> + Send + Sync>;

/// A version of a table, with `up`, which converts a row of the version before it to
/// this one, and `down`, which converts back.
#[derive(Clone)]
struct Version {
    table: Arc<Table>,
    up: Option<Convert>,
    down: Option<Convert>,
}

/// A handler of commits, which `on_commit()` or `follow()` adds.
#[derive(Clone)]
struct Listener {
    id: usize,
    /// The named reader it is, if it is one.
    reader: Option<String>,
    handle: Handler,
}

/// What a listener runs for each commit.
pub type Handler = Arc<dyn Fn(&log::Tx) -> Result<()> + Send + Sync>;

/// What a store that archives its log runs for each closed segment, in order; see
/// `Store::archive()`.
pub type Archiver = Arc<dyn Fn(&log::Described) -> Result<()> + Send + Sync>;

/// The reader whose position is the last LSN of the segments archived; see
/// `Log::archived`. A user's reader cannot have a name that starts with `:`, as
/// hawk's are: this one, and `:schedule:<name>`, whose position is the time of the
/// schedule's last run, in microseconds since 1970; see `Store::schedule()`.
pub const ARCHIVED: &str = ":archive";

/// Why a write fails in `Store::reading()`.
pub const READING: &str = "run() only reads; write in transaction()";

impl Store {
    /// The store in `directory`, made if there is none, or one in memory for `None`.
    pub fn open(directory: Option<&Path>, sync: Durability) -> Result<Store> {
        Store::open_on(Arc::new(Real), directory, Options::new(sync))
    }

    /// The store in `directory` of `disk`, as `open()` gives it, opened as `options`
    /// says.
    ///
    /// A store opened read-only takes no lock, so another process may be writing it.
    /// It is the store as of its manifest and the whole records of its log when it
    /// opens. It refuses writes, and changes no file. A compaction that removes the
    /// data file it would read makes it read the new manifest, a few times over.
    pub fn open_on(disk: Arc<dyn Disk>, directory: Option<&Path>, options: Options) -> Result<Store> {
        if !options.read_only {
            return Store::opened(disk, directory, options);
        }
        let Some(directory) = directory else {
            bail!("a store in memory is read-only only to the program that has it");
        };
        let mut tries = 0;
        loop {
            match Store::opened(disk.clone(), Some(directory), options) {
                Err(_) if tries < 5 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }

    /// A store with no files and no tables.
    fn empty(options: Options, called: &str) -> Store {
        Store::of(Arc::new(Core {
            files: None,
            sync: options.sync,
            options,
            id: Locked::new(new_id()),
            time: Word::new(0),
            warned: Word::new(false),
            kept: Locked::default(),
            catalog: Locked::default(),
            pending: Locked::default(),
            lsn: Word::new(0),
            readers: Locked::default(),
            unsaved: Locked::default(),
            followed: Locked::default(),
            feeds: Locked::default(),
            unarchived: Word::new(0),
            standing: Locked::new(mirror::Standing::FIRST),
            terms: Locked::default(),
            unconfirmed: Locked::default(),
            undone: Locked::default(),
            unapplied: Locked::default(),
            prepared: Arc::default(),
            serving: Word::new(false),
            reading: Word::new(false),
            checkpointing: Locked::default(),
            declaring: Word::new(false),
            sharing: Sharing::new(called.to_string()),
            adopted: Word::new(0),
        }))
    }

    /// The store of `core` as a Lua that has not declared a table has it.
    fn of(core: Arc<Core>) -> Store {
        Store {
            core,
            tables: Locked::default(),
            columns: Locked::default(),
            transaction: Locked::new(None),
            listeners: Locked::default(),
            queue: Arc::default(),
            running: Locked::new(None),
            dispatching: Word::new(false),
            listened: Word::new(0),
            archiver: Locked::new(None),
            schedules: Locked::default(),
            scheduling: Word::new(false),
            versions: Locked::default(),
            families: Locked::default(),
            whole: Locked::default(),
            bare: Locked::default(),
            refusing: Word::new(None),
            lua: cache::number(),
            view: Locked::default(),
            turns: Word::new(0),
            told: Locked::default(),
            foreign: Locked::default(),
            holding: Locked::default(),
            late: Word::new(None),
            sought: Word::new(false),
        }
    }

    /// The core of a store that is being opened, which no other Lua has yet.
    fn alone(&mut self) -> &mut Core {
        Arc::get_mut(&mut self.core).expect("a store that is being opened is not shared")
    }

    fn opened(disk: Arc<dyn Disk>, directory: Option<&Path>, options: Options) -> Result<Store> {
        let called = directory.map_or("a store in memory".to_string(), |directory| {
            directory.display().to_string()
        });
        let mut store = Store::empty(options, &called);
        let Some(directory) = directory else {
            let directory = cache::directory().join(format!("hawk-store-{}-{}", std::process::id(), cache::number()));
            disk.create_dir_all(&directory)
                .with_context(|| format!("cannot make {}", directory.display()))?;
            let file = disk.open(&directory.join("data.0"))?;
            let log = match options.logged {
                true => {
                    let memory: Arc<dyn Disk> = Arc::new(disk::Memory::default());
                    let settings = options.log;
                    let (log, _) = Log::open(memory, Path::new("/log"), store.id.get(), settings, 0)?;
                    Some(Locked::new(log))
                }
                false => None,
            };
            store.alone().files = Some(Arc::new(Files {
                disk,
                directory,
                memory: true,
                read_only: false,
                data: Locked::new(("data.0".to_string(), file)),
                log,
                old: Locked::default(),
                lock: Locked::default(),
            }));
            return Ok(store);
        };
        if !options.logged {
            bail!(
                "{}: a store on disk keeps a log, so log = false is for store() in memory",
                directory.display()
            );
        }
        let manifest = directory.join("manifest");
        let lock = match options.read_only {
            true if !disk.exists(&manifest) => bail!("{} holds no store", directory.display()),
            true => None,
            false => {
                disk.create_dir_all(directory)
                    .with_context(|| format!("cannot make {}", directory.display()))?;
                let lock = disk
                    .lock(&directory.join("lock"))
                    .map_err(|_| anyhow!("{} is open in another process", directory.display()))?;
                Some(lock)
            }
        };
        if !options.read_only {
            mirror::swap(&*disk, directory)?;
            let standing = mirror::Standing::read(&*disk, directory)?;
            if standing.mirror && !options.mirror {
                bail!(
                    "{} is a mirror; open it with mirror(), or promote it first",
                    directory.display()
                );
            }
            store.standing.set(mirror::Standing {
                mirror: options.mirror,
                ..standing
            });
        }
        let mut data = "data.0".to_string();
        let made = disk.exists(&manifest);
        if made {
            let bytes = disk.read(&manifest)?;
            let manifested = manifested(&bytes).with_context(|| format!("cannot read {}", manifest.display()))?;
            store.lsn.set(manifested.lsn);
            store.id.set(manifested.id);
            store.time.set(manifested.time);
            data = manifested.data;
            *store.kept.borrow_mut() = manifested.kept;
            *store.catalog.borrow_mut() = manifested.catalog;
            *store.readers.borrow_mut() = manifested.readers;
            *store.terms.borrow_mut() = manifested.terms;
            *store.prepared.borrow_mut() = manifested.prepared;
        }
        if options.read_only && !disk.exists(&directory.join(&data)) {
            bail!("{}: {data} is gone, as a compaction replaced it", directory.display());
        }
        let file = disk.open(&directory.join(&data))?;
        let open = match options.read_only {
            true => Log::open_read_only,
            false => Log::open,
        };
        let (log, records) = open(
            disk.clone(),
            &directory.join("log"),
            store.id.get(),
            options.log,
            store.lsn.get(),
        )?;
        // NOTE: a file whose name is not synced may be lost in a crash with all that
        // was synced in it, so the names of a new store's directory and files are synced
        // before a commit is acknowledged.
        if !options.read_only {
            let parent = directory.parent().filter(|parent| !parent.as_os_str().is_empty());
            disk.sync_dir(parent.unwrap_or(Path::new(".")))?;
            disk.sync_dir(directory)?;
        }
        // The commits after this one may not have been confirmed.
        let confirmed = records
            .iter()
            .map(|record| record.confirmed)
            .fold(store.lsn.get(), u64::max);
        for record in records {
            if store.is_mirror() && record.lsn > confirmed {
                store.unapplied.borrow_mut().push_back(record);
                continue;
            }
            store.in_term(record.term, record.lsn);
            store.lsn.set(record.lsn);
            store.time.set(store.time.get().max(record.at));
            for op in record.ops {
                store.replay(op).with_context(|| {
                    format!(
                        "{}: the record of LSN {} cannot be replayed",
                        directory.display(),
                        record.lsn
                    )
                })?;
            }
        }
        if let Some(ahead) = options.ahead {
            let now = now();
            if store.time.get() > now + ahead {
                let time = |at: i64| {
                    jiff::Timestamp::from_microsecond(at)
                        .map(|at| at.to_string())
                        .unwrap_or_default()
                };
                bail!(
                    "{}: the last commit was at {}, ahead of the clock, which gives {}. Commits would take its time until the clock caught up. If the clock is right, open the store with clock = {{ ahead = \"any\" }}",
                    directory.display(),
                    time(store.time.get()),
                    time(now)
                );
            }
        }
        let files = Arc::new(Files {
            disk,
            directory: directory.to_path_buf(),
            memory: false,
            read_only: options.read_only,
            data: Locked::new((data, file)),
            log: Some(Locked::new(log)),
            old: Locked::default(),
            lock: Locked::new(lock),
        });
        // A new store's manifest holds its id, which its segments must match.
        if !made {
            let none = |_: checkpoint::Named<'_>, _| unreachable!("a new store has no pages");
            let manifest = store.manifest(&files.data.borrow().0, &BTreeMap::new(), none);
            checkpoint::write_manifest(&*files.disk, directory, &manifest)?;
        }
        if let (true, Some(log)) = (options.log.archive, &files.log) {
            log.borrow_mut().archived = Some(store.reader(ARCHIVED).unwrap_or(0));
        }
        store.alone().files = Some(files);
        if !store.is_mirror() && !options.read_only {
            store.reopened(confirmed)?;
        }
        Ok(store)
    }

    /// The tables by the ids their rows are logged with.
    fn named(&self) -> log::Catalog {
        let catalog = self.catalog.borrow();
        catalog
            .iter()
            .map(|(name, known)| (known.id, known.entry(name)))
            .collect()
    }

    /// Takes `op`, from a record of the log, into the catalog or into `pending`.
    fn replay(&self, op: Op) -> Result<()> {
        let named = |id: u64| {
            self.catalog
                .borrow()
                .iter()
                .find(|(_, known)| known.id == id)
                .map(|(name, known)| (name.clone(), known.clone()))
                .ok_or_else(|| anyhow!("no record names the table {id}"))
        };
        let (name, change) = match op {
            Op::Table { id, table } => {
                let was = self.catalog.borrow().get(&table.name).cloned();
                let mut migrated = was.as_ref().map_or(0, |was| was.migrated);
                // A migration's rows follow it in the log, so those the manifest holds
                // and those replayed before it are the table it replaced.
                if was.is_some_and(|was| was.id != id) {
                    migrated = self.lsn.get();
                    let prefix = format!("{}\0", table.name);
                    self.kept
                        .borrow_mut()
                        .retain(|kept, _| *kept != table.name && !kept.starts_with(&prefix));
                    self.pending.borrow_mut().remove(&table.name);
                }
                let known = Known {
                    id,
                    fields: table.fields,
                    key: table.key,
                    shape: table.shape,
                    migrated,
                };
                self.catalog.borrow_mut().insert(table.name, known);
                return Ok(());
            }
            Op::Drop { id } => {
                let (name, _) = named(id)?;
                self.forget(&name);
                return Ok(());
            }
            Op::Put { id, values, .. } => {
                let (name, Known { fields, .. }) = named(id)?;
                if values.len() != fields.len() {
                    bail!(
                        "a row of {name} has {} values for {} fields",
                        values.len(),
                        fields.len()
                    );
                }
                let row: Vec<_> = fields.into_iter().zip(values).collect();
                (name, Change::Put(Value::Object(row.into())))
            }
            Op::Delete { id, key, .. } => {
                let (name, known) = named(id)?;
                if key.len() != known.key.len() {
                    bail!(
                        "a key of {name} has {} values for {} fields",
                        key.len(),
                        known.key.len()
                    );
                }
                let key: Vec<_> = known.key.into_iter().zip(key).collect();
                (name, Change::Delete(Value::Object(key.into())))
            }
            Op::Reader { name, lsn, .. } => {
                self.readers.borrow_mut().insert(name, lsn);
                return Ok(());
            }
            Op::Prepare(prepared) => {
                let mut held = self.prepared.borrow_mut();
                held.insert(prepared.id.clone(), Arc::new(*prepared));
                return Ok(());
            }
            Op::Ended { id } => {
                self.prepared.borrow_mut().remove(&id);
                return Ok(());
            }
            Op::Columns { .. } => return Ok(()),
            Op::Row { .. } | Op::Remove { .. } => unreachable!("a record read from the log holds no `Row` or `Remove`"),
        };
        self.pending.borrow_mut().entry(name).or_default().push(change);
        Ok(())
    }

    /// Declares the table `name` with `schema`, whose rows are those stored, changed by
    /// the log. Stored rows whose fields differ from the schema's are filled in by it
    /// again; a field the schema lacks fails.
    pub fn table(&self, name: &str, schema: Arc<Schema>) -> Result<Arc<Table>> {
        self.declare(name, schema, false)
    }

    /// Declares the table `name`, as `table()` does. A schema that changes what its
    /// stored rows mean, as `shape::compare()` refuses, fails unless `migrate` is set,
    /// which migrates the table: its rows are converted to `schema` and logged under a
    /// new id, and `at()` cannot reach back before it. A change that stored rows may
    /// not fit applies once every stored row passes `schema`. A field added with a
    /// default or generated is filled in every stored row, which the log does not hold.
    pub fn declare(&self, name: &str, schema: Arc<Schema>, migrate: bool) -> Result<Arc<Table>> {
        if name.contains('@') {
            bail!("{name:?}: a table's name has no @ in it, which names its versions");
        }
        self.version(name, schema, 1, None, None, &[], migrate, &[])
    }

    /// Declares version `version` of the table `name`, whose rows are stored apart
    /// from the other versions', as the table `name@version` past the first; see
    /// `family` in the glossary. Version 1 is `declare()`. A later version needs the
    /// one before it declared, and takes its indexes whose fields it has with the same
    /// kinds, but those named in `dropped`. `prints` has the fingerprints of `up` and
    /// `down`; see `schema::Callback`.
    #[allow(clippy::too_many_arguments)]
    pub fn version(
        &self,
        name: &str,
        schema: Arc<Schema>,
        version: u32,
        up: Option<Convert>,
        down: Option<Convert>,
        dropped: &[String],
        migrate: bool,
        prints: &[(String, Option<u128>)],
    ) -> Result<Arc<Table>> {
        let _turn = self.turn()?;
        let lowest = self.stored_versions(name).first().copied();
        if let Some(lowest) = lowest.filter(|lowest| version < *lowest) {
            bail!("{name}: version {version} is upgraded into version {lowest}");
        }
        let (table, previous) = match version {
            0 => bail!("{name}: versions count from 1"),
            1 if up.is_some() || down.is_some() => bail!("{name}: version 1 has no up or down"),
            1 => (name.to_string(), None),
            _ => {
                let previous = self
                    .versions
                    .borrow()
                    .get(name)
                    .and_then(|versions| versions.get(&(version - 1)))
                    .map(|previous| previous.table.clone());
                match previous {
                    Some(previous) => (format!("{name}@{version}"), Some(previous)),
                    // The lowest version the store holds, once those below are upgraded.
                    None if lowest == Some(version) => (format!("{name}@{version}"), None),
                    None => bail!("{name}: version {version} needs version {} declared first", version - 1),
                }
            }
        };
        let schema = match previous {
            Some(previous) => carried(&previous.schema, schema, dropped).with_context(|| table.clone())?,
            None => schema,
        };
        let declared = self.declared_as(&table, schema, migrate, prints)?;
        let shared: Vec<_> = self
            .versions
            .borrow()
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(other, _)| **other != version)
            .map(|(_, other)| other.table.clone())
            .collect();
        for other in &shared {
            let fresh =
                |pair: &(usize, usize)| declared.indexes[pair.0].fresh.get() || other.indexes[pair.1].fresh.get();
            if shared_unique(&declared, other).iter().any(fresh) {
                declared.taken_across(other).with_context(|| table.clone())?;
            }
        }
        let mut versions = self.versions.borrow_mut();
        versions.entry(name.to_string()).or_default().insert(
            version,
            Version {
                table: declared.clone(),
                up,
                down,
            },
        );
        self.families.borrow_mut().insert(table, (name.to_string(), version));
        Ok(declared)
    }

    fn declared_as(
        &self,
        name: &str,
        schema: Arc<Schema>,
        migrate: bool,
        prints: &[(String, Option<u128>)],
    ) -> Result<Arc<Table>> {
        self.landed();
        let outer = self.declaring.replace(true);
        let declared = self.declared_in(name, schema, migrate, prints);
        self.declaring.set(outer);
        declared
    }

    /// Declares the table, while no checkpoint runs.
    fn declared_in(
        &self,
        name: &str,
        mut schema: Arc<Schema>,
        migrate: bool,
        prints: &[(String, Option<u128>)],
    ) -> Result<Arc<Table>> {
        if schema.key.is_empty() {
            bail!("{name}: a table's schema has a key, e.g. schema({{ ... }}, {{ key = \"id\" }})");
        }
        if name.contains('\0') {
            bail!("{name:?}: a table's name has no NUL in it");
        }
        let bare = match self.bare.borrow().contains(name) {
            true => self.tables.borrow().get(name).cloned(),
            false => None,
        };
        if bare.is_none() && self.tables.borrow().contains_key(name) || self.columns.borrow().contains_key(name) {
            bail!("{name}: the table is declared already");
        }
        if self.catalog.borrow().contains_key(&columns::parts_of(name)) || self.live_columns(name).is_some() {
            bail!("{name}: the store holds a column table of this name");
        }
        let known = self.catalog.borrow().get(name).cloned();
        let stored: Option<serde_json::Value> = match &known {
            Some(known) => Some(
                serde_json::from_str(&known.shape).with_context(|| format!("{name}: the stored schema is damaged"))?,
            ),
            None => None,
        };
        schema = self.divided(name, schema, stored.as_ref())?;
        if let Some(partition) = &schema.partition {
            self.divide_turn(partition.count);
        }
        let declaration = match self.options.shared {
            true => Some(Arc::new(Declaration::of(&schema, None, prints))),
            false => None,
        };
        let live = match &declaration {
            Some(declaration) => self.shares(name, declaration, &mut schema)?,
            None => false,
        };
        let declared = shape::of(&schema);
        let difference = stored
            .as_ref()
            .map(|stored| shape::compare(stored, &declared))
            .unwrap_or_default();
        if self.is_mirror() && (known.is_none() || !difference.is_empty()) {
            bail!("{name}: the primary has no table with this schema, and a mirror has the primary's tables alone");
        }
        let rewritten = !difference.refused.is_empty()
            || !difference.added.is_empty()
            || !difference.filled.is_empty()
            || difference.divided;
        // A bare table's pages are the declared one's, unless its rows have to be rewritten.
        let bare = match bare {
            Some(_) if rewritten => {
                self.settled();
                if !self.unconfirmed.borrow().is_empty() {
                    bail!(
                        "{name}: the schema cannot change while the store has commits that mirrors have not confirmed"
                    );
                }
                self.retire(name)?;
                None
            }
            bare => bare,
        };
        let migrating = !difference.refused.is_empty();
        if migrating && !migrate {
            bail!(
                "{name}: the schema does not fit the rows stored: {}. Declare it with {{ migrate = true }} to convert the rows, which ends the table's history",
                difference.refused.join(", ")
            );
        }
        let schema = match (&stored, migrating) {
            (Some(stored), false) => {
                let names = shape::ordered(stored, &schema);
                ordered(schema, &names)
            }
            _ => schema,
        };
        let shape = match (&stored, migrating) {
            (Some(_), false) => shape::of(&schema).to_string(),
            _ => declared.to_string(),
        };
        let fields: Vec<String> = schema.fields.iter().map(|(field, _)| field.clone()).collect();
        let id = match &known {
            Some(known) if !migrating => known.id,
            _ => self.catalog.borrow().values().map(|known| known.id).max().unwrap_or(0) + 1,
        };
        let made = match &bare {
            Some(bare) => bare.made,
            None => cache::number(),
        };
        let table = Arc::new(Table::new(name, id, schema.clone(), declaration, made));
        // What the store holds for the table is taken from it only once the table is
        // declared, so that a declaration that fails loses none of it.
        // NOTE: the store checkpoints as it is dropped, and a manifest names only the
        // tables declared and those held for later.
        let prefix = format!("{name}\0");
        let kept = self.kept.borrow();
        // The trees stored for the table. Indexes that the schema no longer has are dropped
        // with the rest, and their pages with the next compaction.
        let stored_trees: BTreeMap<String, Kept> = kept
            .range::<String, _>(name.to_string()..)
            .take_while(|(known, _)| known.starts_with(name))
            .filter(|(known, _)| *known == name || known.starts_with(&prefix))
            .map(|(known, pages)| (known.clone(), pages.clone()))
            .collect();
        drop(kept);
        let mut stored_rows = stored_trees.iter().filter(|(tree, _)| parts::is_rows(name, tree));
        let rows: Option<Kept> = stored_rows.next().map(|(_, first)| {
            let mut rows = first.clone();
            stored_rows.for_each(|(_, more)| rows.pages.extend(more.pages.iter().cloned()));
            rows
        });
        let pending = self.pending.borrow().get(name).cloned().unwrap_or_default();
        // The rows of a table being migrated, by their stored key.
        let mut moving: BTreeMap<Vec<u8>, Value<'static>> = BTreeMap::new();
        if migrating {
            let known = known.as_ref().expect("a migrated table is known");
            let old_key = |row: &Value<'_>| -> Result<Vec<u8>> {
                let mut key = Vec::new();
                for field in &known.key {
                    codec::indexed(&mut key, &row.borrowed().field(field).unwrap_or(Value::Null))?;
                }
                Ok(key)
            };
            if let Some(rows) = &rows {
                for row in self.stored_rows(&rows.pages, &rows.fields)? {
                    moving.insert(old_key(&row)?, row);
                }
            }
            for change in pending.iter().cloned() {
                match change {
                    Change::Put(row) => moving.insert(old_key(&row)?, row),
                    Change::Delete(key) => moving.remove(&old_key(&key)?),
                };
            }
        } else {
            if let Some(bare) = &bare {
                let set = |tree: &Tree, held: &Tree| *tree.pages.borrow_mut() = held.pages.borrow().clone();
                for (part, held) in table.parts.iter().zip(&bare.parts) {
                    set(&part.rows, &held.rows);
                }
                for (at, indexed) in table.indexes.iter().enumerate() {
                    let held = bare.indexes.iter().position(|held| held.index == indexed.index);
                    if let Some(held) = held.filter(|held| bare.indexes[*held].built.get()) {
                        for (part, bare) in table.parts.iter().zip(&bare.parts) {
                            set(&part.indexes[at], &bare.indexes[held]);
                        }
                        indexed.built.set(true);
                    }
                }
            }
            if let Some(rows) = &rows {
                let loaded = table.load_rows(&stored_trees, &self.data());
                if !loaded || !fields.starts_with(&rows.fields) || !difference.filled.is_empty() {
                    // Every row is put again, which fills in each index.
                    self.rewrite(&table, rows)?;
                    table.indexes.iter().for_each(|indexed| {
                        indexed.built.set(true);
                        indexed.fresh.set(true);
                    });
                }
            }
            for at in 0..table.indexes.len() {
                if !table.indexes[at].built.get() {
                    table.load_index(at, &stored_trees, &self.data());
                }
            }
            for change in pending {
                match change {
                    Change::Put(row) => {
                        let row = self.filled(&table, &row)?;
                        let key = table.key(&row)?;
                        table.put(key.clone(), entry(&key, &row), Put::Replay)?;
                    }
                    Change::Delete(key) => {
                        let key = table
                            .key_of(|at| key.borrowed().field(&table.schema.fields[at].0).unwrap_or(Value::Null))?;
                        table.remove(&key)?;
                    }
                }
            }
        }
        for (at, indexed) in table.indexes.iter().enumerate() {
            if !indexed.built.get() {
                table.build(at).with_context(|| name.to_string())?;
                indexed.built.set(true);
                indexed.fresh.set(true);
            }
        }
        if !difference.tightened.is_empty() {
            self.fits(&table, &difference.tightened)?;
        }
        // The rows that follow are logged with the schema's fields. The catalog takes
        // them before the commit, as the commit may checkpoint, which empties the log.
        let key = schema.key.clone();
        let changed = !self.is_mirror()
            && known
                .as_ref()
                .is_none_or(|known| known.fields != fields || known.key != key || known.shape != shape);
        if changed {
            if let Some(known) = &known {
                self.unheld(known.id)?;
            }
            let now = Known {
                id,
                fields,
                key,
                shape,
                migrated: known.as_ref().map_or(0, |known| known.migrated),
            };
            let op = Op::Table {
                id,
                table: now.entry(name),
            };
            self.catalog.borrow_mut().insert(name.to_string(), now);
            let committed = match migrating {
                true => self.moved(&table, op, moving),
                false => {
                    let mut ops = vec![op];
                    // A mirror cannot call a default, which is a function of the program.
                    if self.keeps_log() && !difference.filled.is_empty() {
                        table.scan(|_, row| {
                            ops.push(Op::Put {
                                id,
                                values: row.iter().map(Value::owned).collect(),
                                before: Before::Unlogged,
                            });
                            Ok(true)
                        })?;
                    }
                    self.commit(ops, &mut Vec::new(), None, None)
                }
            };
            if let Err(error) = committed {
                let mut catalog = self.catalog.borrow_mut();
                match known {
                    Some(known) => catalog.insert(name.to_string(), known),
                    None => catalog.remove(name),
                };
                return Err(error);
            }
            if migrating {
                let lsn = self.lsn.get();
                if let Some(known) = self.catalog.borrow_mut().get_mut(name) {
                    known.migrated = lsn;
                }
            }
        }
        if !live {
            self.serials(&table)?;
        }
        let mut kept = self.kept.borrow_mut();
        for known in stored_trees.keys() {
            kept.remove(known);
        }
        self.pending.borrow_mut().remove(name);
        if let Some(bare) = bare {
            bare.retired.set(true);
            self.bare.borrow_mut().remove(name);
        }
        self.tables.borrow_mut().insert(name.to_string(), table.clone());
        Ok(table)
    }

    /// Commits `op`, the `Table` op of `table` migrated, with `rows`, its rows as they
    /// were stored, converted by its schema, in one transaction.
    fn moved(&self, table: &Arc<Table>, op: Op, rows: BTreeMap<Vec<u8>, Value<'static>>) -> Result<()> {
        self.transaction(|| {
            if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
                transaction.ops.push(op);
            }
            for row in rows.into_values() {
                let filled = self.filled(table, &row).with_context(|| {
                    format!("{}: a row cannot be migrated, {}", table.name, crate::json::text(&row))
                })?;
                self.put(table, filled, Put::Insert)?;
            }
            Ok(())
        })
    }

    /// Fails unless every row of `table` passes its schema, naming a few that do not,
    /// as after the changes `tightened`.
    fn fits(&self, table: &Table, tightened: &[String]) -> Result<()> {
        let (mut failed, mut examples) = (0usize, Vec::new());
        table.scan(|_, values| {
            let row: Vec<_> = table
                .schema
                .fields
                .iter()
                .map(|(name, _)| name.clone())
                .zip(values.iter().map(Value::owned))
                .collect();
            let row = Value::Object(row.into());
            if let Err(error) = self.filled(table, &row) {
                failed += 1;
                if examples.len() < 3 {
                    examples.push(format!("{}: {error:#}", crate::json::text(&row)));
                }
            }
            Ok(true)
        })?;
        if failed > 0 {
            bail!(
                "{}: {} stored rows do not fit the schema, where {}: {}",
                table.name,
                failed,
                tightened.join(", "),
                examples.join("; ")
            );
        }
        Ok(())
    }

    /// The rows stored in `pages` with `fields`, as objects.
    fn stored_rows(&self, pages: &[(Vec<u8>, Place)], fields: &[String]) -> Result<Vec<Value<'static>>> {
        let mut rows = Vec::new();
        let files = self.files.as_ref().expect("stored pages have files");
        for (_, place) in pages {
            let page = Page::parsed(read(&*files.data.borrow().1, *place)?)?;
            for at in 0..page.len() {
                let mut reader = Reader::new(page.entry(at));
                reader.bytes()?;
                let width = reader.count()?;
                let mut object = Vec::with_capacity(width);
                for name in fields.iter().take(width) {
                    object.push((name.clone(), reader.value()?));
                }
                rows.push(Value::Object(object.into()));
            }
        }
        Ok(rows)
    }

    /// The data file of a store that has files.
    fn data(&self) -> Arc<dyn Handle> {
        let files = self.files.as_ref().expect("stored pages have files");
        let data = files.data.borrow().1.clone();
        data
    }

    /// Puts the rows stored as `stored` in place of those of `table`, as its schema fills them.
    fn rewrite(&self, table: &Table, stored: &Kept) -> Result<()> {
        let rows = self.stored_rows(&stored.pages, &stored.fields)?;
        for part in &table.parts {
            *part.rows.pages.borrow_mut() = Pages::default();
        }
        for row in rows {
            let row = self.filled(table, &row)?;
            let key = table.key(&row)?;
            table.put(key.clone(), entry(&key, &row), Put::Upsert)?;
        }
        Ok(())
    }

    /// `object`, a stored row, as a row of `table`, filled in and checked by its
    /// schema. Its generated fields are computed again.
    fn filled(&self, table: &Table, object: &Value<'_>) -> Result<Row> {
        let fields: &[(String, Value<'static>)] = match object {
            Value::Object(fields) => fields,
            _ => bail!("{}: a stored row is not an object", table.name),
        };
        let values = table
            .schema
            .fields
            .iter()
            .map(|(name, kind)| {
                let value = fields
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(_, value)| value.borrowed());
                value.filter(|_| kind.generated.is_none())
            })
            .collect();
        let mut problems: Vec<Problem> = fields
            .iter()
            .filter(|(name, _)| !table.schema.fields.iter().any(|(field, _)| field == name))
            .map(|(name, _)| Problem {
                row: None,
                field: name.clone(),
                message: "is stored, and not in the schema".to_string(),
            })
            .collect();
        let row = table.schema.fill(values, "", &mut problems);
        match (row, problems.first()) {
            (Some(row), None) => Ok(row.into_iter().map(|(_, value)| value).collect()),
            (_, Some(problem)) => bail!("{}: {problem}", table.name),
            (None, None) => bail!("{}: a stored row does not fit the schema", table.name),
        }
    }

    /// Starts each serial field of `table` after the largest value stored.
    fn serials(&self, table: &Table) -> Result<()> {
        for (position, (_, kind)) in table.schema.fields.iter().enumerate() {
            let Some(Fill::Serial(next)) = &kind.default else {
                continue;
            };
            let mut largest = 0;
            table.scan(|_, row| {
                if let Value::Int(value) = row[position] {
                    largest = largest.max(value);
                }
                Ok(true)
            })?;
            next.fetch_max(largest + 1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Puts `row` into `table` as `put` says, as a commit of its own or as part of the
    /// transaction running. A serial field's sequence goes on after the value `row`
    /// gives it.
    ///
    /// A put to a version of a table removes the row with its key from the other
    /// versions, so that a key is in one version at most, and an insert fails if one
    /// has it; see `family` in the glossary.
    pub fn put(&self, table: &Arc<Table>, row: Row, put: Put) -> Result<()> {
        let _turn = self.turn_for(table, std::slice::from_ref(&row))?;
        self.writable()?;
        self.whole(table)?;
        if self.is_bare(table) {
            bail!("the program has not declared the table with its schema, which a write is checked by");
        }
        let others = self.others(table);
        if others.is_empty() {
            return self.put_in(table, row, put);
        }
        self.transaction(|| {
            let mut put = put;
            let mut moved = false;
            for (version, other) in &others {
                let Some(key) = self.key_in(table, *version, other, &row)? else {
                    continue;
                };
                if other.get(&key)?.is_none() {
                    continue;
                }
                if put == Put::Insert {
                    bail!("a row has this key");
                }
                moved |= self.delete_in(other, key)?;
            }
            if put != Put::Replay {
                for (_, other) in &others {
                    table.taken_in(other, &row)?;
                }
            }
            if moved && put == Put::Update && table.get(&table.key(&row)?)?.is_none() {
                put = Put::Upsert;
            }
            self.put_in(table, row, put)
        })
    }

    fn put_in(&self, table: &Arc<Table>, row: Row, put: Put) -> Result<()> {
        let key = table.key(&row)?;
        let old = table.put(key.clone(), entry(&key, &row), put)?;
        for ((_, kind), value) in table.schema.fields.iter().zip(row.iter()) {
            if let (Some(Fill::Serial(next)), Value::Int(value)) = (&kind.default, value) {
                next.fetch_max(value + 1, Ordering::Relaxed);
            }
        }
        let op = Op::Row {
            table: table.clone(),
            row,
            before: Before::Unlogged,
        };
        self.changed(table, key, old, op)
    }

    /// Removes the row of `table` whose key is `key`, and gives whether there was one.
    /// It is removed from the versions whose key is the same too; see `family` in the
    /// glossary.
    pub fn delete(&self, table: &Arc<Table>, key: Vec<u8>) -> Result<bool> {
        let _turn = self.turn_on(table, std::slice::from_ref(&key))?;
        self.writable()?;
        self.whole(table)?;
        let others = self.same_keys(table);
        if others.is_empty() {
            return self.delete_in(table, key);
        }
        self.transaction(|| {
            let mut deleted = self.delete_in(table, key.clone())?;
            for other in &others {
                deleted |= self.delete_in(other, key.clone())?;
            }
            Ok(deleted)
        })
    }

    fn delete_in(&self, table: &Arc<Table>, key: Vec<u8>) -> Result<bool> {
        let Some(old) = table.remove(&key)? else {
            return Ok(false);
        };
        let op = Op::Remove {
            table: table.clone(),
            key: key.clone(),
        };
        self.changed(table, key, Some(old), op)?;
        Ok(true)
    }

    /// Removes the rows of `table` whose keys are in `keys`, and gives how many there
    /// were. Keys in key order, as a scan gives them, are removed a page at a time.
    /// Outside a transaction each is its own commit.
    pub fn delete_sorted(&self, table: &Arc<Table>, mut keys: Vec<Vec<u8>>) -> Result<usize> {
        let _turn = self.turn_on(table, &keys)?;
        self.writable()?;
        self.whole(table)?;
        if !keys.is_sorted() {
            keys.sort();
        }
        if self.transaction.borrow().is_none() {
            let mut deleted = 0;
            for key in keys {
                deleted += self.delete(table, key)? as usize;
            }
            return Ok(deleted);
        }
        let mut count = 0;
        for table in std::iter::once(table.clone()).chain(self.same_keys(table)) {
            let removed = table.remove_sorted(&keys)?;
            count += removed.len();
            for (key, old) in removed {
                let op = Op::Remove {
                    table: table.clone(),
                    key: key.clone(),
                };
                self.changed(&table, key, Some(old), op)?;
            }
        }
        Ok(count)
    }

    /// The row of `table` whose key is `key`, or else that of a version whose key is
    /// the same, converted to `table`'s; see `family` in the glossary.
    pub fn get(&self, table: &Arc<Table>, key: &[u8]) -> Result<Option<Row>> {
        self.reads_row(table, key)?;
        self.whole(table)?;
        if let Some(row) = table.get(key)? {
            return Ok(Some(row));
        }
        let family = self.families.borrow().get(&table.name).cloned();
        let Some((family, version)) = family else {
            return Ok(None);
        };
        for (other, found) in self.others(table) {
            if !same_key(table, &found) {
                continue;
            }
            let Some(row) = found.get(key)? else {
                continue;
            };
            if let Some(converted) = self.converted(&family, other, version, object(&found, &row))? {
                return self.filled(table, &converted).map(Some);
            }
        }
        Ok(None)
    }

    /// Whether `table` is a version of a table that has others declared. Fails as
    /// `whole()` does, before a read.
    pub fn versioned(&self, table: &Table) -> Result<bool> {
        self.refresh();
        self.whole(table)?;
        Ok(!self.others(table).is_empty())
    }

    /// The versions of `family` that the catalog holds, e.g. 2 and 3 for `people@2`
    /// and `people@3` once version 1 is upgraded.
    fn stored_versions(&self, family: &str) -> BTreeSet<u32> {
        let prefix = format!("{family}@");
        self.catalog
            .borrow()
            .keys()
            .filter_map(|name| match name == family {
                true => Some(1),
                false => name.strip_prefix(&prefix)?.parse().ok(),
            })
            .collect()
    }

    /// Fails if `table` is upgraded, or if the store holds a version of its family that
    /// the program has not declared, whose rows a read would miss and whose keys a
    /// write could repeat.
    ///
    /// NOTE: a family that passes is not checked again, as a version stored later is
    /// one the program declared.
    fn whole(&self, table: &Table) -> Result<()> {
        if table.upgraded.get() {
            bail!("the version is upgraded into the next, which holds its rows");
        }
        if table.retired.get() {
            bail!("the primary changed the table's schema, so declare the table again");
        }
        let families = self.families.borrow();
        let Some((family, _)) = families.get(&table.name) else {
            return Ok(());
        };
        if self.whole.borrow().contains(family) {
            return Ok(());
        }
        let declared: BTreeSet<u32> = self
            .versions
            .borrow()
            .get(family)
            .map(|versions| versions.keys().copied().collect())
            .unwrap_or_default();
        if let Some(missing) = self.stored_versions(family).difference(&declared).next() {
            bail!("the store holds version {missing} of {family}, which the program does not declare");
        }
        self.whole.borrow_mut().insert(family.clone());
        Ok(())
    }

    /// Upgrades the lowest version of `family` declared until only the newest is left,
    /// each step a commit of its own, and gives how many rows moved in all. A step that
    /// fails leaves those before it committed; see `upgrade()`.
    pub fn upgrade_family(&self, family: &str) -> Result<usize> {
        let _turn = self.turn()?;
        if !self.versions.borrow().contains_key(family) {
            bail!("no table of this name is declared");
        }
        let mut moved = 0;
        loop {
            let lowest = {
                let versions = self.versions.borrow();
                let declared = versions.get(family).expect("checked above");
                match declared.len() {
                    0 | 1 => return Ok(moved),
                    _ => declared.values().next().expect("a version is declared").table.clone(),
                }
            };
            moved += self.upgrade(&lowest)?;
        }
    }

    /// Moves the rows of `table`, the lowest version of its family, into the next
    /// version, each through the next's `up()`, and drops `table`, in one commit.
    /// Gives how many rows moved. From then on the program declares the next version
    /// as the lowest, without `table`; see `family` in the glossary.
    pub fn upgrade(&self, table: &Arc<Table>) -> Result<usize> {
        let _turn = self.turn()?;
        self.writable()?;
        self.whole(table)?;
        if self.transaction.borrow().is_some() {
            bail!("upgrade is a commit of its own, which no transaction holds");
        }
        let (family, at, next, up) = {
            let families = self.families.borrow();
            let (family, at) = families
                .get(&table.name)
                .cloned()
                .expect("a declared table is in a family");
            let versions = self.versions.borrow();
            let declared = versions.get(&family).expect("a family has its versions");
            let lowest = *declared.keys().next().expect("a family has a version");
            if at != lowest {
                bail!("version {at} is not the lowest declared, {lowest}, which upgrades first");
            }
            let Some((&after, next)) = declared.range(at + 1..).next() else {
                bail!("no version after {at} is declared to upgrade into");
            };
            let Some(up) = next.up.clone() else {
                bail!("version {after} has no up(), which converts the rows upgraded");
            };
            (family, at, next.table.clone(), up)
        };
        let mut rows = Vec::new();
        table.scan(|key, values| {
            rows.push((key.to_vec(), object(table, values)));
            Ok(true)
        })?;
        let count = rows.len();
        self.transaction(|| {
            for (key, row) in rows {
                let failed = || {
                    format!(
                        "a row cannot be upgraded into {}, {}",
                        next.name,
                        crate::json::text(&row)
                    )
                };
                let converted = up(row.clone()).with_context(failed)?;
                let filled = self.filled(&next, &converted).with_context(failed)?;
                self.delete_in(table, key)?;
                self.put(&next, filled, Put::Insert).with_context(failed)?;
            }
            if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
                transaction.ops.push(Op::Drop { id: table.id });
            }
            Ok(())
        })?;
        table.upgraded.set(true);
        if let Some(versions) = self.versions.borrow_mut().get_mut(&family) {
            versions.remove(&at);
        }
        self.families.borrow_mut().remove(&table.name);
        Ok(count)
    }

    /// Takes the table `name` out of the catalog, with its kept pages and pending
    /// changes, as a `Drop` op does.
    fn forget(&self, name: &str) {
        self.catalog.borrow_mut().remove(name);
        let prefix = format!("{name}\0");
        self.kept
            .borrow_mut()
            .retain(|kept, _| *kept != name && !kept.starts_with(&prefix));
        self.pending.borrow_mut().remove(name);
        self.tables.borrow_mut().remove(name);
    }

    /// Gives `each` the rows of `table`, and those of its other versions that convert
    /// to it, in key order, until it gives false. A row of `table` comes before one of
    /// another version with its key.
    ///
    /// NOTE: the rows are held in memory, as a conversion may give a row any key.
    pub fn versions_rows(&self, table: &Arc<Table>, each: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()> {
        self.reads(table, None)?;
        self.whole(table)?;
        let mut rows: BTreeMap<Vec<u8>, Row> = BTreeMap::new();
        table.scan(|key, values| {
            rows.insert(key.to_vec(), values.iter().map(Value::owned).collect());
            Ok(true)
        })?;
        let family = self.families.borrow().get(&table.name).cloned();
        if let Some((family, version)) = family {
            for (other, found) in self.others(table) {
                let mut objects = Vec::new();
                found.scan(|_, values| {
                    objects.push(object(&found, values));
                    Ok(true)
                })?;
                for row in objects {
                    let Some(converted) = self.converted(&family, other, version, row)? else {
                        break;
                    };
                    let row = self.filled(table, &converted)?;
                    rows.entry(table.key(&row)?).or_insert(row);
                }
            }
        }
        for row in rows.into_values() {
            if !each(row)? {
                break;
            }
        }
        Ok(())
    }

    /// The other versions declared of the table `table` is a version of.
    fn others(&self, table: &Table) -> Vec<(u32, Arc<Table>)> {
        let families = self.families.borrow();
        let Some((family, version)) = families.get(&table.name) else {
            return Vec::new();
        };
        let versions = self.versions.borrow();
        versions
            .get(family)
            .into_iter()
            .flatten()
            .filter(|(other, _)| *other != version)
            .map(|(other, found)| (*other, found.table.clone()))
            .collect()
    }

    /// The other versions of `table` whose key is the same, which hold a row by the
    /// same bytes.
    fn same_keys(&self, table: &Table) -> Vec<Arc<Table>> {
        self.others(table)
            .into_iter()
            .map(|(_, other)| other)
            .filter(|other| same_key(table, other))
            .collect()
    }

    /// The key in `other`, version `version`, of `row`, a row of `table`: its own when
    /// the key is the same, or that of `row` converted, or none if it does not convert.
    fn key_in(&self, table: &Table, version: u32, other: &Table, row: &[Value<'_>]) -> Result<Option<Vec<u8>>> {
        if same_key(table, other) {
            return table.key(row).map(Some);
        }
        let family = self.families.borrow().get(&table.name).cloned();
        let Some((family, from)) = family else {
            return Ok(None);
        };
        let Some(converted) = self.converted(&family, from, version, object(table, row))? else {
            return Ok(None);
        };
        let field = |at: usize| {
            converted
                .borrowed()
                .field(&other.schema.fields[at].0)
                .unwrap_or(Value::Null)
                .owned()
        };
        other.key_of(field).map(Some)
    }

    /// `row`, a row of version `from` of `family` as an object, converted to version
    /// `to` by each `up()` or `down()` between them, or none if one is missing.
    fn converted(&self, family: &str, from: u32, to: u32, row: Value<'static>) -> Result<Option<Value<'static>>> {
        let steps: Vec<Option<Convert>> = {
            let versions = self.versions.borrow();
            let Some(versions) = versions.get(family) else {
                return Ok(None);
            };
            match from <= to {
                true => (from + 1..=to)
                    .map(|at| versions.get(&at).and_then(|version| version.up.clone()))
                    .collect(),
                false => (to + 1..=from)
                    .rev()
                    .map(|at| versions.get(&at).and_then(|version| version.down.clone()))
                    .collect(),
            }
        };
        let mut row = row;
        for step in steps {
            let Some(step) = step else {
                return Ok(None);
            };
            row = step(row)?;
        }
        Ok(Some(row))
    }

    /// Puts each of `rows`, rows of `table` with the keys `keys`, in place of the row
    /// with its key, and fails if one has none. Keys in key order, as a scan gives
    /// them, are put a page at a time. Outside a transaction each is its own commit.
    pub fn update_sorted(&self, table: &Arc<Table>, keys: Vec<Vec<u8>>, rows: Vec<Row>) -> Result<()> {
        let _turn = self.turn_on(table, &keys)?;
        self.writable()?;
        if self.transaction.borrow().is_none() || !keys.is_sorted() || self.versioned(table)? {
            for row in rows {
                self.put(table, row, Put::Update)?;
            }
            return Ok(());
        }
        let entries: Vec<_> = keys
            .into_iter()
            .zip(&rows)
            .map(|(key, row)| {
                let entry = entry(&key, row);
                (key, entry)
            })
            .collect();
        let (old, missing) = table.replace_sorted(&entries)?;
        for (((key, _), row), old) in entries.into_iter().zip(rows).zip(old) {
            for ((_, kind), value) in table.schema.fields.iter().zip(row.iter()) {
                if let (Some(Fill::Serial(next)), Value::Int(value)) = (&kind.default, value) {
                    next.fetch_max(value + 1, Ordering::Relaxed);
                }
            }
            let op = Op::Row {
                table: table.clone(),
                row,
                before: Before::Unlogged,
            };
            self.changed(table, key, Some(old), op)?;
        }
        match missing {
            Some(_) => bail!("no row has this key"),
            None => Ok(()),
        }
    }

    /// Fails for the store of a `published::Reading`, which only the program's own store can
    /// stand in for.
    fn own(&self) -> Result<()> {
        if self.refusing.get().is_some() {
            self.refusing.set(Some(true));
            bail!("only the program's thread can do this");
        }
        Ok(())
    }

    /// Whether `own()` has failed since this was last called.
    pub fn refused(&self) -> bool {
        let refused = self.refusing.get() == Some(true);
        self.refusing.set(self.refusing.get().map(|_| false));
        refused
    }

    /// Calls `body`, in which any write fails.
    pub fn reading<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let before = self.reading.replace(true);
        let result = body();
        self.reading.set(before);
        result
    }

    /// Fails if the store is open read-only, before a write changes a table.
    fn writable(&self) -> Result<()> {
        if self.reading.get() {
            bail!(READING);
        }
        self.own()?;
        match &self.files {
            Some(files) if files.read_only => bail!("{}: the store is open read-only", files.directory.display()),
            _ => self.stands(),
        }
    }

    /// Whether the store is open read-only; see `Options::read_only`.
    pub fn read_only(&self) -> bool {
        self.files.as_ref().is_some_and(|files| files.read_only)
    }

    fn changed(&self, table: &Arc<Table>, key: Vec<u8>, old: Option<Vec<u8>>, op: Op) -> Result<()> {
        let undone = Undo::Row(table.clone(), key, old);
        let mut running = self.transaction.borrow_mut();
        if let Some(transaction) = running.as_mut() {
            transaction.ops.push(op);
            transaction.undo.push(undone);
            let spilling = self.files.as_ref().is_some_and(|files| files.memory);
            if spilling && transaction.undo.len().is_multiple_of(1024) && self.dirty() > dirty_limit() {
                drop(running);
                let _turn = self.turn()?;
                self.write_pages(false)?;
            }
            return Ok(());
        }
        drop(running);
        let mut undone = vec![undone];
        let committed = self.commit(vec![op], &mut undone, None, None);
        if committed.is_err() {
            undo(undone);
        }
        committed
    }

    /// The column table called `name`.
    pub fn column_table(&self, name: &str) -> Option<Arc<columns::Appended>> {
        self.columns.borrow().get(name).cloned()
    }

    /// The column tables the program has declared, by name.
    pub fn column_tables(&self) -> Vec<Arc<columns::Appended>> {
        self.columns.borrow().values().cloned().collect()
    }

    /// Logs the net effect of `ops` as one record, tagged `tag`, and checkpoints once
    /// the log or the dirty pages are large. `undo` holds the entry each change to a
    /// row replaced, in the order of `ops`.
    ///
    /// The record's time is the clock's, or the last commit's if the clock is behind
    /// it, so that times never go backwards. If the last commit's time is ahead of the
    /// clock by more than `BEHIND`, as after the clock is set back, the first such
    /// commit warns.
    ///
    /// The record also logs the readers' positions in `unsaved`, and, while a reader's
    /// handler runs, that the record is its own. With listeners, the commit is queued
    /// for `dispatch()`.
    ///
    /// If mirrors are to confirm the commit, `confirm` of them or as many as the store's
    /// `Confirm` says, it takes `undo` and keeps it until they have.
    fn commit(&self, ops: Vec<Op>, undo: &mut Vec<Undo>, tag: Option<String>, confirm: Option<usize>) -> Result<()> {
        let mut ops = net(ops, undo, self.options.log.keep.is_some())?;
        self.held(&ops)?;
        let portions = match self.in_portions() {
            true => Some(self.changed_portions(undo)?),
            false => None,
        };
        // The tables dropped leave the catalog once the record is logged and given to
        // the listeners, which name their deletes by it, and before a checkpoint.
        let dropped: Vec<u64> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Drop { id } => Some(*id),
                _ => None,
            })
            .collect();
        let drop_tables = || {
            let names: Vec<String> = self
                .catalog
                .borrow()
                .iter()
                .filter(|(_, known)| dropped.contains(&known.id))
                .map(|(name, _)| name.clone())
                .collect();
            names.iter().for_each(|name| self.forget(name));
        };
        let changed = ops
            .iter()
            .any(|op| matches!(op, Op::Row { .. } | Op::Put { .. } | Op::Delete { .. }));
        let running = self.running.borrow().clone();
        let readers = self.readers.borrow();
        let mut saved: Vec<(String, u64)> = Vec::new();
        // NOTE: two commits at once could log the positions in the wrong order.
        let unsaved = match portions.is_some() {
            true => BTreeSet::new(),
            false => self.unsaved.borrow().clone(),
        };
        for name in &unsaved {
            saved.push((name.clone(), readers.get(name).copied().unwrap_or(0)));
            let own = changed
                && running
                    .as_ref()
                    .is_some_and(|(_, reader)| reader.as_ref() == Some(name));
            ops.push(Op::Reader {
                name: name.clone(),
                lsn: readers.get(name).copied().unwrap_or(0),
                own,
            });
        }
        if let Some((_, Some(name))) = &running {
            if changed && !unsaved.contains(name) {
                ops.push(Op::Reader {
                    name: name.clone(),
                    lsn: readers.get(name).copied().unwrap_or(0),
                    own: true,
                });
            }
        }
        drop(readers);
        if ops.is_empty() {
            return Ok(());
        }
        let Some(files) = &self.files else {
            if let Some(portions) = portions {
                let _section = self.sharing.section.lock();
                self.push_portions(self.lsn.get(), portions);
            }
            drop_tables();
            return Ok(());
        };
        // A read-only store keeps a declaration and the readers' positions in memory.
        if files.read_only {
            match changed {
                true => bail!("{}: the store is open read-only", files.directory.display()),
                false => return Ok(()),
            }
        }
        self.stands()?;
        let count = confirm.unwrap_or(self.options.confirm.count);
        let mut record = Record {
            lsn: 0,
            at: 0,
            term: self.standing.get().term,
            confirmed: 0,
            tag,
            ops,
        };
        let mut payload = files.log.as_ref().map(|_| log::encoded(&record));
        let section = self.sharing.section.lock();
        let (now, last) = (now(), self.time.get());
        if now < last - BEHIND && !self.warned.replace(true) {
            eprintln!(
                "hawk: warning: {}: the clock is {}s behind the last commit's time, which commits take until it catches up",
                files.directory.display(),
                (last - now) / 1_000_000
            );
        }
        let lsn = self.lsn.get() + 1;
        let at = now.max(last);
        let listened = changed && (!self.listeners.borrow().is_empty() || self.awaits());
        let told = changed && self.others_listen();
        (record.lsn, record.at) = (lsn, at);
        record.confirmed = match (self.waits_from(false), count) {
            (Some(from), _) => from - 1,
            (None, 0) => lsn,
            (None, _) => lsn - 1,
        };
        let sync = match self.sync == Durability::Commit && !files.memory {
            // Others may then commit while it waits.
            true if portions.is_some() && !log::deferring() => log::Sync::After,
            true => log::Sync::Now,
            false => log::Sync::Never,
        };
        let mut unsynced = None;
        if let (Some(log), Some(payload)) = (&files.log, &mut payload) {
            match record.confirmed == lsn {
                true => log::place(payload, lsn, at),
                false => *payload = log::encoded(&record),
            }
            // NOTE: it waits before it is written, as a sync at once tells the feeds of it.
            let waits = count > 0;
            if waits {
                log.borrow().tail().waits(lsn, lsn, count, self.options.confirm.applied);
            }
            let mut log_held = log.borrow_mut();
            let appended = log_held.append_encoded(lsn, at, payload, sync, &|| self.named());
            if sync == log::Sync::After {
                unsynced = log_held.unsynced();
            }
            drop(log_held);
            if let Err(error) = appended {
                if waits {
                    log.borrow().tail().forgets(lsn);
                }
                return Err(error);
            }
        }
        self.lsn.set(lsn);
        self.time.set(at);
        self.in_term(record.term, lsn);
        self.settled();
        if self.waits_from(false).is_some() {
            let of_table = record
                .ops
                .iter()
                .any(|op| matches!(op, Op::Table { .. } | Op::Drop { .. }));
            self.unconfirmed.borrow_mut().push_back(mirror::Unconfirmed {
                lsn,
                undo: (self.serving.get() && !of_table).then(|| std::mem::take(undo)),
                readers: saved.iter().map(|(name, _)| name.clone()).collect(),
                deadline: std::time::Instant::now() + self.options.confirm.timeout,
            });
        }
        // NOTE: another Lua may move its reader on at any time, which the next commit logs.
        let readers = self.readers.borrow();
        let mut unsaved = self.unsaved.borrow_mut();
        for (name, lsn) in &saved {
            if readers.get(name).copied().unwrap_or(0) == *lsn {
                unsaved.remove(name);
            }
        }
        drop((readers, unsaved));
        if listened || told {
            let tx = log::Tx::of(record, &mut Arc::new(self.named()))?;
            let tx = Arc::new(tx);
            if told {
                self.told.borrow_mut().push(tx.clone());
            }
            if listened {
                let origin = running.map(|(id, _)| id);
                self.queue.borrow_mut().push_back((tx, origin));
            }
        }
        if let Some(portions) = portions {
            self.push_portions(lsn, portions);
            self.tell_others();
            drop(section);
            let measured = lsn.is_multiple_of(1024);
            if self.is_behind(measured) {
                self.late.set(Some(measured));
            }
            let synced = unsynced.map_or(Ok(()), |unsynced| unsynced.sync());
            if synced.is_err() {
                // Others may have read the commit, so it stays until the store is opened again,
                // as one whose deferred sync fails does.
                undo.clear();
            }
            return synced.context("cannot sync the store's log");
        }
        drop(section);
        drop_tables();
        // NOTE: a logged commit is replayed when the store opens, so it must succeed even
        // when a checkpoint fails, and a later commit tries it again.
        match (self.keep_up(lsn.is_multiple_of(1024)), files.memory) {
            (Err(error), false) => checkpoint::warn(files, &error),
            (result, _) => result?,
        }
        Ok(())
    }

    /// Runs `body` as one transaction: its changes are one commit if it succeeds, and
    /// are undone if it fails. A transaction within one is part of it, whose changes
    /// alone are undone if it fails, e.g. when the outer one catches its error.
    pub fn transaction<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        self.transaction_confirmed(None, body)
    }

    /// Runs `body` as `transaction()` does, with its commit confirmed by `confirm` mirrors
    /// if that is given. One within another takes what the outer one was given.
    pub fn transaction_confirmed<T>(&self, confirm: Option<usize>, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let _turn = self.turn_as_it_goes()?;
        let mark = self
            .transaction
            .borrow()
            .as_ref()
            .map(|transaction| (transaction.ops.len(), transaction.undo.len()));
        if let Some((ops, undone)) = mark {
            let result = body();
            if result.is_err() {
                let mut transaction = self.transaction.borrow_mut();
                let transaction = transaction.as_mut().expect("the transaction is running");
                transaction.ops.truncate(ops);
                undo(transaction.undo.split_off(undone));
            }
            return result;
        }
        *self.transaction.borrow_mut() = Some(Transaction {
            ops: Vec::new(),
            tag: None,
            undo: Vec::new(),
            confirm,
        });
        self.sought.set(false);
        let result = body().and_then(|value| match self.sought.replace(false) {
            true => self.turn().map(|_| value),
            false => Ok(value),
        });
        let mut transaction = self
            .transaction
            .borrow_mut()
            .take()
            .expect("the transaction is running");
        let result = result.and_then(|value| {
            self.commit(
                transaction.ops,
                &mut transaction.undo,
                transaction.tag,
                transaction.confirm,
            )
            .map(|()| value)
        });
        if result.is_err() {
            undo(transaction.undo);
        }
        result
    }

    /// The LSN of the last commit, or for a mirror, of the last it has applied.
    pub fn lsn(&self) -> u64 {
        self.lsn.get()
    }

    /// The time of the last commit; see `time` in `log`.
    pub fn time(&self) -> i64 {
        self.time.get()
    }

    /// See `store` in the glossary.
    pub fn id(&self) -> u128 {
        self.id.get()
    }

    /// The table called `name` that the program has declared.
    pub fn find(&self, name: &str) -> Option<Arc<Table>> {
        self.refresh();
        if self.is_mirror() && !self.tables.borrow().contains_key(name) {
            if let Err(error) = self.complete() {
                eprintln!("hawk: warning: the tables of the mirror cannot be made: {error:#}");
            }
        }
        self.tables.borrow().get(name).cloned()
    }

    /// Runs `body`, in which `dispatch()` does nothing, so that what the program does for
    /// each commit waits for a call of it after.
    pub fn undispatched<T>(&self, body: impl FnOnce() -> T) -> T {
        let before = self.dispatching.replace(true);
        let result = body();
        self.dispatching.set(before);
        result
    }

    /// The tables the program has declared, by name.
    pub fn declared(&self) -> Vec<Arc<Table>> {
        self.refresh();
        self.tables.borrow().values().cloned().collect()
    }

    /// Gives `each` the changes to rows that the log holds from `from` to `to`, both
    /// included, until it gives false; see `log::Change`. Without `from`, they start
    /// with the first the log holds, and without `to`, they end with the last commit.
    /// `from` before the first record fails, as the log no longer holds what came
    /// before it; see `log::Settings::keep`.
    pub fn changes(
        &self,
        from: Option<Position>,
        to: Option<Position>,
        each: &mut dyn FnMut(log::Change) -> Result<bool>,
    ) -> Result<()> {
        let mut each = |tx: log::Tx| {
            for change in tx.changes {
                if !each(change)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        self.transactions(from, to, &mut each)
    }

    /// The store's log, and the LSNs that `from` and `to` name; see `changes()`.
    fn bounds(&self, from: Option<Position>, to: Option<Position>) -> Result<(&Locked<Log>, u64, u64)> {
        let cell = self
            .files
            .as_ref()
            .and_then(|files| files.log.as_ref())
            .ok_or_else(|| anyhow!("the store keeps no log, as log = false asks"))?;
        let log = cell.borrow();
        let next = self.lsn.get() + 1;
        let start = log.start();
        let first = start.map(|(lsn, _)| lsn).unwrap_or(next);
        let time = |at: i64| {
            jiff::Timestamp::from_microsecond(at)
                .map(|at| at.to_string())
                .unwrap_or_default()
        };
        let too_early = || match start {
            Some((lsn, at)) => anyhow!("the log starts at LSN {lsn}, at {}", time(at)),
            None => anyhow!("the log holds no records; the next is LSN {next}"),
        };
        let from = match from {
            None => first,
            Some(Position::Lsn(lsn)) if lsn < first && first > 1 => return Err(too_early()),
            Some(Position::Lsn(lsn)) => lsn,
            Some(Position::Time(at)) if first > 1 && start.is_none_or(|(_, start)| at < start) => {
                return Err(too_early())
            }
            Some(Position::Time(at)) => log.at(at)?.unwrap_or(next),
        };
        let to = match to {
            None => self.lsn.get(),
            Some(Position::Lsn(lsn)) => lsn,
            Some(Position::Time(at)) => log.at(at.saturating_add(1))?.unwrap_or(next) - 1,
        };
        Ok((cell, from, to))
    }

    /// Gives `each` the transactions that the log holds from `from` to `to`, as
    /// `changes()` bounds them.
    pub fn transactions(
        &self,
        from: Option<Position>,
        to: Option<Position>,
        each: &mut dyn FnMut(log::Tx) -> Result<bool>,
    ) -> Result<()> {
        let (log, from, to) = self.bounds(from, to)?;
        let (disk, placed) = log.borrow().reading();
        log::transactions(&*disk, &placed, from, to, each)
    }

    /// Gives `each` the rows of `table` in key order, as they were after every commit up
    /// to `position`, until it gives false. The log is applied backwards from the
    /// table as it is: each change after `position` puts back the row it replaced. So
    /// it fails before the start of the log, or when the log holds no rows that
    /// changes replaced, as a store without `keep` logs none.
    pub fn at(
        &self,
        table: &Arc<Table>,
        position: Position,
        each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>,
    ) -> Result<()> {
        self.own()?;
        let target = match position {
            Position::Lsn(lsn) => lsn,
            Position::Time(_) => self.bounds(None, Some(position))?.2,
        };
        let migrated = self.catalog.borrow().get(&table.name).map_or(0, |known| known.migrated);
        if target < migrated {
            bail!(
                "{}: the table was migrated at LSN {migrated}, before which at() cannot reach",
                table.name
            );
        }
        self.reads(table, None)?;
        let now = self.viewed();
        // The row each key had at `target`, from the first change to it after `target`,
        // or none for a key that change inserted.
        let mut then: BTreeMap<Vec<u8>, Option<Vec<Value<'static>>>> = BTreeMap::new();
        if target < now {
            let fields = &table.schema.fields;
            let mut undo = |tx: log::Tx| {
                for change in tx
                    .changes
                    .into_iter()
                    .filter(|change| change.id == table.id && change.of_row())
                {
                    let field = |pairs: &[(String, Value<'static>)], at: usize| {
                        pairs
                            .iter()
                            .find(|(name, _)| *name == fields[at].0)
                            .map(|(_, value)| value.clone())
                            .unwrap_or(Value::Null)
                    };
                    let key = table.key_of(|at| field(&change.key, at))?;
                    if then.contains_key(&key) {
                        continue;
                    }
                    let before = match (change.kind, change.before) {
                        (log::Kind::Insert, _) => None,
                        (_, Some(before)) => Some((0..fields.len()).map(|at| field(&before, at)).collect()),
                        (_, None) => bail!(
                            "{}: the log holds no rows that changes replaced, which at() needs, as the store has no keep",
                            table.name
                        ),
                    };
                    then.insert(key, before);
                }
                Ok(true)
            };
            self.transactions(Some(Position::Lsn(target + 1)), Some(Position::Lsn(now)), &mut undo)?;
        }
        let mut then = then.into_iter().peekable();
        let mut going = true;
        table.scan(|key, values| {
            // The rows deleted since `target` whose keys come before this one.
            while let Some((_, row)) = then.next_if(|(other, _)| other.as_slice() < key) {
                if let Some(row) = row {
                    going = each(row)?;
                    if !going {
                        return Ok(false);
                    }
                }
            }
            going = match then.next_if(|(other, _)| other.as_slice() == key) {
                Some((_, Some(row))) => each(row)?,
                Some((_, None)) => true,
                None => each(values.iter().map(Value::owned).collect())?,
            };
            Ok(going)
        })?;
        for (_, row) in then {
            if !going {
                break;
            }
            if let Some(row) = row {
                going = each(row)?;
            }
        }
        Ok(())
    }

    /// A record of every row of `tables` as an insert, as they were at the last
    /// confirmed commit, whose LSN it has. A column table's rows are logged as
    /// `Op::Columns`. A follower takes it as its first transaction, then the commits
    /// after it; see `script::followed`.
    pub fn base_record(&self, tables: &[String]) -> Result<log::Record> {
        let lsn = self.confirmed();
        let mut ops = Vec::new();
        for name in tables {
            if let Some(columns) = self.column_table(name) {
                // A column table cannot be read as it was at an LSN, so its base is its
                // rows now, which are those at `lsn` only when no commit waits.
                anyhow::ensure!(
                    lsn == self.lsn(),
                    "{name}: the store has commits that wait to be confirmed, so the base of a column table cannot be taken now"
                );
                ops.push(Op::Columns {
                    name: name.clone(),
                    fields: columns.fields(),
                    key: columns.schema.key.clone(),
                    rows: columns.rows()?.into_iter().map(|row| row.to_vec()).collect(),
                    deleted: false,
                });
                continue;
            }
            let table = match self.readable(name)? {
                Some(table) if !hidden(name) => table,
                _ => bail!("the store has no table called {name:?}"),
            };
            let fields = self
                .catalog
                .borrow()
                .get(name)
                .map(|known| known.fields.clone())
                .unwrap_or_default();
            let places: Vec<usize> = fields
                .iter()
                .filter_map(|field| table.schema.fields.iter().position(|(name, _)| name == field))
                .collect();
            self.at(&table, Position::Lsn(lsn), &mut |row| {
                let values = places.iter().map(|at| row[*at].clone()).collect();
                ops.push(Op::Put {
                    id: table.id,
                    values,
                    before: log::Before::Nothing,
                });
                Ok(true)
            })?;
        }
        Ok(log::Record {
            lsn,
            at: now(),
            term: 0,
            confirmed: lsn,
            tag: None,
            ops,
        })
    }

    /// The table `name`, declared or not, or none if the store lacks it. A table the
    /// program has not declared is made bare, as `complete()` makes one; see `bare`.
    fn readable(&self, name: &str) -> Result<Option<Arc<Table>>> {
        if let Some(table) = self.find(name) {
            return Ok(Some(table));
        }
        let Some(text) = self.catalog.borrow().get(name).map(|known| known.shape.clone()) else {
            return Ok(None);
        };
        let _turn = self.turn()?;
        let schema = shape::schema(&serde_json::from_str(&text)?).with_context(|| name.to_string())?;
        let table = self.declared_as(name, Arc::new(schema), false, &[])?;
        self.bare.borrow_mut().insert(name.to_string());
        Ok(Some(table))
    }

    /// The base of `tables`, as `base_record()` gives it, as a transaction.
    pub fn base_transaction(&self, tables: &[String]) -> Result<log::Tx> {
        log::Tx::of(self.base_record(tables)?, &mut Arc::new(self.named()))
    }

    /// A feed whose first record is the base of `tables`, as `base_record()` gives it,
    /// followed by the log's records after it.
    pub fn feed_with_base(&self, tables: &[String], once: bool) -> Result<feed::Feed> {
        let record = self.base_record(tables)?;
        let mut feed = self.feed(Some(record.lsn + 1), once)?;
        feed.first(log::encoded(&record).into());
        Ok(feed)
    }

    /// The log's records from LSN `from`, or from the first it holds, for another hawk to
    /// follow; see `feed`. With `once`, they end with the last commit there is now.
    pub fn feed(&self, from: Option<u64>, once: bool) -> Result<feed::Feed> {
        let (log, from, last) = self.bounds(from.map(Position::Lsn), None)?;
        if from > last + 1 {
            bail!(
                "the store's last commit is LSN {last}, so LSN {} is not its own",
                from - 1
            );
        }
        let catalog = (from == last + 1).then(|| self.named());
        Ok(log.borrow().feed(catalog, from, once.then(|| self.confirmed())))
    }

    /// Adds `handle` as a listener, which `dispatch()` gives each later commit that a
    /// row changed, except those its own handler makes; see `log::Tx`.
    pub fn on_commit(&self, handle: Handler) {
        self.listen();
        let id = self.listened.get();
        self.listened.set(id + 1);
        self.listeners.borrow_mut().push(Listener {
            id,
            reader: None,
            handle,
        });
    }

    /// Gives `handle` each transaction after the named reader's position, as a
    /// listener once it has caught up, and moves the position past each it handles;
    /// see `reader` in `log`. A transaction is given again if the store is opened
    /// before the position is logged, so a handler must be idempotent.
    pub fn follow(&self, name: &str, handle: Handler) -> Result<()> {
        self.run_alone(name)?;
        // The commits of others are queued from here on, which `caught_up()` may reach too.
        // `dispatch()` then leaves out those that the reader has handled.
        self.listen();
        let id = self.listened.get();
        self.listened.set(id + 1);
        let previous = self.running.replace(Some((id, Some(name.to_string()))));
        let result = self.caught_up(name, &handle);
        *self.running.borrow_mut() = previous;
        let saved = self.save();
        result?;
        saved?;
        // The commits that wait to be confirmed, which `dispatch()` gives once they are.
        let last = self.lsn.get();
        let from = self.reader(name).map_or(1, |lsn| lsn + 1);
        if from <= last && self.waits_from(false).is_some() {
            let queued = self.queue.borrow().front().map_or(last + 1, |(tx, _)| tx.lsn);
            let mut waiting = Vec::new();
            self.transactions(Some(Position::Lsn(from)), Some(Position::Lsn(queued - 1)), &mut |tx| {
                waiting.push((Arc::new(tx), None));
                Ok(true)
            })?;
            waiting.retain(|(tx, _): &(Arc<log::Tx>, _)| !tx.changes.is_empty());
            waiting
                .into_iter()
                .rev()
                .for_each(|queued| self.queue.borrow_mut().push_front(queued));
        }
        self.listeners.borrow_mut().push(Listener {
            id,
            reader: Some(name.to_string()),
            handle,
        });
        Ok(())
    }

    /// Gives `handle` the transactions after the reader `name`'s position until it is
    /// at the last commit, skipping those its handler made.
    fn caught_up(&self, name: &str, handle: &Handler) -> Result<()> {
        loop {
            let from = self.reader(name).map(|lsn| Position::Lsn(lsn + 1));
            let to = self.confirmed();
            if from.is_some_and(|from| matches!(from, Position::Lsn(lsn) if lsn > to)) {
                return Ok(());
            }
            let mut each = |tx: log::Tx| {
                if !tx.own.iter().any(|own| own == name) && !tx.changes.is_empty() {
                    handle(&tx)?;
                }
                self.seek(name, tx.lsn);
                Ok(true)
            };
            self.transactions(from, Some(Position::Lsn(to)), &mut each)?;
            if self.confirmed() == to {
                self.seek(name, to);
                return Ok(());
            }
        }
    }

    /// The disk of the store's log and its segments, if it keeps a log.
    pub fn segments(&self) -> Option<(Arc<dyn Disk>, Vec<log::Placed>)> {
        let log = self.files.as_ref()?.log.as_ref()?;
        Some(log.borrow().reading())
    }

    /// Adds the schedule `name`, which runs `run` when `when` is due; see `schedule`.
    /// The time of its last run is kept as the reader `:schedule:<name>`, so a missed
    /// run is known across restarts. With `catch_up`, a missed cron run runs once now.
    /// Runs what is due at once.
    pub fn schedule(&self, name: &str, when: schedule::When, catch_up: bool, run: schedule::Run) -> Result<()> {
        if self.schedules.borrow().iter().any(|scheduled| scheduled.name == name) {
            bail!("the store has a schedule called {name:?}");
        }
        self.run_alone(&format!(":schedule:{name}"))?;
        let now = now();
        let last = self.reader(&format!(":schedule:{name}")).map(|last| last as i64);
        let next = match (last, &when) {
            (None, schedule::When::Every(_)) => now,
            (None, schedule::When::Cron(_)) => when.after(now),
            (Some(last), schedule::When::Every(_)) => when.after(last),
            (Some(last), schedule::When::Cron(_)) => match when.after(last) {
                due if due < now - schedule::GRACE && !catch_up => when.after(now),
                due => due,
            },
        };
        self.schedules.borrow_mut().push(Arc::new(schedule::Scheduled {
            name: name.to_string(),
            when,
            run,
            next: Word::new(next),
        }));
        self.run_due()
    }

    /// Runs each schedule that is due, keeps the time it ran, and makes it due next
    /// at the time its `when` gives after now. Fails with the first that fails, after
    /// running the rest.
    pub fn run_due(&self) -> Result<()> {
        if self.is_mirror() || self.scheduling.replace(true) {
            return Ok(());
        }
        let now = now();
        let due: Vec<_> = self
            .schedules
            .borrow()
            .iter()
            .filter(|scheduled| scheduled.next.get() <= now)
            .cloned()
            .collect();
        let (mut failed, ran) = (None, !due.is_empty());
        for scheduled in due {
            let result = (scheduled.run)().with_context(|| format!("the schedule {:?} failed", scheduled.name));
            self.seek(&format!(":schedule:{}", scheduled.name), now as u64);
            scheduled.next.set(scheduled.when.after(now));
            if let Err(error) = result {
                failed.get_or_insert(error);
            }
        }
        self.scheduling.set(false);
        let saved = if ran { self.save() } else { Ok(()) };
        match failed {
            Some(error) => Err(error),
            None => saved,
        }
    }

    /// Makes `archiver` the store's; see `Archiver`.
    pub fn set_archiver(&self, archiver: Archiver) {
        *self.archiver.borrow_mut() = Some(archiver);
        self.archives();
    }

    /// Gives the archiver each closed segment that is not archived, in order, and
    /// moves the archived position past each it takes. With `now`, it first closes
    /// the open segment, so that every record is archived. Fails with the first
    /// segment it cannot archive, which is offered again next time.
    pub fn archive(&self, now: bool) -> Result<()> {
        let Some(archiver) = self.archiver.borrow().clone() else {
            match now {
                true => {
                    bail!("the store has no archive; store() takes one, e.g. archive = archive.to(\"/backups/shop\")")
                }
                false => return Ok(()),
            }
        };
        let Some(log) = self.files.as_ref().and_then(|files| files.log.as_ref()) else {
            return Ok(());
        };
        if self.is_mirror() {
            return Ok(());
        }
        if now {
            self.settle()?;
            let _turn = self.turn()?;
            log.borrow_mut().rotate()?;
        }
        let confirmed = self.confirmed();
        // NOTE: a commit of another Lua may compress or remove a segment between two.
        let next = || {
            log.borrow()
                .unarchived()
                .into_iter()
                .find(|placed| placed.last.0 <= confirmed)
        };
        while let Some(placed) = next() {
            let described = {
                let log = log.borrow();
                let bytes = log.disk().read(&placed.path).map_err(anyhow::Error::from);
                bytes.and_then(|bytes| log::describe(&placed.path, &bytes))
            };
            let described = described.and_then(|described| archiver(&described));
            if let Err(error) = described {
                let first = self.unarchived.replace(placed.first);
                if now || first != placed.first {
                    return Err(error.context(format!("cannot archive {}", placed.path.display())));
                }
                return Ok(());
            }
            self.seek(ARCHIVED, placed.last.0);
            log.borrow_mut().archived = Some(placed.last.0);
        }
        Ok(())
    }

    /// Whether the store keeps its log past a checkpoint; see `log::Settings::keep`.
    pub fn keeps_log(&self) -> bool {
        self.options.log.keep.is_some()
    }

    /// The LSN the reader `name` has handled, if it has handled any.
    pub fn reader(&self, name: &str) -> Option<u64> {
        self.readers.borrow().get(name).copied()
    }

    /// Notes the feed of the reader `name`, which `end` ends once another peer follows as the
    /// same one, and ends the one before.
    pub fn feeds(&self, name: &str, end: Box<dyn Fn() + Send + Sync>) {
        let previous = self.feeds.borrow_mut().insert(name.to_string(), end);
        previous.into_iter().for_each(|end| end());
    }

    /// Counts a peer that begins to follow as the reader `name`, or one that has ended.
    pub fn followed(&self, name: &str, begins: bool) {
        let mut followed = self.followed.borrow_mut();
        let count = followed.entry(name.to_string()).or_default();
        *count = if begins { *count + 1 } else { count.saturating_sub(1) };
        if *count == 0 {
            followed.remove(name);
        }
    }

    /// The program's readers: the name of each, the LSN it has handled, if any, and
    /// whether it follows now, in this program or as a peer.
    pub fn followers(&self) -> Vec<(String, Option<u64>, bool)> {
        let (readers, followed) = (self.readers.borrow(), self.followed.borrow());
        let listeners = self.listeners.borrow();
        let elsewhere = self.runs();
        let here: BTreeSet<&String> = listeners
            .iter()
            .filter_map(|listener| listener.reader.as_ref())
            .chain(&elsewhere)
            .collect();
        let names: BTreeSet<&String> = readers
            .keys()
            .chain(followed.keys())
            .chain(here.iter().copied())
            .filter(|name| !name.starts_with(':'))
            .collect();
        names
            .into_iter()
            .map(|name| {
                let following = followed.contains_key(name) || here.contains(name);
                (name.clone(), readers.get(name).copied(), following)
            })
            .collect()
    }

    /// Runs `body` as one transaction, with the record that it ran, unless a run named
    /// `name` was committed before, and gives whether it ran. The record is the
    /// position of the reader `:once:<name>`, which the store keeps.
    pub fn once(&self, name: &str, body: impl FnOnce() -> Result<()>) -> Result<bool> {
        let _turn = self.turn()?;
        let reader = format!(":once:{name}");
        if self.reader(&reader).is_some() {
            return Ok(false);
        }
        let ran = self.transaction(|| {
            body()?;
            self.seek(&reader, self.lsn.get() + 1);
            Ok(())
        });
        if let Err(error) = ran {
            self.readers.borrow_mut().remove(&reader);
            self.unsaved.borrow_mut().remove(&reader);
            return Err(error);
        }
        Ok(true)
    }

    /// Whether `table` is one that the program has yet to declare; see `bare` in `mirror`.
    pub fn is_bare(&self, table: &Table) -> bool {
        self.bare.borrow().contains(&table.name)
    }

    pub fn in_transaction(&self) -> bool {
        self.transaction.borrow().is_some()
    }

    /// Whether the store holds the table `name`, declared or not.
    pub fn holds(&self, name: &str) -> bool {
        self.catalog.borrow().contains_key(name)
    }

    /// The schema of the table `name`, declared or not, or none if the store lacks it.
    /// A table this program has not declared has what its shape holds; see
    /// `shape::schema()`.
    pub fn schema_of(&self, name: &str) -> Option<Result<Arc<Schema>>> {
        if let Some(table) = self.find(name).filter(|table| !self.is_bare(table)) {
            return Some(Ok(table.schema.clone()));
        }
        let shape = self.catalog.borrow().get(name)?.shape.clone();
        let schema = serde_json::from_str(&shape)
            .context("a table's shape is JSON")
            .and_then(|shape| shape::schema(&shape));
        Some(schema.map(Arc::new))
    }

    /// Makes `table` hold `rows` and no others, in one transaction: inserts those it
    /// lacks, puts those whose fields differ, and deletes the rest. Gives how many rows
    /// it changed, so a table that holds `rows` already is not written.
    pub fn reference(&self, table: &Arc<Table>, rows: Vec<Row>) -> Result<usize> {
        let _turn = self.turn()?;
        let mut wanted = BTreeMap::new();
        for row in rows {
            if wanted.insert(table.key(&row)?, row).is_some() {
                bail!("{}: two of its rows have the same key", table.name);
            }
        }
        let mut stale = Vec::new();
        table.scan(|key, values| {
            let same = wanted
                .get(key)
                .is_some_and(|row| row.iter().zip(values).all(|(a, b)| a.borrowed() == b.borrowed()));
            match (wanted.contains_key(key), same) {
                (true, true) => {
                    wanted.remove(key);
                }
                (true, false) => {}
                (false, _) => stale.push(key.to_vec()),
            }
            Ok(true)
        })?;
        let changed = stale.len() + wanted.len();
        if changed == 0 {
            return Ok(0);
        }
        self.transaction(|| {
            self.delete_sorted(table, stale)?;
            for row in wanted.into_values() {
                self.put(table, row, Put::Upsert)?;
            }
            Ok(changed)
        })
    }

    /// Moves the reader `name` to `lsn`, which the next commit logs.
    pub fn seek(&self, name: &str, lsn: u64) {
        self.sought.set(self.in_transaction());
        self.readers.borrow_mut().insert(name.to_string(), lsn);
        self.unsaved.borrow_mut().insert(name.to_string());
    }

    /// Logs the readers' positions that no commit has logged yet, unless a transaction
    /// is running, whose commit logs them.
    pub fn save(&self) -> Result<()> {
        if self.unsaved.borrow().is_empty() || self.transaction.borrow().is_some() {
            return Ok(());
        }
        let _turn = self.turn()?;
        self.commit(Vec::new(), &mut Vec::new(), None, None)
    }

    /// Gives each queued commit to the listeners, and moves each reader's position
    /// past it. A commit a handler makes is queued and given in turn, so it does not
    /// run within another handler. Fails with the first handler that fails, leaving
    /// the commits after it queued.
    ///
    /// It archives the closed segments first, warning once for a segment that fails.
    pub fn dispatch(&self) -> Result<()> {
        if self.dispatching.replace(true) {
            return Ok(());
        }
        if let Err(error) = self.archive(false) {
            eprintln!("hawk: warning: {error:#}; the log keeps the segment, and grows, until it is archived");
        }
        if let Err(error) = self.run_due() {
            eprintln!("hawk: warning: {error:#}");
        }
        let result = (|| -> Result<()> {
            loop {
                let from = self.waits_from(false);
                let confirmed = |(tx, _): &mut (Arc<log::Tx>, _)| from.is_none_or(|from| tx.lsn < from);
                let next = self.queue.borrow_mut().pop_front_if(confirmed);
                let Some((tx, origin)) = next else {
                    return Ok(());
                };
                let listeners = self.listeners.borrow().clone();
                for listener in listeners {
                    let reader = listener.reader.clone();
                    if reader
                        .as_ref()
                        .is_some_and(|name| self.reader(name).is_some_and(|lsn| lsn >= tx.lsn))
                    {
                        continue;
                    }
                    if origin != Some(listener.id) {
                        let previous = self.running.replace(Some((listener.id, reader.clone())));
                        let result = (listener.handle)(&tx);
                        *self.running.borrow_mut() = previous;
                        result?;
                    }
                    if let Some(name) = &reader {
                        self.seek(name, tx.lsn);
                    }
                }
            }
        })();
        self.dispatching.set(false);
        result
    }

    /// Names the commit of the transaction running `tag`; see `tag` in `log`.
    pub fn tag(&self, tag: &str) -> Result<()> {
        match self.transaction.borrow_mut().as_mut() {
            Some(transaction) => transaction.tag = Some(tag.to_string()),
            None => bail!("a tag names the commit of a transaction, and none is running"),
        }
        Ok(())
    }

    /// The bytes of the dirty pages of every table.
    fn dirty(&self) -> usize {
        self.tables.borrow().values().map(|table| table.dirty()).sum()
    }
}

/// Threads share a store. The functions of a program that it holds are kept by their own
/// thread; see `bound`.
const _: fn() = || {
    fn shared<T: Send + Sync>() {}
    shared::<Store>();
};

impl Drop for Store {
    /// Checkpoints once no Lua has the store, so that the next open has no log to replay. A
    /// failure leaves the log, which that open replays.
    fn drop(&mut self) {
        self.leave(|| {
            let Some(files) = self.files.as_ref().filter(|files| !files.memory && !files.read_only) else {
                return;
            };
            if let Err(error) = self.checkpoint() {
                eprintln!("hawk: cannot checkpoint the store: {error:#}");
            }
            files.lock.set(None);
        });
    }
}

/// Puts back the entry `undo` says each change replaced, last first.
fn undo(undo: Vec<Undo>) {
    for undone in undo.into_iter().rev() {
        let _ = match undone {
            Undo::Row(table, key, Some(entry)) => table.put(key, entry, Put::Replay).map(|_| ()),
            Undo::Row(table, key, None) => table.remove(&key).map(|_| ()),
            Undo::Columns(table, before) => {
                table.restore(before);
                Ok(())
            }
            Undo::Prepared(held, id, was) => {
                match was {
                    Some(was) => held.borrow_mut().insert(id, was),
                    None => held.borrow_mut().remove(&id),
                };
                Ok(())
            }
        };
    }
}

/// The net effect of `ops`, the changes to rows of a commit in order, each with the
/// entry it replaced in `undo`: for each key, one change from the row the commit found
/// to the row it left, in the order the keys were first changed. A row it added and
/// removed again is left out. With `before`, each change holds the row it replaced,
/// and otherwise whether it replaced one; see `log::Before`. Each `Remove` becomes a
/// `Delete` of its key's values.
/// `schema` with the indexes of `previous`, the schema of the version before it, whose
/// fields it has with the same kinds, but those named in `dropped`.
fn carried(previous: &Schema, schema: Arc<Schema>, dropped: &[String]) -> Result<Arc<Schema>> {
    for name in dropped {
        if !previous.indexes.iter().any(|index| index.name() == *name) {
            bail!("the version before has no index on {name} to drop");
        }
    }
    let kind = |schema: &Schema, field: &str| shape::kind(schema, field);
    let taken: Vec<_> = previous
        .indexes
        .iter()
        .filter(|index| !dropped.contains(&index.name()))
        .filter(|index| !schema.indexes.iter().any(|own| own.name() == index.name()))
        .filter(|index| {
            index
                .fields
                .iter()
                .all(|field| kind(&schema, field).is_some() && kind(&schema, field) == kind(previous, field))
        })
        .cloned()
        .collect();
    if taken.is_empty() {
        return Ok(schema);
    }
    Ok(Arc::new(Schema {
        fields: schema.fields.clone(),
        strict: schema.strict,
        checks: schema.checks.clone(),
        key: schema.key.clone(),
        indexes: schema.indexes.iter().cloned().chain(taken).collect(),
        description: schema.description.clone(),
        partition: schema.partition.clone(),
    }))
}

/// The unique indexes that `table` and `other`, versions of one table, share: each
/// position in `table`'s indexes and in `other`'s of the same index, whose fields are
/// of the same kinds in both, so that its values are the same bytes.
fn shared_unique(table: &Table, other: &Table) -> Vec<(usize, usize)> {
    let same = |field: &String| shape::kind(&table.schema, field) == shape::kind(&other.schema, field);
    table
        .indexes
        .iter()
        .enumerate()
        .filter(|(_, indexed)| indexed.index.unique && indexed.index.fields.iter().all(same))
        .filter_map(|(own, indexed)| {
            let theirs = other.indexes.iter().position(|found| found.index == indexed.index)?;
            Some((own, theirs))
        })
        .collect()
}

/// Whether `table` and `other` have the same key fields, of the same kinds, so that a
/// row's key is the same bytes in both.
fn same_key(table: &Table, other: &Table) -> bool {
    table.schema.key == other.schema.key
        && table
            .schema
            .key
            .iter()
            .all(|field| shape::kind(&table.schema, field) == shape::kind(&other.schema, field))
}

/// The row `row` of `table` as an object.
fn object(table: &Table, row: &[Value<'_>]) -> Value<'static> {
    let fields: Vec<_> = table
        .schema
        .fields
        .iter()
        .map(|(name, _)| name.clone())
        .zip(row.iter().map(Value::owned))
        .collect();
    Value::Object(fields.into())
}

/// `schema` with its fields in the order of `names`, which `shape::ordered()` gives.
fn ordered(schema: Arc<Schema>, names: &[String]) -> Arc<Schema> {
    let same = schema.fields.iter().map(|(name, _)| name).eq(names.iter());
    if same {
        return schema;
    }
    let field = |name: &String| {
        schema
            .fields
            .iter()
            .find(|(field, _)| field == name)
            .cloned()
            .expect("the names are the schema's fields")
    };
    Arc::new(Schema {
        fields: names.iter().map(field).collect(),
        strict: schema.strict,
        checks: schema.checks.clone(),
        key: schema.key.clone(),
        indexes: schema.indexes.clone(),
        description: schema.description.clone(),
        partition: schema.partition.clone(),
    })
}

fn net(ops: Vec<Op>, undo: &[Undo], before: bool) -> Result<Vec<Op>> {
    let mut replaced = undo.iter().filter_map(|undone| match undone {
        Undo::Row(table, _, old) => Some((table, old)),
        Undo::Columns(..) | Undo::Prepared(..) => None,
    });
    let mut order = Vec::with_capacity(ops.len());
    let mut at: HashMap<(u64, Vec<u8>), usize> = HashMap::new();
    for op in ops {
        let (id, key) = match &op {
            Op::Table { .. }
            | Op::Drop { .. }
            | Op::Put { .. }
            | Op::Delete { .. }
            | Op::Reader { .. }
            | Op::Prepare(_)
            | Op::Ended { .. }
            | Op::Columns { .. } => {
                order.push((None, op));
                continue;
            }
            Op::Row { table, row, .. } => (table.id, table.key(row)?),
            Op::Remove { table, key } => (table.id, key.clone()),
        };
        let (table, old) = replaced.next().expect("each change to a row has its undo");
        match at.get(&(id, key.clone())) {
            Some(&place) => order[place].1 = op,
            None => {
                at.insert((id, key), order.len());
                order.push((old.as_ref().map(|old| (table, old)), op));
            }
        }
    }
    let mut net = Vec::with_capacity(order.len());
    for (old, op) in order {
        let replaced = match (before, old) {
            (_, None) => Before::Nothing,
            (false, Some(_)) => Before::Unlogged,
            (true, Some((table, old))) => Before::Row(table.row(old)?.to_vec()),
        };
        net.push(match op {
            Op::Row { table, row, .. } => Op::Row {
                table,
                row,
                before: replaced,
            },
            // A row the commit added and removed again.
            Op::Remove { .. } if old.is_none() => continue,
            Op::Remove { table, .. } => {
                let (_, old) = old.expect("a removed row was there");
                let row = table.row(old)?;
                let key = table
                    .schema
                    .key
                    .iter()
                    .map(|name| {
                        let at = table.schema.fields.iter().position(|(field, _)| field == name);
                        row[at.expect("a schema's key names its fields")].clone()
                    })
                    .collect();
                Op::Delete {
                    id: table.id,
                    key,
                    before: replaced,
                }
            }
            op => op,
        });
    }
    Ok(net)
}

/// The payload of the frame at `place` in `file`.
fn read(file: &dyn Handle, place: Place) -> Result<Vec<u8>> {
    let mut bytes = vec![0; place.length as usize];
    file.read_at(&mut bytes, place.offset)?;
    match log::framed(&bytes) {
        Some((payload, _)) => Ok(payload.to_vec()),
        None => bail!("a page at byte {} of the data file is damaged", place.offset),
    }
}

/// What a manifest holds.
struct Manifested {
    lsn: u64,
    /// See `store` in the glossary.
    id: u128,
    /// The time of the last commit it holds.
    time: i64,
    /// The data file's name.
    data: String,
    kept: BTreeMap<String, Kept>,
    catalog: BTreeMap<String, Known>,
    readers: BTreeMap<String, u64>,
    /// See `terms` in `mirror`.
    terms: Vec<(u64, u64)>,
    prepared: BTreeMap<String, Arc<prepared::Prepared>>,
}

fn manifested(bytes: &[u8]) -> Result<Manifested> {
    let (payload, _) = log::framed(bytes).ok_or_else(|| anyhow!("its checksum is wrong"))?;
    let mut reader = Reader::new(payload);
    let magic = reader.take(MAGIC.len())?;
    if magic != MAGIC {
        match magic.strip_prefix(&MAGIC[..6]) {
            Some(_) => bail!("the store was written by another version of hawk, whose files this one cannot read"),
            None => bail!("it is not a hawk store's manifest"),
        }
    }
    let lsn = reader.u64()?;
    let id = u128::from(reader.u64()?) | (u128::from(reader.u64()?) << 64);
    let time = reader.u64()? as i64;
    let data = reader.text()?.to_string();
    let mut tables = BTreeMap::new();
    for _ in 0..reader.count()? {
        let name = reader.text()?.to_string();
        let fields = (0..reader.count()?)
            .map(|_| reader.text().map(str::to_string))
            .collect::<Result<_>>()?;
        let mut pages = Vec::new();
        for _ in 0..reader.count()? {
            let first = reader.bytes()?.to_vec();
            let offset = reader.u64()?;
            let length = reader.u32()?;
            pages.push((first, Place { offset, length }));
        }
        tables.insert(name, Kept { fields, pages });
    }
    let mut catalog = BTreeMap::new();
    for _ in 0..reader.count()? {
        let name = reader.text()?.to_string();
        let id = reader.varint()?;
        let mut names = || -> Result<Vec<String>> {
            (0..reader.count()?)
                .map(|_| reader.text().map(str::to_string))
                .collect()
        };
        let (fields, key) = (names()?, names()?);
        let shape = reader.text()?.to_string();
        let migrated = reader.varint()?;
        catalog.insert(
            name,
            Known {
                id,
                fields,
                key,
                shape,
                migrated,
            },
        );
    }
    let mut readers = BTreeMap::new();
    for _ in 0..reader.count()? {
        let name = reader.text()?.to_string();
        readers.insert(name, reader.varint()?);
    }
    let terms = (0..reader.count()?)
        .map(|_| Ok((reader.varint()?, reader.varint()?)))
        .collect::<Result<_>>()?;
    let prepared = (0..reader.count()?)
        .map(|_| log::read_prepared(&mut reader).map(|held| (held.id.clone(), Arc::new(held))))
        .collect::<Result<_>>()?;
    Ok(Manifested {
        lsn,
        id,
        time,
        data,
        kept: tables,
        catalog,
        readers,
        terms,
        prepared,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A schema of an integer key `id` and the optional text fields `fields`.
    fn texts(fields: &[&str]) -> Arc<Schema> {
        use crate::schema::Type;
        let mut all = vec![("id".to_string(), Type::new(Kind::Integer))];
        for field in fields {
            let text = Type {
                optional: true,
                ..Type::new(Kind::Text)
            };
            all.push((field.to_string(), text));
        }
        Arc::new(Schema {
            fields: all,
            strict: false,
            checks: Vec::new(),
            key: vec!["id".to_string()],
            indexes: Vec::new(),
            description: None,
            partition: None,
        })
    }

    /// The store at `/store` on `sim`, which syncs each commit.
    fn on(sim: &Arc<disk::Sim>) -> Store {
        Store::open_on(
            Arc::new(sim.clone()),
            Some(Path::new("/store")),
            Options::new(Durability::Commit),
        )
        .unwrap()
    }

    /// The rows of `table` as text, e.g. `1 a -`, with `-` for null.
    fn listed(table: &Table) -> Vec<String> {
        let mut rows = Vec::new();
        table
            .scan(|_, row| {
                let values: Vec<String> = row
                    .iter()
                    .map(|value| match value {
                        Value::Null => "-".to_string(),
                        Value::Int(number) => number.to_string(),
                        Value::Str(text) => text.to_string(),
                        _ => panic!("a test row holds integers and text"),
                    })
                    .collect();
                rows.push(values.join(" "));
                Ok(true)
            })
            .unwrap();
        rows
    }

    fn row(values: &[Value<'static>]) -> Row {
        values.to_vec().into()
    }

    /// Rows logged before a table's fields changed replay with the fields they were
    /// logged with, and each table's changes reach that table alone, after crashes that
    /// keep only what was synced.
    #[test]
    fn the_log_replays_rows_by_the_fields_they_were_logged_with() {
        let text = |text: &str| Value::Str(text.to_string().into());
        let sim = disk::Sim::new();
        let store = on(&sim);
        let a = store.table("a", texts(&["v"])).unwrap();
        let b = store.table("b", texts(&["v"])).unwrap();
        assert_ne!(a.id, b.id);
        store.put(&a, row(&[Value::Int(1), text("a1")]), Put::Upsert).unwrap();
        store.put(&b, row(&[Value::Int(1), text("b1")]), Put::Upsert).unwrap();
        store.put(&a, row(&[Value::Int(2), text("a2")]), Put::Upsert).unwrap();
        store
            .delete(&a, a.key(&row(&[Value::Int(2), Value::Null])).unwrap())
            .unwrap();
        let sim = sim.crashed(&mut |_| 0);
        drop((a, b, store));
        let store = on(&sim);
        let a = store.table("a", texts(&["v", "w"])).unwrap();
        assert_eq!(listed(&a), ["1 a1 -"]);
        store
            .put(&a, row(&[Value::Int(3), text("a3"), text("w3")]), Put::Upsert)
            .unwrap();
        let sim = sim.crashed(&mut |_| 0);
        drop((a, store));
        let store = on(&sim);
        let a = store.table("a", texts(&["v", "w"])).unwrap();
        let b = store.table("b", texts(&["v"])).unwrap();
        assert_eq!(listed(&a), ["1 a1 -", "3 a3 w3"]);
        assert_eq!(listed(&b), ["1 b1"]);
    }

    /// A migration is one commit of the new schema and every row converted to it, so
    /// that after a crash before a checkpoint the log replays it over the rows the
    /// manifest holds, which it replaces.
    #[test]
    fn a_migration_replays_after_a_crash_in_place_of_the_rows_it_replaced() {
        use crate::schema::Type;
        let text = |text: &str| Value::Str(text.to_string().into());
        let numbers = Arc::new(Schema {
            fields: vec![
                ("id".to_string(), Type::new(Kind::Integer)),
                ("v".to_string(), Type::new(Kind::Integer)),
            ],
            strict: false,
            checks: Vec::new(),
            key: vec!["id".to_string()],
            indexes: Vec::new(),
            description: None,
            partition: None,
        });
        let sim = disk::Sim::new();
        let store = on(&sim);
        let t = store.table("t", texts(&["v"])).unwrap();
        store.put(&t, row(&[Value::Int(1), text("10")]), Put::Insert).unwrap();
        store.put(&t, row(&[Value::Int(2), text("20")]), Put::Insert).unwrap();
        store.checkpoint().unwrap();
        store.put(&t, row(&[Value::Int(3), text("30")]), Put::Insert).unwrap();
        store
            .delete(&t, t.key(&row(&[Value::Int(1), Value::Null])).unwrap())
            .unwrap();
        drop((t, store));
        let store = on(&sim);
        let refused = store.table("t", numbers.clone()).err().expect("the change is refused");
        assert!(
            format!("{refused:#}").contains("v changes from text to integer"),
            "{refused:#}"
        );
        let t = store.declare("t", numbers.clone(), true).unwrap();
        assert_eq!(listed(&t), ["2 20", "3 30"]);
        let migrated = store.lsn();
        let sim = sim.crashed(&mut |_| 0);
        drop((t, store));
        let store = on(&sim);
        let t = store.table("t", numbers.clone()).unwrap();
        assert_eq!(listed(&t), ["2 20", "3 30"]);
        assert!(
            matches!(t.get(&t.key(&row(&[Value::Int(2), Value::Null])).unwrap()).unwrap(), Some(row) if row[1] == Value::Int(20))
        );
        let early = store
            .at(&t, Position::Lsn(migrated - 1), &mut |_| Ok(true))
            .unwrap_err();
        assert!(format!("{early}").contains("migrated at LSN"), "{early}");
        store.at(&t, Position::Lsn(migrated), &mut |_| Ok(true)).unwrap();
    }

    /// Upgrading a version is one commit of its rows' deletes, their inserts into the
    /// next version and the drop of its table, so that after a crash before a
    /// checkpoint the log replays it over the rows the manifest holds.
    #[test]
    fn an_upgraded_version_replays_after_a_crash_as_dropped() {
        let text = |text: &str| Value::Str(text.to_string().into());
        let same: Convert = Arc::new(Ok);
        let sim = disk::Sim::new();
        let store = on(&sim);
        let v1 = store.table("t", texts(&["v"])).unwrap();
        let v2 = store
            .version(
                "t",
                texts(&["v"]),
                2,
                Some(same.clone()),
                Some(same.clone()),
                &[],
                false,
                &[],
            )
            .unwrap();
        store.put(&v1, row(&[Value::Int(1), text("10")]), Put::Insert).unwrap();
        store.put(&v1, row(&[Value::Int(2), text("20")]), Put::Insert).unwrap();
        store.put(&v2, row(&[Value::Int(3), text("30")]), Put::Insert).unwrap();
        store.checkpoint().unwrap();
        assert_eq!(store.upgrade(&v1).unwrap(), 2);
        let sim = sim.crashed(&mut |_| 0);
        drop((v1, v2, store));
        let store = on(&sim);
        let refused = store.table("t", texts(&["v"])).err().expect("version 1 is upgraded");
        assert!(
            format!("{refused:#}").contains("version 1 is upgraded into version 2"),
            "{refused:#}"
        );
        let v2 = store
            .version("t", texts(&["v"]), 2, Some(same.clone()), Some(same), &[], false, &[])
            .unwrap();
        assert_eq!(listed(&v2), ["1 10", "2 20", "3 30"]);
        store.put(&v2, row(&[Value::Int(4), text("40")]), Put::Insert).unwrap();
    }

    /// A commit that swaps two rows' values of a unique index replays after a crash,
    /// though neither order of its net changes passes the index a step at a time.
    #[test]
    fn a_swap_of_unique_values_replays() {
        use crate::schema::{Index, Type};
        let schema = Arc::new(Schema {
            fields: vec![
                ("id".to_string(), Type::new(Kind::Integer)),
                ("v".to_string(), Type::new(Kind::Integer)),
            ],
            strict: false,
            checks: Vec::new(),
            key: vec!["id".to_string()],
            indexes: vec![Index {
                fields: vec!["v".to_string()],
                unique: true,
                filter: None,
            }],
            description: None,
            partition: None,
        });
        let pair = |id: i64, v: i64| row(&[Value::Int(id), Value::Int(v)]);
        let sim = disk::Sim::new();
        let store = on(&sim);
        let t = store.table("t", schema.clone()).unwrap();
        store.put(&t, pair(1, 10), Put::Insert).unwrap();
        store.put(&t, pair(2, 20), Put::Insert).unwrap();
        store
            .transaction(|| {
                store.put(&t, pair(1, 30), Put::Update)?;
                store.put(&t, pair(2, 10), Put::Update)?;
                store.put(&t, pair(1, 20), Put::Update)
            })
            .unwrap();
        let sim = sim.crashed(&mut |_| 0);
        drop(t);
        drop(store);
        let store = on(&sim);
        let t = store.table("t", schema).unwrap();
        assert_eq!(listed(&t), ["1 20", "2 10"]);
        t.check_indexes().unwrap();
        assert!(store.put(&t, pair(3, 10), Put::Insert).is_err());
    }

    #[test]
    fn a_row_added_and_removed_in_one_commit_is_not_logged() {
        let store = Store::open(None, Durability::None).unwrap();
        let t = store.table("t", texts(&["v"])).unwrap();
        let lsn = store.lsn.get();
        let one = row(&[Value::Int(1), Value::Null]);
        store
            .transaction(|| {
                store.put(&t, one.clone(), Put::Insert)?;
                store.delete(&t, t.key(&one)?).map(|_| ())
            })
            .unwrap();
        assert_eq!(store.lsn.get(), lsn);
    }

    /// With `keep`, each change holds the row it replaced, and a transaction's changes
    /// to one key are logged as one, from the row it found to the row it left.
    #[test]
    fn a_store_that_keeps_its_log_logs_the_rows_changes_replaced() {
        let text = |text: &str| Value::Str(text.to_string().into());
        let sim = disk::Sim::new();
        let options = Options {
            log: log::Settings {
                keep: Some(i64::MAX / 4),
                ..log::Settings::default()
            },
            ..Options::new(Durability::Commit)
        };
        let store = Store::open_on(Arc::new(sim.clone()), Some(Path::new("/store")), options).unwrap();
        let t = store.table("t", texts(&["v"])).unwrap();
        store.put(&t, row(&[Value::Int(1), text("a")]), Put::Insert).unwrap();
        store
            .transaction(|| {
                store.tag("rename")?;
                store.put(&t, row(&[Value::Int(1), text("b")]), Put::Update)?;
                store.put(&t, row(&[Value::Int(1), text("c")]), Put::Update)
            })
            .unwrap();
        store
            .delete(&t, t.key(&row(&[Value::Int(1), Value::Null])).unwrap())
            .unwrap();
        let mut changes = Vec::new();
        for (_, path) in log::segments(&sim, Path::new("/store/log")).unwrap() {
            let bytes = sim.read(&path).unwrap();
            for record in log::read(&path, &bytes, 0).unwrap().records {
                for op in record.ops {
                    changes.push(match op {
                        Op::Put { values, before, .. } => {
                            format!("{:?} put {values:?} from {before:?}", record.tag)
                        }
                        Op::Delete { key, before, .. } => {
                            format!("{:?} delete {key:?} from {before:?}", record.tag)
                        }
                        Op::Table { table, .. } => format!("table {}", table.name),
                        _ => unreachable!(),
                    });
                }
            }
        }
        let expected = [
            "table t",
            r#"None put [Int(1), Str("a")] from Nothing"#,
            r#"Some("rename") put [Int(1), Str("c")] from Row([Int(1), Str("a")])"#,
            r#"None delete [Int(1)] from Row([Int(1), Str("c")])"#,
        ];
        assert_eq!(changes, expected);
    }

    /// A named reader is given each transaction after its position, but not those its
    /// handler made, and a crash before its position is logged gives it the
    /// transactions after the logged one again, losing none.
    #[test]
    fn a_reader_resumes_after_a_crash_without_losing_a_transaction() {
        let sim = disk::Sim::new();
        let options = || Options {
            log: log::Settings {
                keep: Some(i64::MAX / 4),
                ..log::Settings::default()
            },
            ..Options::new(Durability::Commit)
        };
        let seen = Arc::new(Locked::new(Vec::new()));
        let open = |disk: Arc<disk::Sim>| {
            let store = Arc::new(Store::open_on(Arc::new(disk), Some(Path::new("/store")), options()).unwrap());
            let t = store.table("t", texts(&["v"])).unwrap();
            (store, t)
        };
        let follow = |store: &Arc<Store>, t: &Arc<Table>| {
            let (seen, writer, t) = (seen.clone(), Arc::downgrade(store), t.clone());
            let handle: Handler = Arc::new(move |tx| {
                let store = writer.upgrade().expect("the store is open");
                for change in tx.changes.iter().filter(|change| change.of_row()) {
                    let id = change.key[0].1.clone();
                    seen.borrow_mut().push(id.clone());
                    if let Value::Int(id) = id {
                        if id < 100 {
                            store.put(&t, row(&[Value::Int(id + 100), Value::Null]), Put::Upsert)?;
                        }
                    }
                }
                Ok(())
            });
            store.follow("copy", handle).unwrap();
        };
        let (store, t) = open(sim.clone());
        follow(&store, &t);
        for id in 1..=3 {
            store.put(&t, row(&[Value::Int(id), Value::Null]), Put::Insert).unwrap();
            store.dispatch().unwrap();
        }
        let ints = |values: &[Value<'static>]| -> Vec<i64> {
            values
                .iter()
                .map(|value| match value {
                    Value::Int(id) => *id,
                    _ => panic!("{value:?}"),
                })
                .collect()
        };
        assert_eq!(ints(&seen.borrow()), [1, 2, 3]);
        // The position after 3 is held in memory, as no commit has logged it.
        let logged = store.lsn();
        let crashed = sim.crashed(&mut |_| 0);
        std::mem::forget(store);
        seen.borrow_mut().clear();
        let (store, t) = open(crashed);
        assert_eq!(store.lsn(), logged);
        follow(&store, &t);
        assert_eq!(ints(&seen.borrow()), [3]);
    }

    /// A store opened read-only while another has it open for writing sees what that
    /// one committed, its log included, refuses writes, and changes no file.
    #[test]
    fn a_store_opened_read_only_reads_what_the_writer_committed_and_changes_nothing() {
        let sim = disk::Sim::new();
        let writer = Store::open_on(
            Arc::new(sim.clone()),
            Some(Path::new("/store")),
            Options::new(Durability::Commit),
        )
        .unwrap();
        let t = writer.table("t", texts(&["v"])).unwrap();
        for id in 1..=3 {
            writer
                .put(&t, row(&[Value::Int(id), Value::Str("a".into())]), Put::Insert)
                .unwrap();
        }
        writer.checkpoint().unwrap();
        writer
            .put(&t, row(&[Value::Int(4), Value::Str("b".into())]), Put::Insert)
            .unwrap();
        let files = |sim: &Arc<disk::Sim>| -> Vec<(PathBuf, Vec<u8>)> {
            let mut found = Vec::new();
            for directory in ["/store", "/store/log"] {
                for name in sim.list(Path::new(directory)).unwrap() {
                    let path = Path::new(directory).join(name);
                    if let Ok(bytes) = sim.read(&path) {
                        found.push((path, bytes));
                    }
                }
            }
            found
        };
        let before = files(&sim);
        let options = Options {
            read_only: true,
            ..Options::new(Durability::Commit)
        };
        let reader = Store::open_on(Arc::new(sim.clone()), Some(Path::new("/store")), options).unwrap();
        let read = reader.table("t", texts(&["v"])).unwrap();
        let mut ids = Vec::new();
        read.scan(|_, values| {
            ids.push(values[0].owned());
            Ok(true)
        })
        .unwrap();
        assert_eq!(ids, (1..=4).map(Value::Int).collect::<Vec<_>>());
        let refused = reader
            .put(&read, row(&[Value::Int(5), Value::Null]), Put::Insert)
            .unwrap_err();
        assert!(
            format!("{refused}").contains("the store is open read-only"),
            "{refused}"
        );
        assert!(read
            .get(&read.key(&row(&[Value::Int(5), Value::Null])).unwrap())
            .unwrap()
            .is_none());
        reader.checkpoint().unwrap();
        drop(reader);
        assert!(files(&sim) == before);
        writer.put(&t, row(&[Value::Int(5), Value::Null]), Put::Insert).unwrap();
    }

    /// A cron run missed while no program had the store open is skipped, unless the
    /// schedule catches up, which runs it once. A schedule first made runs at its next
    /// time.
    #[test]
    fn a_missed_cron_run_runs_only_when_the_schedule_catches_up() {
        for (last, catch_up, runs) in [(None, false, 0), (Some(2), false, 0), (Some(2), true, 1)] {
            let store = Store::open(None, Durability::Commit).unwrap();
            if let Some(days) = last {
                store.seek(":schedule:nightly", (now() - days * 86_400_000_000) as u64);
            }
            let ran = Arc::new(Locked::new(0));
            let counted = ran.clone();
            let run: schedule::Run = Arc::new(move || {
                counted.set(counted.get() + 1);
                Ok(())
            });
            let when = schedule::When::parse("0 0 * * *", |_| Err(String::new())).unwrap();
            store.schedule("nightly", when, catch_up, run).unwrap();
            store.run_due().unwrap();
            assert_eq!(ran.get(), runs, "{last:?} {catch_up}");
        }
    }

    /// A store whose last commit is ahead of the clock by more than `Options::ahead`
    /// opens only without it, and its commits then keep that time.
    #[test]
    fn a_store_ahead_of_the_clock_opens_only_when_told_to() {
        let sim = disk::Sim::new();
        let store = on(&sim);
        let t = store.table("t", texts(&["v"])).unwrap();
        let ahead = now() + 7_200_000_000;
        store.time.set(ahead);
        store.put(&t, row(&[Value::Int(1), Value::Null]), Put::Insert).unwrap();
        drop(t);
        drop(store);
        let open = |ahead: Option<i64>| {
            let options = Options {
                ahead,
                ..Options::new(Durability::Commit)
            };
            Store::open_on(Arc::new(sim.clone()), Some(Path::new("/store")), options)
        };
        let error = open(Some(3_600_000_000)).err().unwrap();
        assert!(format!("{error:#}").contains("ahead of the clock"), "{error:#}");
        let store = open(None).unwrap();
        let t = store.table("t", texts(&["v"])).unwrap();
        store.put(&t, row(&[Value::Int(2), Value::Null]), Put::Insert).unwrap();
        assert_eq!(store.time.get(), ahead);
    }

    #[test]
    fn a_record_of_a_table_no_record_names_stops_the_open() {
        let sim = disk::Sim::new();
        let store = on(&sim);
        let ops = vec![Op::Delete {
            id: 7,
            key: vec![Value::Int(1)],
            before: Before::Unlogged,
        }];
        let record = Record {
            lsn: 1,
            at: 0,
            term: 1,
            confirmed: 0,
            tag: None,
            ops,
        };
        let files = store.files.clone().unwrap();
        let log = files.log.as_ref().unwrap();
        log.borrow_mut().append(&record, true, &log::Catalog::new).unwrap();
        let sim = sim.crashed(&mut |_| 0);
        drop(files);
        drop(store);
        let error = Store::open_on(
            Arc::new(sim.clone()),
            Some(Path::new("/store")),
            Options::new(Durability::Commit),
        )
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").contains("no record names the table 7"),
            "{error:#}"
        );
    }

    #[test]
    fn a_version_reads_its_pages_after_a_compaction_removed_their_file() {
        fn shared<T: Send + Sync>(_: &T) {}
        let sim = disk::Sim::new();
        let store = on(&sim);
        let t = store.table("t", texts(&["v"])).unwrap();
        let fill = |text: &str| {
            for id in 0..400 {
                let row = row(&[Value::Int(id), Value::Str(text.repeat(100).into())]);
                store.put(&t, row, Put::Upsert).unwrap();
            }
            store.checkpoint().unwrap();
        };
        let named = || store.files.as_ref().unwrap().data.borrow().0.clone();
        fill("a");
        let (version, file) = (t.parts[0].rows.pages.borrow().clone(), named());
        shared(&version);
        ["b", "c", "d", "e"].into_iter().for_each(fill);
        assert_ne!(named(), file);
        assert!(!sim.exists(&Path::new("/store").join(&file)));
        let mut rows = 0;
        for slot in version.values() {
            // Without the cache, the page is read from the file.
            cache::forget_page(slot.id);
            let page = t.parts[0].rows.page(slot).unwrap();
            for at in 0..page.len() {
                assert_eq!(t.row(page.entry(at)).unwrap()[1].text(), "a".repeat(100));
                rows += 1;
            }
        }
        assert_eq!(rows, 400);
    }

    #[test]
    fn a_page_whose_entry_has_no_key_is_damaged() {
        // One entry of two bytes, whose key is longer than the entry.
        let payload = [vec![0, 1], 2u32.to_le_bytes().to_vec(), vec![5, 0]].concat();
        assert!(Page::parsed(payload).is_err());
        let whole = [vec![0, 1], 2u32.to_le_bytes().to_vec(), vec![0, 0]].concat();
        assert_eq!(entry_key(Page::parsed(whole).unwrap().entry(0)), b"");
    }

    /// Writes at random to a table with a filtered unique index refuse what a map of
    /// the rows refuses, and leave the indexes holding what the rows give, through
    /// transactions that fail and pages that split.
    #[test]
    fn indexes_follow_the_rows_and_refuse_what_unique_refuses() {
        use crate::native::{Expr, Op as Operator};
        use crate::schema::{Index, Type};
        let schema = Arc::new(Schema {
            fields: vec![
                ("id".to_string(), Type::new(Kind::Integer)),
                (
                    "v".to_string(),
                    Type {
                        optional: true,
                        ..Type::new(Kind::Integer)
                    },
                ),
                ("pad".to_string(), Type::new(Kind::Text)),
            ],
            key: vec!["id".to_string()],
            indexes: vec![
                Index {
                    fields: vec!["v".to_string()],
                    unique: true,
                    filter: Some(Expr::Binary(
                        Operator::Ne,
                        Box::new(Expr::Column("v".to_string())),
                        Box::new(Expr::Nil),
                    )),
                },
                Index {
                    fields: vec!["pad".to_string(), "v".to_string()],
                    unique: false,
                    filter: None,
                },
            ],
            ..Schema::default()
        });
        let store = Store::open(None, Durability::None).unwrap();
        let table = store.table("t", schema).unwrap();
        let mut model: BTreeMap<i64, Option<i64>> = BTreeMap::new();
        let mut seed = 11u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        let row = |id: i64, v: Option<i64>, pad: usize| -> Row {
            let v = v.map_or(Value::Null, Value::Int);
            vec![Value::Int(id), v, Value::Str("p".repeat(pad).into())].into()
        };
        let taken = |model: &BTreeMap<i64, Option<i64>>, id: i64, v: Option<i64>| {
            v.is_some() && model.iter().any(|(other, held)| *other != id && *held == v)
        };
        for step in 0..4000 {
            let id = random(300) as i64;
            let v = (random(4) > 0).then(|| random(200) as i64);
            let pad = random(400) as usize;
            match random(10) {
                0..=5 => {
                    let result = store.put(&table, row(id, v, pad), Put::Upsert);
                    match taken(&model, id, v) {
                        true => assert!(
                            result.as_ref().is_err_and(|error| error.is::<Taken>()),
                            "step {step}: {result:?}"
                        ),
                        false => {
                            result.unwrap();
                            model.insert(id, v);
                        }
                    }
                }
                6 | 7 => {
                    let key = table.key(&row(id, None, 0)).unwrap();
                    assert_eq!(store.delete(&table, key).unwrap(), model.remove(&id).is_some());
                }
                _ => {
                    // A transaction of several writes, which fails part of the time, and
                    // whose own refusals end it.
                    let mut changed = model.clone();
                    let failing = random(3) == 0;
                    let writes: Vec<(i64, Option<i64>)> = (0..1 + random(5))
                        .map(|_| (random(300) as i64, (random(4) > 0).then(|| random(200) as i64)))
                        .collect();
                    let mut refused = false;
                    let result = store.transaction(|| {
                        for (id, v) in &writes {
                            if taken(&changed, *id, *v) {
                                refused = true;
                            }
                            store.put(&table, row(*id, *v, 10), Put::Upsert)?;
                            changed.insert(*id, *v);
                        }
                        if failing {
                            bail!("the transaction fails");
                        }
                        Ok(())
                    });
                    assert_eq!(result.is_ok(), !failing && !refused, "step {step}: {result:?}");
                    if result.is_ok() {
                        model = changed;
                    }
                }
            }
            if step % 97 == 0 || step == 3999 {
                table.check_indexes().unwrap();
                let mut held = BTreeMap::new();
                table
                    .scan(|_, values| {
                        let v = match values[1] {
                            Value::Int(v) => Some(v),
                            _ => None,
                        };
                        let Value::Int(id) = values[0] else {
                            panic!("an id is an integer")
                        };
                        held.insert(id, v);
                        Ok(true)
                    })
                    .unwrap();
                assert_eq!(held, model, "step {step}");
            }
        }
    }

    /// A page changed at random holds what a map changed the same way holds, in key
    /// order, through closed gaps, splits and both of the data file's forms.
    #[test]
    fn a_page_holds_what_it_was_given() {
        let mut model = BTreeMap::new();
        let mut pages = vec![Page::default()];
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        for step in 0..20_000 {
            let id = random(3000) as i64;
            let mut key = Vec::new();
            codec::key(&mut key, &Value::Int(id)).unwrap();
            let page = pages
                .iter()
                .rposition(|page| page.len() > 0 && page.key(0) <= key.as_slice())
                .unwrap_or(0);
            let row = [
                Value::Int(id),
                Value::Str(format!("row {step} {}", "x".repeat(random(200) as usize)).into()),
            ];
            if random(500) == 0 {
                let mut keys: Vec<_> = (0..random(400))
                    .map(|_| {
                        let mut key = Vec::new();
                        codec::key(&mut key, &Value::Int(random(3000) as i64)).unwrap();
                        key
                    })
                    .collect();
                keys.sort();
                keys.dedup();
                for page in &mut pages {
                    for (key, _) in page.remove_sorted(&keys) {
                        model.remove(&key);
                    }
                }
                pages.retain(|page| page.len() > 0);
                if pages.is_empty() {
                    pages.push(Page::default());
                }
                continue;
            }
            if random(500) == 0 {
                let at = random(pages.len() as u64) as usize;
                let mut wanted = Vec::new();
                for slot in 0..pages[at].len() {
                    if random(2) == 0 {
                        let key = pages[at].key(slot).to_vec();
                        let row = [Value::Int(step), Value::Str("y".repeat(random(400) as usize).into())];
                        wanted.push((key.clone(), entry(&key, &row), row.to_vec()));
                    }
                }
                let entries: Vec<_> = wanted
                    .iter()
                    .map(|(key, entry, _)| (key.clone(), entry.clone()))
                    .collect();
                let mut missing = entries.clone();
                missing.push((vec![255; 12], Vec::new()));
                let before = pages[at].encoded();
                assert!(pages[at].replace_sorted(&missing).is_err());
                assert_eq!(pages[at].encoded(), before);
                assert_eq!(pages[at].replace_sorted(&entries).unwrap().len(), entries.len());
                for (key, _, row) in wanted {
                    model.insert(key, row);
                }
                let pieces = std::mem::take(&mut pages[at]).pieces();
                pages.splice(at..=at, pieces);
                continue;
            }
            match (random(3), pages[page].find(&key)) {
                (0, Ok(at)) => {
                    pages[page].remove(at);
                    model.remove(&key);
                }
                (_, Ok(at)) => {
                    pages[page].replace(at, &entry(&key, &row));
                    model.insert(key, row.to_vec());
                }
                (_, Err(at)) => {
                    pages[page].insert(at, &entry(&key, &row));
                    model.insert(key, row.to_vec());
                }
            }
            if let Some(second) = pages[page].split() {
                pages.insert(page + 1, second);
            }
            if pages.len() > 1 && pages[page].len() == 0 {
                pages.remove(page);
            }
        }
        assert!(pages.len() > 4);
        let mut held = Vec::new();
        for page in &pages {
            assert!(page.gaps * 2 <= page.data.len() || page.gaps <= 4096);
            let page = Page::parsed(page.encoded()).unwrap();
            let mut older = Vec::new();
            codec::varint(&mut older, page.len() as u64);
            for at in 0..page.len() {
                older.extend_from_slice(page.entry(at));
            }
            assert_eq!(Page::parsed(older).unwrap().encoded(), page.encoded());
            for at in 0..page.len() {
                let mut reader = Reader::new(page.entry(at));
                let key = reader.bytes().unwrap().to_vec();
                let width = reader.varint().unwrap();
                let row: Vec<_> = (0..width).map(|_| reader.value().unwrap()).collect();
                held.push((key, row));
            }
        }
        assert_eq!(held, model.into_iter().collect::<Vec<_>>());
    }
}

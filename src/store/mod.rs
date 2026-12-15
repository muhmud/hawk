//! Stores: a directory of tables, each holding rows by key in pages, with one
//! write-ahead log for them all, so a commit that changes several tables is replayed
//! whole or not at all.
//!
//! Glossary:
//!   store       the directory: `manifest`, the data file it names, `log` and `lock`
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
//!               write copies whatever a version still holds
//!   checkpoint  writing the dirty pages at the end of the data file, then a new
//!               manifest that names every page, swapped in by a rename, and then
//!               emptying the log
//!   pending     changes in the log to a table the program has not declared yet
//!
//! Opening rolls forward only: the manifest, then the log records after its LSN. Only
//! committed changes are logged, so nothing is undone. A transaction's changes are
//! undone in memory if it fails.
//!
//! NOTE: everything here runs on the program's thread. A `Table` is not shared with
//! other threads.

pub mod codec;
pub mod log;

use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::Bound;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};

use self::codec::Reader;
use self::log::{Log, Op, Record};
use crate::bits::Bits;
use crate::blocks::cache;
use crate::schema::{Fill, Kind, Problem, Schema};
use crate::stage::Slice;
use crate::value::Value;

/// A row of a table, with the fields of its schema in their order.
pub type Row = Arc<[Value<'static>]>;

/// The most bytes of entries a page holds before it is split.
const PAGE_BYTES: usize = 32 << 10;

/// The size of the log, and of the dirty pages, past which a commit is followed by a
/// checkpoint. The dirty pages are measured every 1024 commits, and every 1024 changes
/// of a transaction of a store in memory; see `dirty_limit()`.
const LOG_BYTES: u64 = 64 << 20;
const DIRTY_BYTES: usize = 64 << 20;

/// The dirty pages past which they are written: `DIRTY_BYTES`, or half of `--memory`
/// if that is less.
fn dirty_limit() -> usize {
    DIRTY_BYTES.min(cache::held().1 / 2)
}

const MAGIC: &[u8; 8] = b"HAWKST01";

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
    /// The page that the data file holds as `payload`: the count of entries as a
    /// varint, then the entries in key order.
    fn parsed(payload: Vec<u8>) -> Result<Page> {
        let mut reader = Reader::new(&payload);
        let count = reader.varint()? as usize;
        let mut slots = Vec::with_capacity(count);
        let mut start = payload.len() - reader.rest().len();
        for _ in 0..count {
            reader.bytes()?;
            for _ in 0..reader.varint()? {
                reader.skip()?;
            }
            let end = payload.len() - reader.rest().len();
            slots.push((start as u32, (end - start) as u32));
            start = end;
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
        let mut out = Vec::with_capacity(self.data.len() - self.gaps + 8);
        codec::varint(&mut out, self.slots.len() as u64);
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
    /// Where the page was last written, if it was.
    place: Cell<Option<Place>>,
    dirty: RefCell<Option<Arc<Page>>>,
}

impl Slot {
    fn dirty(page: Page) -> Rc<Slot> {
        Rc::new(Slot {
            id: cache::number(),
            place: Cell::new(None),
            dirty: RefCell::new(Some(Arc::new(page))),
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        cache::forget_page(self.id);
    }
}

type Index = BTreeMap<Vec<u8>, Rc<Slot>>;

/// The files of a store, which its tables read pages from. A store in memory has a
/// data file in a directory of its own under `--temp-dir`, removed when it is dropped,
/// and no log, lock or manifest.
struct Files {
    directory: PathBuf,
    /// The data file's name and the file.
    data: RefCell<(String, File)>,
    /// The log, which a store in memory lacks.
    log: Option<RefCell<Log>>,
    /// Data files that a compaction replaced, removed once a manifest no longer names
    /// them.
    old: RefCell<Vec<PathBuf>>,
    /// Held for as long as the store is open, so that no other process opens it.
    _lock: Option<File>,
}

impl Drop for Files {
    fn drop(&mut self) {
        if self.log.is_none() {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}

pub struct Table {
    pub name: String,
    pub schema: Rc<Schema>,
    /// The pages by their first key. A read clones the `Rc`; see the glossary.
    index: RefCell<Rc<Index>>,
    /// The scans running, whose versions may hold pages that only the data file has.
    reading: Cell<usize>,
    files: Option<Rc<Files>>,
}

/// How a write treats a row whose key the table has.
#[derive(Clone, Copy, PartialEq)]
pub enum Put {
    /// Fails if the key is there.
    Insert,
    /// Fails if it is not.
    Update,
    Upsert,
}

impl Table {
    /// The row whose key is `key`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Row>> {
        let index = self.index.borrow().clone();
        let Some((_, slot)) = index
            .range::<[u8], _>((Bound::Unbounded, Bound::Included(key)))
            .next_back()
        else {
            return Ok(None);
        };
        let page = self.page(slot)?;
        match page.find(key) {
            Ok(at) => Ok(Some(self.row(page.entry(at))?)),
            Err(_) => Ok(None),
        }
    }

    /// Calls `each` with the key and fields of every row in key order, as the table is
    /// when the call begins. Text is borrowed from the page.
    pub fn scan(&self, mut each: impl FnMut(&[u8], &[Value<'_>]) -> Result<bool>) -> Result<()> {
        struct Reading<'a>(&'a Cell<usize>);
        impl Drop for Reading<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }
        self.reading.set(self.reading.get() + 1);
        let _reading = Reading(&self.reading);
        let index = self.index.borrow().clone();
        for slot in index.values() {
            let page = self.page(slot)?;
            let mut values = Vec::with_capacity(self.schema.fields.len());
            for at in 0..page.len() {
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
    pub fn pages(&self, mut each: impl FnMut(&Columns<'_>) -> Result<bool>) -> Result<()> {
        struct Reading<'a>(&'a Cell<usize>);
        impl Drop for Reading<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }
        self.reading.set(self.reading.get() + 1);
        let _reading = Reading(&self.reading);
        let index = self.index.borrow().clone();
        for slot in index.values() {
            let page = self.page(slot)?;
            let columns = Columns::new(self, &page)?;
            let more = each(&columns);
            if let Some(error) = columns.failure.take() {
                return Err(error);
            }
            if !more? {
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
        Ok(key)
    }

    fn row(&self, entry: &[u8]) -> Result<Row> {
        let mut values = Vec::new();
        self.values(entry, &mut values)?;
        Ok(values.iter().map(Value::owned).collect())
    }

    /// The page of `slot`, read from the data file if the cache has let it go.
    fn page(&self, slot: &Slot) -> Result<Arc<Page>> {
        if let Some(page) = slot.dirty.borrow().as_ref() {
            return Ok(page.clone());
        }
        if let Some(page) = cache::page(slot.id).and_then(|page| page.downcast::<Page>().ok()) {
            return Ok(page);
        }
        let place = slot.place.get().expect("a clean page has a place");
        let files = self.files.as_ref().expect("a clean page has a data file");
        let payload = read(&files.data.borrow().1, place)?;
        let page = Arc::new(Page::parsed(payload).with_context(|| format!("{}: a page is damaged", self.name))?);
        cache::hold_page(slot.id, page.clone() as Arc<dyn Any + Send + Sync>, page.bytes())?;
        Ok(page)
    }

    /// Puts `entry`, whose key is `key`, as `put` says, and gives the entry it
    /// replaced.
    fn put(&self, key: Vec<u8>, entry: Vec<u8>, put: Put) -> Result<Option<Vec<u8>>> {
        let mut index = self.index.borrow_mut();
        let index = Rc::make_mut(&mut index);
        // A key at or past the first of the last page, as appends are, needs one
        // comparison here and no search.
        let placed = match index.last_key_value() {
            Some((first, slot)) if key.as_slice() >= first.as_slice() => Some((first, slot)),
            _ => index
                .range::<[u8], _>((Bound::Unbounded, Bound::Included(key.as_slice())))
                .next_back()
                .or_else(|| index.iter().next()),
        };
        let (first, slot) = match placed {
            Some((first, slot)) => (first.clone(), slot.clone()),
            None => {
                if put == Put::Update {
                    bail!("no row has this key");
                }
                let mut page = Page::default();
                page.insert(0, &entry);
                index.insert(key, Slot::dirty(page));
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
        let starts = page.key(0).to_vec();
        if starts == first {
            *slot.dirty.borrow_mut() = Some(Arc::new(page));
        } else {
            index.remove(&first);
            *slot.dirty.borrow_mut() = Some(Arc::new(page));
            index.insert(starts, slot);
        }
        if let Some(page) = split {
            index.insert(page.key(0).to_vec(), Slot::dirty(page));
        }
        Ok(old)
    }

    /// Removes the row whose key is `key`, and gives its entry.
    fn remove(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut index = self.index.borrow_mut();
        let index = Rc::make_mut(&mut index);
        let Some((first, slot)) = index
            .range::<[u8], _>((Bound::Unbounded, Bound::Included(key)))
            .next_back()
            .map(|(first, slot)| (first.clone(), slot.clone()))
        else {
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
            _ if page.key(0) == first.as_slice() => *slot.dirty.borrow_mut() = Some(Arc::new(page)),
            _ => {
                let starts = page.key(0).to_vec();
                index.remove(&first);
                *slot.dirty.borrow_mut() = Some(Arc::new(page));
                index.insert(starts, slot);
            }
        }
        Ok(Some(old))
    }

    /// The page of `slot`, which starts at `first`, taken to be changed, and the slot
    /// to give it back to. `slot` is the index's, cloned once, so a slot that a version
    /// holds too has more than two owners: it is replaced by a new one, so that the
    /// version keeps its page. A page that a reader holds is copied.
    ///
    /// NOTE: the slot holds no page until the caller gives it back, so a caller fails
    /// before it calls this, not after.
    fn writable(&self, index: &mut Index, first: &[u8], slot: Rc<Slot>) -> Result<(Page, Rc<Slot>)> {
        if Rc::strong_count(&slot) > 2 {
            let page = (*self.page(&slot)?).clone();
            let fresh = Rc::new(Slot {
                id: cache::number(),
                place: Cell::new(None),
                dirty: RefCell::new(None),
            });
            index.insert(first.to_vec(), fresh.clone());
            return Ok((page, fresh));
        }
        let taken = slot.dirty.borrow_mut().take();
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
        self.index
            .borrow()
            .values()
            .filter_map(|slot| slot.dirty.borrow().as_ref().map(|page| page.bytes()))
            .sum()
    }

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

/// `row`, a row of `table`, as an object, as the log holds it.
pub fn object(table: &Table, row: &[Value<'static>]) -> Value<'static> {
    let fields = table
        .schema
        .fields
        .iter()
        .map(|(name, _)| name.clone())
        .zip(row.iter().cloned());
    Value::Object(fields.collect::<Vec<_>>().into())
}

/// The rows of a page, by column; see `Table::pages()`. A field is decoded when it is
/// asked for: a column of numbers once for every row, any other value row by row.
pub struct Columns<'p> {
    table: &'p Table,
    page: &'p Page,
    /// The fields of the schema, which every row has, though an entry written before
    /// a field was added holds fewer.
    width: usize,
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
    fn new(table: &'p Table, page: &'p Page) -> Result<Columns<'p>> {
        let width = table.schema.fields.len();
        let mut starts = Vec::with_capacity(page.len() * width);
        for at in 0..page.len() {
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
            starts,
            numbers: (0..width).map(|_| OnceCell::new()).collect(),
            failure: RefCell::new(None),
        })
    }

    pub fn rows(&self) -> usize {
        self.page.len()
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

    fn numbers(&self, field: usize) -> Option<&Numbers> {
        self.numbers[field]
            .get_or_init(|| {
                let rows = self.rows();
                let mut nulls = None::<Bits>;
                let null = |nulls: &mut Option<Bits>, row| nulls.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                let first = (rows > 0).then(|| self.decoded(field, 0));
                match first? {
                    Value::Float(_) => {
                        let mut floats = Vec::with_capacity(rows);
                        for row in 0..rows {
                            match self.decoded(field, row) {
                                Value::Float(float) => floats.push(float),
                                Value::Null => {
                                    null(&mut nulls, row);
                                    floats.push(0.0);
                                }
                                _ => return None,
                            }
                        }
                        Some(Numbers::Float(floats, nulls))
                    }
                    Value::Int(_) | Value::Null => {
                        let mut ints = Vec::with_capacity(rows);
                        for row in 0..rows {
                            match self.decoded(field, row) {
                                Value::Int(int) => ints.push(int),
                                Value::Null => {
                                    null(&mut nulls, row);
                                    ints.push(0);
                                }
                                _ => return None,
                            }
                        }
                        Some(Numbers::Int(ints, nulls))
                    }
                    _ => None,
                }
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

/// When a commit waits for the log to reach the disk.
#[derive(Clone, Copy, PartialEq)]
pub enum Durability {
    /// Before the commit returns.
    Commit,
    /// Never; the system writes it when it will.
    None,
}

/// A change's table and key, and the entry it replaced, if any.
type Undo = (Rc<Table>, Vec<u8>, Option<Vec<u8>>);

struct Transaction {
    ops: Vec<Op>,
    /// The entry each change replaced, to put back if the transaction fails.
    undo: Vec<Undo>,
}

pub struct Store {
    files: Option<Rc<Files>>,
    sync: Durability,
    tables: RefCell<BTreeMap<String, Rc<Table>>>,
    kept: RefCell<BTreeMap<String, Kept>>,
    pending: RefCell<HashMap<String, Vec<Op>>>,
    /// The LSN of the last commit.
    lsn: Cell<u64>,
    transaction: RefCell<Option<Transaction>>,
}

impl Store {
    /// The store in `directory`, made if there is none, or one in memory for `None`.
    pub fn open(directory: Option<&Path>, sync: Durability) -> Result<Store> {
        let mut store = Store {
            files: None,
            sync,
            tables: RefCell::default(),
            kept: RefCell::default(),
            pending: RefCell::default(),
            lsn: Cell::new(0),
            transaction: RefCell::new(None),
        };
        let Some(directory) = directory else {
            let directory = cache::directory().join(format!("hawk-store-{}-{}", std::process::id(), cache::number()));
            std::fs::create_dir_all(&directory).with_context(|| format!("cannot make {}", directory.display()))?;
            let file = OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .open(directory.join("data.0"))?;
            store.files = Some(Rc::new(Files {
                directory,
                data: RefCell::new(("data.0".to_string(), file)),
                log: None,
                old: RefCell::default(),
                _lock: None,
            }));
            return Ok(store);
        };
        std::fs::create_dir_all(directory).with_context(|| format!("cannot make {}", directory.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("lock"))?;
        lock.try_lock()
            .map_err(|_| anyhow!("{} is open in another process", directory.display()))?;
        let manifest = directory.join("manifest");
        let mut data = "data.0".to_string();
        if manifest.exists() {
            let bytes = std::fs::read(&manifest)?;
            let (lsn, name, kept) = manifested(&bytes).with_context(|| format!("{} is damaged", manifest.display()))?;
            store.lsn.set(lsn);
            data = name;
            *store.kept.borrow_mut() = kept;
        }
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(directory.join(&data))?;
        let (log, records) = Log::open(&directory.join("log"))?;
        let checkpointed = store.lsn.get();
        for record in records.into_iter().filter(|record| record.lsn > checkpointed) {
            store.lsn.set(record.lsn);
            for op in record.ops {
                store
                    .pending
                    .borrow_mut()
                    .entry(op.table().to_string())
                    .or_default()
                    .push(op);
            }
        }
        store.files = Some(Rc::new(Files {
            directory: directory.to_path_buf(),
            data: RefCell::new((data, file)),
            log: Some(RefCell::new(log)),
            old: RefCell::default(),
            _lock: Some(lock),
        }));
        Ok(store)
    }

    /// Declares the table `name` with `schema`, whose rows are those stored, changed by
    /// the log. Stored rows whose fields differ from the schema's are filled in by it
    /// again; a field the schema lacks fails.
    pub fn table(&self, name: &str, schema: Rc<Schema>) -> Result<Rc<Table>> {
        if schema.key.is_empty() {
            bail!("{name}: a table's schema has a key, e.g. schema({{ ... }}, {{ key = \"id\" }})");
        }
        if self.tables.borrow().contains_key(name) {
            bail!("{name}: the table is declared already");
        }
        let table = Rc::new(Table {
            name: name.to_string(),
            schema: schema.clone(),
            index: RefCell::new(Rc::default()),
            reading: Cell::new(0),
            files: self.files.clone(),
        });
        let kept = self.kept.borrow_mut().remove(name);
        if let Some(kept) = kept {
            let fields = table.fields();
            let slots = kept.pages.iter().map(|(first, place)| {
                let slot = Rc::new(Slot {
                    id: cache::number(),
                    place: Cell::new(Some(*place)),
                    dirty: RefCell::new(None),
                });
                (first.clone(), slot)
            });
            *table.index.borrow_mut() = Rc::new(slots.collect());
            if kept.fields != fields {
                self.migrate(&table, &kept.fields)?;
            }
        }
        let pending = self.pending.borrow_mut().remove(name).unwrap_or_default();
        for op in pending {
            match op {
                Op::Put { row, .. } => {
                    let row = self.filled(&table, &row)?;
                    let key = table.key(&row)?;
                    table.put(key.clone(), entry(&key, &row), Put::Upsert)?;
                }
                Op::Delete { key, .. } => {
                    table.remove(&key)?;
                }
                Op::Row { row, .. } => {
                    let key = table.key(&row)?;
                    table.put(key.clone(), entry(&key, &row), Put::Upsert)?;
                }
            }
        }
        self.serials(&table)?;
        self.tables.borrow_mut().insert(name.to_string(), table.clone());
        Ok(table)
    }

    /// Rewrites every row of `table`, stored with `fields`, as its schema fills it.
    fn migrate(&self, table: &Table, fields: &[String]) -> Result<()> {
        let mut rows = Vec::new();
        let index = table.index.borrow().clone();
        for slot in index.values() {
            let payload = read(
                &self.files.as_ref().expect("stored pages have files").data.borrow().1,
                slot.place.get().expect("a stored page has a place"),
            )?;
            let mut reader = Reader::new(&payload);
            for _ in 0..reader.varint()? {
                reader.bytes()?;
                let width = reader.varint()? as usize;
                let mut object = Vec::with_capacity(width);
                for name in fields.iter().take(width) {
                    object.push((name.clone(), reader.value()?));
                }
                rows.push(Value::Object(object.into()));
            }
        }
        *table.index.borrow_mut() = Rc::default();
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
            next.set(next.get().max(largest + 1));
        }
        Ok(())
    }

    /// Puts `row` into `table` as `put` says, as a commit of its own or as part of the
    /// transaction running. A serial field's sequence goes on after the value `row`
    /// gives it.
    pub fn put(&self, table: &Rc<Table>, row: Row, put: Put) -> Result<()> {
        let key = table.key(&row)?;
        let old = table.put(key.clone(), entry(&key, &row), put)?;
        for ((_, kind), value) in table.schema.fields.iter().zip(row.iter()) {
            if let (Some(Fill::Serial(next)), Value::Int(value)) = (&kind.default, value) {
                next.set(next.get().max(value + 1));
            }
        }
        let op = Op::Row {
            table: table.clone(),
            row,
        };
        self.changed(table, key, old, op)
    }

    /// Removes the row of `table` whose key is `key`, and gives whether there was one.
    pub fn delete(&self, table: &Rc<Table>, key: Vec<u8>) -> Result<bool> {
        let Some(old) = table.remove(&key)? else {
            return Ok(false);
        };
        let op = Op::Delete {
            table: table.name.clone(),
            key: key.clone(),
        };
        self.changed(table, key, Some(old), op)?;
        Ok(true)
    }

    fn changed(&self, table: &Rc<Table>, key: Vec<u8>, old: Option<Vec<u8>>, op: Op) -> Result<()> {
        if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
            transaction.ops.push(op);
            transaction.undo.push((table.clone(), key, old));
            let spilling = self.files.as_ref().is_some_and(|files| files.log.is_none());
            if spilling && transaction.undo.len().is_multiple_of(1024) && self.dirty() > dirty_limit() {
                self.write_pages(false)?;
            }
            return Ok(());
        }
        if let Err(error) = self.commit(vec![op]) {
            undo(vec![(table.clone(), key, old)]);
            return Err(error);
        }
        Ok(())
    }

    /// Logs `ops` as one record, and checkpoints once the log or the dirty pages are
    /// large.
    fn commit(&self, ops: Vec<Op>) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let Some(files) = &self.files else {
            return Ok(());
        };
        let lsn = self.lsn.get() + 1;
        self.lsn.set(lsn);
        let logged = match &files.log {
            Some(log) => {
                let record = Record { lsn, ops };
                log.borrow_mut().append(&record, self.sync == Durability::Commit)?;
                log.borrow().len()
            }
            None => 0,
        };
        if logged > LOG_BYTES || (lsn.is_multiple_of(1024) && self.dirty() > dirty_limit()) {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Runs `body` as one transaction: its changes are one commit if it succeeds, and
    /// are undone if it fails. A transaction within one is part of it, whose changes
    /// alone are undone if it fails, e.g. when the outer one catches its error.
    pub fn transaction<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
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
            undo: Vec::new(),
        });
        let result = body();
        let transaction = self
            .transaction
            .borrow_mut()
            .take()
            .expect("the transaction is running");
        let result = result.and_then(|value| self.commit(transaction.ops).map(|()| value));
        if result.is_err() {
            undo(transaction.undo);
        }
        result
    }

    /// Writes the dirty pages and a manifest naming every page, then empties the log.
    /// Does nothing while a transaction runs, or while the log holds changes to a table
    /// the program has not declared. A store in memory only writes its dirty pages, so
    /// that the run's cache can let them go.
    pub fn checkpoint(&self) -> Result<()> {
        let Some(files) = &self.files else {
            return Ok(());
        };
        let durable = files.log.is_some();
        if durable && (self.pending.borrow().values().any(|ops| !ops.is_empty()) || self.transaction.borrow().is_some())
        {
            return Ok(());
        }
        self.write_pages(durable)
    }

    /// The bytes of the dirty pages of every table.
    fn dirty(&self) -> usize {
        self.tables.borrow().values().map(|table| table.dirty()).sum()
    }

    /// Writes the dirty pages, compacts the data file if it is large, and, with
    /// `durable`, syncs it, writes the manifest and empties the log.
    fn write_pages(&self, durable: bool) -> Result<()> {
        let Some(files) = &self.files else {
            return Ok(());
        };
        let tables = self.tables.borrow();
        let data = files.data.borrow();
        let file = &data.1;
        let mut end = file.metadata()?.len();
        let mut live = 0u64;
        for table in tables.values() {
            for slot in table.index.borrow().values() {
                let Some(page) = slot.dirty.borrow_mut().take() else {
                    live += u64::from(slot.place.get().map_or(0, |place| place.length));
                    continue;
                };
                let payload = page.encoded();
                let framed = log::frame(&payload);
                file.write_all_at(&framed, end)?;
                slot.place.set(Some(Place {
                    offset: end,
                    length: framed.len() as u32,
                }));
                end += framed.len() as u64;
                live += framed.len() as u64;
                cache::hold_page(slot.id, page.clone() as Arc<dyn Any + Send + Sync>, page.bytes())?;
            }
        }
        for kept in self.kept.borrow().values() {
            live += kept.pages.iter().map(|(_, place)| u64::from(place.length)).sum::<u64>();
        }
        if durable {
            file.sync_all()?;
        }
        drop(data);
        let reading = tables.values().any(|table| table.reading.get() > 0);
        if end > 2 * live + (4 << 20) && !reading {
            self.compact(files, &tables, durable)?;
        }
        let Some(log) = &files.log else {
            for old in files.old.borrow_mut().drain(..) {
                let _ = std::fs::remove_file(old);
            }
            return Ok(());
        };
        self.manifest(files, &tables)?;
        log.borrow_mut().reset()
    }

    /// Copies every page into a new data file, which the next manifest names, leaving
    /// out the pages no manifest will name again.
    ///
    /// NOTE: the old file is removed, so this waits until no scan is running. A scan's
    /// version may hold a page that the tables no longer do.
    fn compact(&self, files: &Files, tables: &BTreeMap<String, Rc<Table>>, durable: bool) -> Result<()> {
        let data = files.data.borrow();
        let (old_name, old) = (&data.0, &data.1);
        let number: u64 = old_name.trim_start_matches("data.").parse().unwrap_or(0) + 1;
        let name = format!("data.{number}");
        let path = files.directory.join(&name);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.set_len(0)?;
        let mut end = 0u64;
        let mut copy = |place: Place| -> Result<Place> {
            let mut bytes = vec![0; place.length as usize];
            old.read_exact_at(&mut bytes, place.offset)?;
            file.write_all_at(&bytes, end)?;
            let moved = Place {
                offset: end,
                length: place.length,
            };
            end += u64::from(place.length);
            Ok(moved)
        };
        for table in tables.values() {
            for slot in table.index.borrow().values() {
                if let Some(place) = slot.place.get() {
                    slot.place.set(Some(copy(place)?));
                }
            }
        }
        for kept in self.kept.borrow_mut().values_mut() {
            for (_, place) in &mut kept.pages {
                *place = copy(*place)?;
            }
        }
        if durable {
            file.sync_all()?;
        }
        let old_path = files.directory.join(old_name);
        drop(data);
        *files.data.borrow_mut() = (name, file);
        files.old.borrow_mut().push(old_path);
        Ok(())
    }

    /// Writes the manifest of the pages as they are now, by a rename.
    fn manifest(&self, files: &Files, tables: &BTreeMap<String, Rc<Table>>) -> Result<()> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.lsn.get().to_le_bytes());
        codec::text(&mut out, &files.data.borrow().0);
        let kept = self.kept.borrow();
        codec::varint(&mut out, (tables.len() + kept.len()) as u64);
        let mut write = |name: &str, fields: &[String], pages: Vec<(Vec<u8>, Place)>| {
            codec::text(&mut out, name);
            codec::varint(&mut out, fields.len() as u64);
            for field in fields {
                codec::text(&mut out, field);
            }
            codec::varint(&mut out, pages.len() as u64);
            for (first, place) in pages {
                codec::varint(&mut out, first.len() as u64);
                out.extend_from_slice(&first);
                out.extend_from_slice(&place.offset.to_le_bytes());
                out.extend_from_slice(&place.length.to_le_bytes());
            }
        };
        for table in tables.values() {
            let pages = table
                .index
                .borrow()
                .iter()
                .map(|(first, slot)| (first.clone(), slot.place.get().expect("a checkpoint writes every page")))
                .collect();
            write(&table.name, &table.fields(), pages);
        }
        for (name, kept) in kept.iter() {
            write(name, &kept.fields, kept.pages.clone());
        }
        let framed = log::frame(&out);
        let temporary = files.directory.join("manifest.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&framed)?;
        file.sync_all()?;
        std::fs::rename(&temporary, files.directory.join("manifest"))?;
        File::open(&files.directory)?.sync_all()?;
        for old in files.old.borrow_mut().drain(..) {
            let _ = std::fs::remove_file(old);
        }
        Ok(())
    }
}

impl Drop for Store {
    /// Checkpoints, so that the next open has no log to replay. A failure leaves the
    /// log, which that open replays.
    fn drop(&mut self) {
        if self.files.as_ref().is_none_or(|files| files.log.is_none()) {
            return;
        }
        if let Err(error) = self.checkpoint() {
            eprintln!("hawk: cannot checkpoint the store: {error:#}");
        }
    }
}

/// Puts back the entry `undo` says each change replaced, last first.
fn undo(undo: Vec<Undo>) {
    for (table, key, old) in undo.into_iter().rev() {
        let _ = match old {
            Some(entry) => table.put(key, entry, Put::Upsert).map(|_| ()),
            None => table.remove(&key).map(|_| ()),
        };
    }
}

/// The payload of the frame at `place` in `file`.
fn read(file: &File, place: Place) -> Result<Vec<u8>> {
    let mut bytes = vec![0; place.length as usize];
    file.read_exact_at(&mut bytes, place.offset)?;
    match log::framed(&bytes) {
        Some((payload, _)) => Ok(payload.to_vec()),
        None => bail!("a page at byte {} of the data file is damaged", place.offset),
    }
}

/// The LSN, the data file's name and the tables of a manifest.
fn manifested(bytes: &[u8]) -> Result<(u64, String, BTreeMap<String, Kept>)> {
    let (payload, _) = log::framed(bytes).ok_or_else(|| anyhow!("its checksum is wrong"))?;
    let mut reader = Reader::new(payload);
    for byte in MAGIC {
        if reader.byte()? != *byte {
            bail!("it is not a hawk store's manifest");
        }
    }
    let lsn = reader.u64()?;
    let data = reader.text()?.to_string();
    let mut tables = BTreeMap::new();
    for _ in 0..reader.varint()? {
        let name = reader.text()?.to_string();
        let fields = (0..reader.varint()?)
            .map(|_| reader.text().map(str::to_string))
            .collect::<Result<_>>()?;
        let mut pages = Vec::new();
        for _ in 0..reader.varint()? {
            let first = reader.bytes()?.to_vec();
            let offset = reader.u64()?;
            let length = reader.u32()?;
            pages.push((first, Place { offset, length }));
        }
        tables.insert(name, Kept { fields, pages });
    }
    Ok((lsn, data, tables))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page changed at random holds what a map changed the same way holds, in key
    /// order, through closed gaps, splits and the data file's form.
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

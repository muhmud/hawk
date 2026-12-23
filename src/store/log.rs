//! The log of a store: one record for each commit, appended before the commit is
//! acknowledged, and replayed over the last checkpoint when the store opens. The log is
//! a directory of segments, which a checkpoint or the retention removes whole.
//!
//! Glossary:
//!   record   a commit's changes, framed as `[length u32][crc32 u32][payload]`, where
//!            the payload is the LSN, the commit's time, its tag and the changes
//!   LSN      the number of a record, which rises by one each commit
//!   term     a record's term, and `confirmed`, the LSN up to which commits stood as it was
//!            made; see `mirror`
//!   time     when a commit was made, in microseconds since 1970 UTC. A record's time
//!            is never before that of the record ahead of it; see `Store::commit()`
//!   tag      a name a transaction gives its commit, e.g. `"checkout"`, or none
//!   id       the number a table is logged by, e.g. `Delete { id: 3, .. }`. A `Table`
//!            op names it, and a row's values are in the order of the fields its last
//!            `Table` op gives
//!   before   the row a change replaced, e.g. the row an update changed or a delete
//!            removed, which the store logs when it keeps its log; see `Before`
//!   segment  a file of the log, `<first LSN>.log`, e.g. `00000000000000000042.log`.
//!            Its first frame is its header: `MAGIC`, `FORMAT`, the store's id, its
//!            first LSN and time, and the catalog, each table's id, name, fields and
//!            key fields, so that a segment can be read without the store
//!   open     the segment records are appended to. The others are closed, and change
//!            no more
//!   zipped   a closed segment as `close()` compresses it, `<first LSN>.hlog`: the
//!            same header, then frames of zstd, each the record frames of about
//!            `FRAME` bytes, then a footer frame of the last record's LSN and time,
//!            and each zstd frame's first LSN, time and offset, then the footer's
//!            offset as a u64 and `END`. It is written as `.hlog.tmp` and renamed,
//!            and the `.log` is removed after, so a crash may leave both, and the
//!            log keeps the `.hlog` only if it reads whole
//!   reader   a program that reads the records in order, e.g. `shop:reader("archive")`.
//!            A named reader's position, the LSN it has handled, is logged as a
//!            `Reader` op in the next record, and the manifest holds it. A record its
//!            handler makes carries a `Reader` op with `own`, so that it skips it
//!   torn     a record that a crash cut short, so its length or its CRC is wrong. It
//!            and anything after it are cut off the open segment when the log is
//!            opened. A record whose CRC is right but that does not decode is not torn,
//!            and the log does not open; nor does one torn in a closed segment. A last
//!            segment whose header is torn is removed, as `Log::begin()` syncs the
//!            header before a record is written
//!   reserved the bytes of the open segment past the records, zeros that `reserve()`
//!            puts there ahead, so that the sync of an append writes the record alone. They
//!            start where a length is 0, as no record is empty
//!   keep     how long records are kept once a checkpoint holds them; see `Settings`.
//!            Without it, a checkpoint removes every segment
//!   pending  a log whose last records are written but not yet synced, while syncs are
//!            deferred; see `defer()`
//!   failed   a log whose write could not be undone, or whose sync failed, so what its
//!            file holds is unknown. It takes no more records until the store is opened
//!            again
//!
//! Group commit: while hawk serves, a commit's sync is deferred. `begin_sync()` syncs every
//! pending log on a thread of its own while the program goes on, and `sync_pending()` waits
//! for that. At most one sync runs and one waits, which covers the commits of every Lua up to
//! when it starts, so that Luas share syncs. The replies that may show a commit are sent once either has
//! ended, so no client hears of a commit before it is on disk; see `script::serve`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

use anyhow::{bail, ensure, Context, Result};

use super::codec::{self, Reader};
use super::disk::{Disk, Handle};
use super::feed::{self, Tail};
use super::prepared::Prepared;
use crate::value::Value;

/// A change to a table or to one of its rows.
#[derive(Clone)]
pub enum Op {
    /// From this record on, the table `id` is named `name`, and its rows are logged
    /// with `fields`, in their order. `key` names its key fields.
    Table { id: u64, table: Entry },
    /// From this record on, no table has the id `id`. Its rows are removed before it
    /// in the same record; see `Store::upgrade()`.
    Drop { id: u64 },
    /// A row's values, which add or replace the row with its key.
    Put {
        id: u64,
        values: Vec<Value<'static>>,
        before: Before,
    },
    /// The removal of the row whose key fields have the values `key`, in the order of
    /// the table's `key`.
    Delete {
        id: u64,
        key: Vec<Value<'static>>,
        before: Before,
    },
    /// A row of a declared table, which is logged as a `Put`, so that a write need not
    /// copy its values.
    Row {
        table: Arc<super::Table>,
        row: super::Row,
        before: Before,
    },
    /// The removal of the row of a declared table whose key is `key`, which a commit
    /// logs as a `Delete`; see `Store::commit()`.
    Remove { table: Arc<super::Table>, key: Vec<u8> },
    /// The reader `name` has handled the records up to `lsn`. With `own`, the record
    /// is one its handler made; see `reader` in the glossary.
    Reader { name: String, lsn: u64, own: bool },
    /// A transaction that has run, whose rows are put once it is committed; see `prepared`.
    Prepare(Box<Prepared>),
    /// The transaction prepared as `id` is committed, by the rows of the same record, or
    /// rolled back.
    Ended { id: String },
    /// Rows added to the column table `name`, or deleted from it, with its fields and key
    /// fields, for readers of the log. The table's tables of rows hold what it has, so
    /// replay passes over it; see `store::columns`.
    Columns {
        name: String,
        fields: Vec<String>,
        key: Vec<String>,
        rows: Vec<Vec<Value<'static>>>,
        deleted: bool,
    },
}

/// What a change replaced; see `before` in the glossary.
#[derive(Clone, Debug, PartialEq)]
pub enum Before {
    /// No row, as an insert replaces.
    Nothing,
    /// A row the store did not log.
    Unlogged,
    Row(Vec<Value<'static>>),
}

/// A table as the log names it: its name, its fields in the order its rows are logged
/// with, its key fields, and its shape as JSON text; see `store::shape`.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub fields: Vec<String>,
    pub key: Vec<String>,
    pub shape: String,
}

#[derive(Clone)]
pub struct Record {
    pub lsn: u64,
    /// See `time` in the glossary.
    pub at: i64,
    /// See `term` in the glossary.
    pub term: u64,
    pub confirmed: u64,
    pub tag: Option<String>,
    pub ops: Vec<Op>,
}

/// Gives `each` the transactions of the records from LSN `from` to `to`, both included,
/// in order, until it gives false, from the segments `placed` on `disk`, as
/// `Log::reading()` gives them. A segment that commits made by `each` close is read
/// compressed; see `zipped` in the glossary.
pub fn transactions(
    disk: &dyn Disk,
    placed: &[Placed],
    from: u64,
    to: u64,
    each: &mut dyn FnMut(Tx) -> Result<bool>,
) -> Result<()> {
    for placed in placed {
        if placed.last.0 < from.max(placed.first) || placed.first > to {
            continue;
        }
        let (path, bytes) = bytes_of(disk, placed)?;
        let read = read(&path, &bytes, 0)?;
        let mut catalog = Arc::new(read.header.catalog);
        for record in read.records {
            let lsn = record.lsn;
            if lsn > to {
                return Ok(());
            }
            let tx = Tx::of(record, &mut catalog).with_context(|| format!("{}", path.display()))?;
            if lsn >= from && !each(tx)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The path and the bytes of the segment `placed`, which may have been compressed since.
fn bytes_of(disk: &dyn Disk, placed: &Placed) -> Result<(PathBuf, Vec<u8>)> {
    let path = placed.path.clone();
    match disk.read(&path) {
        Ok(bytes) => Ok((path, bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !is_compressed(&path) => {
            let path = path.with_extension("hlog");
            let bytes = disk.read(&path)?;
            Ok((path, bytes))
        }
        Err(error) => Err(error.into()),
    }
}

/// The records of the segment `placed` from LSN `from` to `to`, both included, as
/// `decoded()` takes them, and the tables before the first of them.
pub fn records(disk: &dyn Disk, placed: &Placed, from: u64, to: u64) -> Result<(Catalog, Vec<feed::Encoded>)> {
    let (path, bytes) = bytes_of(disk, placed)?;
    let damaged = || format!("{}: the segment's header is damaged", path.display());
    let (payload, size) = framed(&bytes).with_context(damaged)?;
    let mut catalog = Arc::new(header(payload).with_context(damaged)?.catalog);
    let held;
    let (bytes, mut at) = match is_compressed(&path) {
        true => {
            held = decompressed(&path, &bytes)?;
            (&held[..], 0)
        }
        false => (&bytes[..], size),
    };
    let mut records = Vec::new();
    while bytes.get(at..at + 4).is_some_and(|length| length != [0; 4]) {
        let Some((payload, size)) = framed(&bytes[at..]) else {
            break;
        };
        at += size;
        let lsn = Reader::new(payload).u64()?;
        if lsn > to {
            break;
        }
        match lsn >= from {
            true => records.push(payload.into()),
            false => drop(Tx::of(decoded(payload)?, &mut catalog)?),
        }
    }
    Ok((Arc::unwrap_or_clone(catalog), records))
}

/// The `id` of a change to a column table, which the log names by its name alone.
pub const COLUMNS: u64 = u64::MAX;

/// A record as a reader of the log sees it: its changes to rows, and the readers whose
/// handlers made it; see `reader` in the glossary.
#[derive(Clone, Debug)]
pub struct Tx {
    pub lsn: u64,
    /// See `time` in the glossary.
    pub at: i64,
    pub tag: Option<String>,
    pub changes: Vec<Change>,
    pub own: Vec<String>,
    /// The tables as the record leaves them, shared with the catalog it was read by
    /// until a later record changes a table.
    pub tables: Arc<Catalog>,
}

impl Tx {
    /// The transaction `record` is, with its tables named by `catalog`, which takes
    /// its `Table` and `Drop` ops.
    pub fn of(record: Record, catalog: &mut Arc<Catalog>) -> Result<Tx> {
        let mut tx = Tx {
            lsn: record.lsn,
            at: record.at,
            tag: record.tag,
            changes: Vec::new(),
            own: Vec::new(),
            tables: catalog.clone(),
        };
        for op in record.ops {
            let (id, kind, key, before, after) = match op {
                Op::Table { id, table } => {
                    if !super::hidden(&table.name) {
                        tx.changes.push(Change::table(&tx, id, &table, catalog));
                    }
                    let tables = Arc::make_mut(catalog);
                    tables.retain(|_, entry| entry.name != table.name);
                    tables.insert(id, table);
                    continue;
                }
                Op::Drop { id } => {
                    let entry = match catalog.contains_key(&id) {
                        true => Arc::make_mut(catalog).remove(&id),
                        false => None,
                    };
                    if let Some(entry) = entry {
                        tx.changes.push(Change::dropped(&tx, id, &entry));
                    }
                    continue;
                }
                Op::Reader { name, own, .. } => {
                    if own {
                        tx.own.push(name);
                    }
                    continue;
                }
                Op::Prepare(_) | Op::Ended { .. } => continue,
                Op::Columns {
                    name,
                    fields,
                    key,
                    rows,
                    deleted,
                } => {
                    for row in rows {
                        let named: Vec<(String, Value<'static>)> = fields.iter().cloned().zip(row).collect();
                        let keyed = |name: &String| named.iter().find(|(field, _)| field == name).cloned();
                        let key = key.iter().filter_map(keyed).collect();
                        let (before, after) = match deleted {
                            true => (Some(named), None),
                            false => (None, Some(named)),
                        };
                        tx.changes.push(Change {
                            lsn: tx.lsn,
                            at: tx.at,
                            tag: tx.tag.clone(),
                            id: COLUMNS,
                            table: name.clone(),
                            kind: if deleted { Kind::Delete } else { Kind::Insert },
                            key,
                            before,
                            after,
                            declared: None,
                        });
                    }
                    continue;
                }
                Op::Put { id, values, before } => (id, None, None, before, Some(values)),
                Op::Row { table, row, before } => (table.id, None, None, before, Some(row.to_vec())),
                Op::Delete { id, key, before } => (id, Some(Kind::Delete), Some(key), before, None),
                Op::Remove { .. } => unreachable!("a commit logs a `Remove` as a `Delete`"),
            };
            let kind = kind.unwrap_or(match before {
                Before::Nothing => Kind::Insert,
                _ => Kind::Update,
            });
            let entry = catalog
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("no record names the table {id}"))?;
            if super::hidden(&entry.name) {
                continue;
            }
            let named = |values: Vec<Value<'static>>| -> Vec<(String, Value<'static>)> {
                entry.fields.iter().cloned().zip(values).collect()
            };
            let before = match before {
                Before::Row(values) => Some(named(values)),
                _ => None,
            };
            let after = after.map(named);
            let key = match key {
                Some(key) => entry.key.iter().cloned().zip(key).collect(),
                None => {
                    let row = after.as_ref().expect("a put has a row");
                    let field = |name: &String| row.iter().find(|(field, _)| field == name).cloned();
                    entry.key.iter().filter_map(field).collect()
                }
            };
            tx.changes.push(Change {
                lsn: tx.lsn,
                at: tx.at,
                tag: tx.tag.clone(),
                id,
                table: entry.name.clone(),
                kind,
                key,
                before,
                after,
                declared: None,
            });
        }
        tx.tables = catalog.clone();
        Ok(tx)
    }
}

impl Change {
    /// The change `table`, a `Table` op for the id `id`, makes to the table it names,
    /// as `catalog` gives the tables before it. Its `before` and `after` are the
    /// table's shapes, and `before` is none for a table the op declares first.
    fn table(tx: &Tx, id: u64, table: &Entry, catalog: &Catalog) -> Change {
        // A segment's header holds the catalog as of its first record, which may be
        // this op's.
        let was = catalog
            .iter()
            .find(|(was, entry)| entry.name == table.name && (**was != id || *entry != table));
        Change {
            lsn: tx.lsn,
            at: tx.at,
            tag: tx.tag.clone(),
            id,
            table: table.name.clone(),
            kind: match was {
                Some((was, _)) if *was != id => Kind::Migrate,
                _ => Kind::Schema,
            },
            key: Vec::new(),
            before: was.map(|(_, entry)| shape(&entry.shape)),
            after: Some(shape(&table.shape)),
            declared: Some(table.clone()),
        }
    }

    /// The change that drops `entry`, the table `id`, whose `before` is its shape.
    fn dropped(tx: &Tx, id: u64, entry: &Entry) -> Change {
        Change {
            lsn: tx.lsn,
            at: tx.at,
            tag: tx.tag.clone(),
            id,
            table: entry.name.clone(),
            kind: Kind::Drop,
            key: Vec::new(),
            before: Some(shape(&entry.shape)),
            after: None,
            declared: None,
        }
    }

    /// Whether the change is to a row, not to the table.
    pub fn of_row(&self) -> bool {
        matches!(self.kind, Kind::Insert | Kind::Update | Kind::Delete)
    }
}

/// The fields of `text`, a table's shape as JSON, each as a value; see `store::shape`.
fn shape(text: &str) -> Vec<(String, Value<'static>)> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(fields)) => fields
            .iter()
            .map(|(name, field)| (name.clone(), super::shape::value(field)))
            .collect(),
        _ => Vec::new(),
    }
}

/// A change to a row as a reader of the log sees it, with the row's fields named, or
/// to a table's schema; see `Kind`.
#[derive(Clone, Debug)]
pub struct Change {
    pub lsn: u64,
    /// See `time` in the glossary.
    pub at: i64,
    pub tag: Option<String>,
    /// The table's id and name; see `id` in the glossary.
    pub id: u64,
    pub table: String,
    pub kind: Kind,
    /// The row's key fields.
    pub key: Vec<(String, Value<'static>)>,
    /// The row the change replaced, when the store logged it; see `before`.
    pub before: Option<Vec<(String, Value<'static>)>>,
    /// The row the change left, or none for a delete.
    pub after: Option<Vec<(String, Value<'static>)>>,
    /// The table as a schema or migrate change leaves it.
    pub declared: Option<Entry>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Insert,
    Update,
    Delete,
    /// A table declared, or its schema changed in place.
    Schema,
    /// A table rewritten under a new id, whose rows follow as inserts. The changes
    /// before it are to the table that it replaced.
    Migrate,
    /// A table removed, once the deletes before it emptied it.
    Drop,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Insert => "insert",
            Kind::Update => "update",
            Kind::Delete => "delete",
            Kind::Schema => "schema",
            Kind::Migrate => "migrate",
            Kind::Drop => "drop",
        }
    }
}

/// Each table, by id, as a segment's header gives them.
pub type Catalog = BTreeMap<u64, Entry>;

/// The header of a segment; see the glossary.
#[derive(Clone)]
pub struct Header {
    pub store: u128,
    pub first: u64,
    pub at: i64,
    pub catalog: Catalog,
}

/// When the open segment is closed for a new one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    /// Once it holds this many bytes.
    Bytes(u64),
    /// Once its first record is this many microseconds older than the record to come.
    Period(i64),
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// See `keep` in the glossary, in microseconds.
    pub keep: Option<i64>,
    pub segment: Segment,
    /// The bytes of log past which a commit begins a checkpoint. It bounds what an open after
    /// a crash replays: this, or twice it while a checkpoint runs.
    pub checkpoint: u64,
    /// Whether the store archives its closed segments; see `Log::archived`.
    pub archive: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            keep: None,
            segment: Segment::Bytes(64 << 20),
            checkpoint: 64 << 20,
            archive: false,
        }
    }
}

/// A segment's place in the log.
#[derive(Clone)]
pub struct Placed {
    pub path: PathBuf,
    pub first: u64,
    /// The time of its first record.
    pub at: i64,
    /// The LSN and time of its last record, or of the record before it when it has
    /// none.
    pub last: (u64, i64),
}

pub struct Log {
    disk: Arc<dyn Disk>,
    /// The log's directory.
    directory: PathBuf,
    store: u128,
    settings: Settings,
    closed: Vec<Placed>,
    open: Option<Open>,
    /// The bytes appended since the last checkpoint.
    since: u64,
    /// The last LSN of the segments archived, when the store archives its log. A
    /// checkpoint removes no segment that is not archived.
    pub archived: Option<u64>,
    /// What the feeds of the log read; see `feed`.
    tail: Arc<Tail>,
    /// See `fail()`.
    failed: AtomicBool,
}

/// A segment as its header and footer describe it, which `describe()` gives.
#[derive(Clone, Debug)]
pub struct Described {
    pub path: PathBuf,
    pub store: u128,
    /// The LSN and time of its first and last records. A segment with no records has
    /// a last LSN one before its first.
    pub first: (u64, i64),
    pub last: (u64, i64),
    pub size: u64,
    /// The tables its header names.
    pub catalog: Catalog,
}

impl Described {
    /// The name `archive.to()` gives the segment, e.g.
    /// `7f3a…-00000000000000001042-20261217T100411Z.hlog`.
    pub fn name(&self) -> String {
        let time = jiff::Timestamp::from_microsecond(self.first.1)
            .map(|at| at.strftime("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_default();
        let extension = self
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("hlog");
        format!("{:032x}-{:020}-{time}.{extension}", self.store, self.first.0)
    }
}

/// Describes the segment at `path` on `disk`, as `describe()` does, reading only its
/// header and footer when it is zipped, as an object store fetches them by range.
pub fn describe_on(disk: &dyn Disk, path: &Path) -> Result<Described> {
    if !is_compressed(path) {
        return describe(path, &disk.read(path)?);
    }
    let damaged = || format!("{}: the compressed segment is damaged", path.display());
    let size = disk.size_of(path)?;
    let length = disk.read_range(path, 0, Some(8))?;
    let length = u32::from_le_bytes(length.get(..4).with_context(damaged)?.try_into()?) as u64;
    let header = disk.read_range(path, 0, Some(8 + length))?;
    let tail = disk.read_range(path, size.checked_sub(16).with_context(damaged)?, None)?;
    let offset = u64::from_le_bytes(tail[..8].try_into()?);
    let footer = disk.read_range(path, offset, Some(size - 16))?;
    // A segment of only the header and the footer, whose offset is moved to where the
    // footer now starts, which `describe()` reads as it reads a whole one.
    let mut bytes = header;
    let at = bytes.len() as u64;
    bytes.extend_from_slice(&footer);
    bytes.extend_from_slice(&at.to_le_bytes());
    bytes.extend_from_slice(&tail[8..]);
    let mut described = describe(path, &bytes)?;
    described.size = size;
    Ok(described)
}

/// Describes the segment `bytes` at `path`, from its header and, when it is zipped,
/// its footer; see the glossary.
pub fn describe(path: &Path, bytes: &[u8]) -> Result<Described> {
    let (header_bytes, _) =
        framed(bytes).with_context(|| format!("{}: the segment's header is damaged", path.display()))?;
    let header =
        header(header_bytes).with_context(|| format!("{}: it is not a segment of a hawk log", path.display()))?;
    let (first, last) = match is_compressed(path) {
        true => {
            let damaged = || format!("{}: the compressed segment is damaged", path.display());
            let tail = bytes.len().checked_sub(16).with_context(damaged)?;
            let offset = u64::from_le_bytes(bytes[tail..tail + 8].try_into()?) as usize;
            let (index, _) = bytes.get(offset..).and_then(framed).with_context(damaged)?;
            let mut reader = Reader::new(index);
            let last = (reader.u64()?, reader.u64()? as i64);
            let first = match reader.varint()? {
                0 => (header.first, header.at),
                _ => (reader.u64()?, reader.u64()? as i64),
            };
            (first, last)
        }
        false => {
            let read = read(path, bytes, u64::MAX)?;
            let none = (header.first.saturating_sub(1), header.at);
            (
                read.first.unwrap_or((header.first, header.at)),
                read.last.unwrap_or(none),
            )
        }
    };
    Ok(Described {
        path: path.to_path_buf(),
        store: header.store,
        first,
        last,
        size: bytes.len() as u64,
        catalog: header.catalog,
    })
}

/// The open segment; see the glossary.
struct Open {
    placed: Placed,
    /// The bytes of the header and the whole records in the file.
    end: u64,
    /// The size of the file, records and reserved bytes.
    size: u64,
    shared: Arc<Shared>,
}

/// The open segment's file, and what `PENDING` holds of the log while it waits for a
/// sync.
struct Shared {
    file: Arc<dyn Handle>,
    /// Whether the log is in `PENDING`.
    pending: AtomicBool,
    /// Whether the log has failed; see the glossary.
    failed: AtomicBool,
    /// The LSN of the last record written to the file.
    written: AtomicU64,
    tail: Arc<Tail>,
    /// Held while `sync_to()` syncs.
    syncing: Mutex<()>,
}

impl Shared {
    fn new(file: Arc<dyn Handle>, written: u64, tail: &Arc<Tail>) -> Arc<Shared> {
        Arc::new(Shared {
            file,
            pending: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            written: AtomicU64::new(written),
            tail: tail.clone(),
            syncing: Mutex::new(()),
        })
    }

    /// Syncs the file if the record `lsn` is not on disk. Of the threads that wait for this at
    /// once, one syncs for all whose records were written when it began.
    fn sync_to(&self, lsn: u64) -> std::io::Result<()> {
        let _syncing = self.syncing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.tail.on_disk() >= lsn {
            true => Ok(()),
            false => self.sync(),
        }
    }

    /// Syncs the file, and gives its records to the feeds of the log. If it fails, the log
    /// has failed, and each sync after it fails.
    ///
    /// NOTE: the system says only once that it could not write a part of a file, so a sync
    /// that follows one that failed may succeed though records are lost.
    fn sync(&self) -> std::io::Result<()> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the store's log failed before"));
        }
        // Records may be written during the sync, which may leave them out.
        let written = self.written.load(Ordering::SeqCst);
        match self.file.sync(false) {
            Ok(()) => self.tail.synced(written),
            Err(error) => {
                self.failed.store(true, Ordering::SeqCst);
                return Err(error);
            }
        }
        Ok(())
    }
}

/// When a record that is appended is synced.
#[derive(Clone, Copy, PartialEq)]
pub enum Sync {
    /// The system writes it when it likes.
    Never,
    /// Before `append()` returns, or by `sync_pending()` while syncs are deferred.
    Now,
    /// By the caller, with the `Unsynced` that `Log::unsynced()` gives.
    After,
}

/// The records of a log up to one that its caller has yet to sync.
pub struct Unsynced {
    shared: Arc<Shared>,
    lsn: u64,
}

impl Unsynced {
    pub fn sync(&self) -> std::io::Result<()> {
        self.shared.sync_to(self.lsn)
    }
}

const MAGIC: &[u8; 8] = b"HAWKLOG\0";

/// The last bytes of a zipped segment; see the glossary.
const END: &[u8; 8] = b"HLOGEND\0";

/// The bytes of record frames that one zstd frame of a compressed segment holds, at
/// least.
const FRAME: usize = 1 << 20;

/// The version of the format of segments, which a reader checks.
const FORMAT: u32 = 5;

/// The bytes the open segment grows by; see `reserve()`.
const RESERVED: u64 = 4 << 20;

thread_local! {
    /// Whether the syncs of this thread's commits are deferred; see `defer()`.
    static DEFERRING: Cell<bool> = const { Cell::new(false) };
}

/// The logs that wait for a sync.
static PENDING: Mutex<Vec<Arc<Shared>>> = Mutex::new(Vec::new());

/// Whether the syncs of this thread's commits are deferred.
pub fn deferring() -> bool {
    DEFERRING.get()
}

/// Defers the syncs of this thread's commits until `sync_pending()`, or syncs each commit
/// again.
pub fn defer(deferring: bool) {
    DEFERRING.set(deferring);
}

/// `begin_sync()`, and waits until it has ended. Gives the first error.
pub fn sync_pending() -> std::io::Result<()> {
    begin_sync(|| ()).map_or(Ok(()), |syncing| end_sync(&syncing))
}

/// `sync()` of `logs` once the syncs `before` have ended, whose errors it gives too.
fn sync_after(before: &[Arc<Syncing>], logs: &[Arc<Shared>]) -> std::io::Result<()> {
    let mut result = Ok(());
    for syncing in before {
        result = result.and(syncing.wait());
    }
    result.and(sync(logs))
}

fn take_pending() -> Vec<Arc<Shared>> {
    let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    for log in &pending {
        log.pending.store(false, Ordering::SeqCst);
    }
    pending
}

/// Syncs each of `logs`, those after one that fails too, and gives the first error.
fn sync(logs: &[Arc<Shared>]) -> std::io::Result<()> {
    let mut result = Ok(());
    for log in logs {
        result = result.and(log.sync());
    }
    result
}

type Then = Box<dyn FnOnce() + Send>;

/// A sync on the thread for them; see `begin_sync()`.
pub struct Syncing {
    /// What to call once it has ended. None once it has started, after which none may join it.
    thens: Mutex<Option<Vec<Then>>>,
    /// How many have yet to call `end_sync()`. NOTE: it is changed under the lock of `SYNCING`.
    holders: AtomicUsize,
    /// How it went, once it has ended. An error is kept as its parts, to be given again.
    outcome: Mutex<Option<std::result::Result<(), (std::io::ErrorKind, String)>>>,
    ended: Condvar,
}

impl Syncing {
    fn new(then: Then) -> Syncing {
        Syncing {
            thens: Mutex::new(Some(vec![then])),
            holders: AtomicUsize::new(1),
            outcome: Mutex::default(),
            ended: Condvar::new(),
        }
    }

    fn thens(&self) -> std::sync::MutexGuard<'_, Option<Vec<Then>>> {
        self.thens.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether it has ended.
    pub fn ended(&self) -> bool {
        self.lock().is_some()
    }

    /// Waits until it has ended, and gives how it went.
    fn wait(&self) -> std::io::Result<()> {
        let outcome = self.ended.wait_while(self.lock(), |outcome| outcome.is_none());
        let outcome = outcome.unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        let outcome = outcome.expect("it has ended");
        outcome.map_err(|(kind, message)| std::io::Error::new(kind, message))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<std::result::Result<(), (std::io::ErrorKind, String)>>> {
        self.outcome.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn end(&self, outcome: std::io::Result<()>) {
        *self.lock() = Some(outcome.map_err(|error| (error.kind(), error.to_string())));
        self.ended.notify_all();
    }
}

/// The syncs that threads have begun and not ended, in the order they began.
///
/// NOTE: it is locked while a sync starts and takes what is pending, so that one who joins a
/// sync knows that it covers what was pending.
static SYNCING: Mutex<Vec<Arc<Syncing>>> = Mutex::new(Vec::new());

/// Waits for every sync that has begun, before the files of a log are changed but for records
/// added at the end. What it gives is told to whoever began it.
fn wait_for_sync() {
    let began = syncs().clone();
    for syncing in began {
        let _ = syncing.wait();
    }
}

fn syncs() -> std::sync::MutexGuard<'static, Vec<Arc<Syncing>>> {
    SYNCING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Begins a sync of every log that has records written since its last sync, or joins one that
/// has yet to start, and has `then` called on its thread once it has ended. It ends after
/// those that other threads began, and fails if one of them does, as they may hold commits
/// that this thread has read. Gives none if there are no such records or syncs.
///
/// NOTE: `end_sync()` must be called before the next on this thread.
pub fn begin_sync(then: impl FnOnce() + Send + 'static) -> Option<Arc<Syncing>> {
    let mut began = syncs();
    if let Some(last) = began.last() {
        if let Some(thens) = &mut *last.thens() {
            thens.push(Box::new(then));
            last.holders.fetch_add(1, Ordering::Relaxed);
            return Some(last.clone());
        }
    }
    let none = PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty();
    if none && began.is_empty() {
        return None;
    }
    let syncing = Arc::new(Syncing::new(Box::new(then)));
    let before = began.clone();
    began.push(syncing.clone());
    // It may run on this thread, and takes the lock as it starts.
    drop(began);
    sync_apart(syncing.clone(), before, None);
    Some(syncing)
}

/// Waits until `syncing` has ended, and gives how it went.
pub fn end_sync(syncing: &Syncing) -> std::io::Result<()> {
    let outcome = syncing.wait();
    let mut began = syncs();
    if syncing.holders.fetch_sub(1, Ordering::Relaxed) == 1 {
        began.retain(|known| !std::ptr::eq(&**known, syncing));
    }
    outcome
}

/// Runs `syncing` on the thread for syncs, or on this one if there can be no other. It syncs
/// `logs`, or what is pending as it starts if that is none, and fails if one of `before`,
/// which began earlier, did.
fn sync_apart(syncing: Arc<Syncing>, before: Vec<Arc<Syncing>>, logs: Option<Vec<Arc<Shared>>>) {
    static THREAD: OnceLock<Option<mpsc::Sender<Then>>> = OnceLock::new();
    let thread = THREAD.get_or_init(|| {
        let (sender, work) = mpsc::channel::<Then>();
        let thread = std::thread::Builder::new().name("hawk-sync".to_string());
        let begun = thread.spawn(move || work.into_iter().for_each(|work| work()));
        begun.ok().map(|_| sender)
    });
    let work: Then = Box::new(move || {
        let (thens, logs) = {
            let _began = syncs();
            (syncing.thens().take(), logs.unwrap_or_else(take_pending))
        };
        syncing.end(sync_after(&before, &logs));
        thens.into_iter().flatten().for_each(|then| then());
    });
    match thread {
        Some(thread) => {
            if let Err(mpsc::SendError(work)) = thread.send(work) {
                work();
            }
        }
        None => work(),
    }
}

/// The name of the segment whose first LSN is `first`.
fn segment_name(first: u64) -> String {
    format!("{first:020}.log")
}

/// The segments in `directory`, in LSN order, by their names, a compressed one before
/// a `.log` with the same first LSN.
pub fn segments(disk: &dyn Disk, directory: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut found = Vec::new();
    for name in disk.list(directory)? {
        let first = name.strip_suffix(".log").or_else(|| name.strip_suffix(".hlog"));
        let Some(first) = first.and_then(|first| first.parse::<u64>().ok()) else {
            continue;
        };
        found.push((first, directory.join(name)));
    }
    found.sort();
    Ok(found)
}

/// Whether `path` is a zipped segment; see the glossary.
fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "hlog")
}

/// The compressed form of the closed segment `bytes`; see the glossary.
fn compress(path: &Path, bytes: &[u8]) -> Result<Vec<u8>> {
    let (_, mut at) = framed(bytes).with_context(|| format!("{}: the segment's header is damaged", path.display()))?;
    let mut out = bytes[..at].to_vec();
    let mut footer = Vec::new();
    let mut frames = 0u64;
    let mut chunk = Vec::new();
    let mut first = None;
    let mut flush = |chunk: &mut Vec<u8>, first: &mut Option<(u64, i64)>, out: &mut Vec<u8>| -> Result<()> {
        let Some((lsn, time)) = first.take() else {
            return Ok(());
        };
        footer.extend_from_slice(&lsn.to_le_bytes());
        footer.extend_from_slice(&time.to_le_bytes());
        footer.extend_from_slice(&(out.len() as u64).to_le_bytes());
        out.extend_from_slice(&frame(&zstd::encode_all(&chunk[..], 1)?));
        chunk.clear();
        frames += 1;
        Ok(())
    };
    while bytes.get(at..at + 4).is_some_and(|length| length != [0; 4]) {
        let (payload, size) = framed(&bytes[at..])
            .with_context(|| format!("{}: a closed segment ends in a torn record", path.display()))?;
        let mut reader = Reader::new(payload);
        let lsn = reader.u64()?;
        let time = reader.u64()? as i64;
        first.get_or_insert((lsn, time));
        chunk.extend_from_slice(&bytes[at..at + size]);
        at += size;
        if chunk.len() >= FRAME {
            flush(&mut chunk, &mut first, &mut out)?;
        }
    }
    flush(&mut chunk, &mut first, &mut out)?;
    let read = read(path, bytes, u64::MAX)?;
    let last = read
        .last
        .unwrap_or((read.header.first.saturating_sub(1), read.header.at));
    let mut index = Vec::new();
    index.extend_from_slice(&last.0.to_le_bytes());
    index.extend_from_slice(&last.1.to_le_bytes());
    codec::varint(&mut index, frames);
    index.extend_from_slice(&footer);
    let offset = out.len() as u64;
    out.extend_from_slice(&frame(&index));
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(END);
    Ok(out)
}

/// The record frames of the compressed segment `bytes`, decompressed.
fn decompressed(path: &Path, bytes: &[u8]) -> Result<Vec<u8>> {
    let damaged = || format!("{}: the compressed segment is damaged", path.display());
    let tail = bytes.len().checked_sub(16).with_context(damaged)?;
    if &bytes[tail + 8..] != END {
        bail!("{}", damaged());
    }
    let offset = u64::from_le_bytes(bytes[tail..tail + 8].try_into()?) as usize;
    let (index, _) = bytes.get(offset..).and_then(framed).with_context(damaged)?;
    let mut reader = Reader::new(index);
    let _last = (reader.u64()?, reader.u64()?);
    let mut records = Vec::new();
    for _ in 0..reader.varint()? {
        let (_, _, at) = (reader.u64()?, reader.u64()?, reader.u64()? as usize);
        let (compressed, _) = bytes.get(at..).and_then(framed).with_context(damaged)?;
        records.extend_from_slice(&zstd::decode_all(compressed).with_context(damaged)?);
    }
    Ok(records)
}

/// What a segment's bytes hold.
pub struct Read {
    pub header: Header,
    /// The whole records after the LSN `read()` is given.
    pub records: Vec<Record>,
    /// The LSN and time of its first and last whole records, if it has any.
    pub first: Option<(u64, i64)>,
    pub last: Option<(u64, i64)>,
    /// Where its whole records end.
    pub end: usize,
}

/// Reads the segment `bytes` from `path`, keeping the records after `after`. A torn
/// record ends it.
pub fn read(path: &Path, bytes: &[u8], after: u64) -> Result<Read> {
    let (payload, size) =
        framed(bytes).with_context(|| format!("{}: the segment's header is damaged", path.display()))?;
    let header = header(payload).with_context(|| format!("{}: the segment's header cannot be read", path.display()))?;
    let held;
    let (bytes, mut at) = match is_compressed(path) {
        true => {
            held = decompressed(path, bytes)?;
            (&held[..], 0)
        }
        false => (bytes, size),
    };
    let mut records = Vec::new();
    let (mut first, mut last) = (None, None);
    while bytes.get(at..at + 4).is_some_and(|length| length != [0; 4]) {
        let Some((payload, size)) = framed(&bytes[at..]) else {
            break;
        };
        let record = decoded(payload).with_context(|| {
            format!(
                "{}: the record at byte {at} is whole but cannot be read, as if a newer hawk wrote it",
                path.display()
            )
        })?;
        first = first.or(Some((record.lsn, record.at)));
        last = Some((record.lsn, record.at));
        if record.lsn > after {
            records.push(record);
        }
        at += size;
    }
    if is_compressed(path) && at != bytes.len() {
        bail!("{}: the compressed segment holds a torn record", path.display());
    }
    Ok(Read {
        header,
        records,
        first,
        last,
        end: at,
    })
}

impl Log {
    /// Opens the log in `directory`, making it if there is none, and gives its records
    /// after `after`, the LSN a checkpoint holds. A torn record is cut off the open
    /// segment, with a warning.
    pub fn open(
        disk: Arc<dyn Disk>,
        directory: &Path,
        store: u128,
        settings: Settings,
        after: u64,
    ) -> Result<(Log, Vec<Record>)> {
        Log::opened(disk, directory, store, settings, after, false)
    }

    /// Reads the log in `directory`, as `open()` does, without changing a file, as
    /// for a store that another process writes. A torn record ends the records, as
    /// it may be one being written, and every segment is closed, so nothing can be
    /// appended.
    pub fn open_read_only(
        disk: Arc<dyn Disk>,
        directory: &Path,
        store: u128,
        settings: Settings,
        after: u64,
    ) -> Result<(Log, Vec<Record>)> {
        Log::opened(disk, directory, store, settings, after, true)
    }

    fn opened(
        disk: Arc<dyn Disk>,
        directory: &Path,
        store: u128,
        settings: Settings,
        after: u64,
        read_only: bool,
    ) -> Result<(Log, Vec<Record>)> {
        if !read_only {
            disk.create_dir_all(directory)
                .with_context(|| format!("cannot make {}", directory.display()))?;
        }
        for name in disk.list(directory).unwrap_or_default() {
            if name.ends_with(".tmp") && !read_only {
                disk.remove(&directory.join(name))?;
            }
        }
        let mut found = match segments(&*disk, directory) {
            Ok(found) => found,
            // A store whose log directory is not there yet has no records.
            Err(_) if read_only => Vec::new(),
            Err(error) => return Err(error),
        };
        // A segment both compressed and not, as a crash in `close()` leaves it, keeps
        // the compressed one if it reads whole.
        let mut at = 0;
        while at + 1 < found.len() {
            if found[at].0 != found[at + 1].0 {
                at += 1;
                continue;
            }
            let (compressed, plain) = (found[at].1.clone(), found[at + 1].1.clone());
            let whole = disk
                .read(&compressed)
                .ok()
                .is_some_and(|bytes| read(&compressed, &bytes, u64::MAX).is_ok());
            let (removed, kept) = match whole {
                true => (plain, at),
                false => (compressed, at + 1),
            };
            if !read_only {
                disk.remove(&removed)?;
                disk.sync_dir(directory)?;
            }
            found.remove(if kept == at { at + 1 } else { at });
        }
        let mut log = Log {
            disk: disk.clone(),
            directory: directory.to_path_buf(),
            store,
            settings,
            closed: Vec::new(),
            open: None,
            since: 0,
            archived: None,
            tail: Arc::new(Tail::new(after)),
            failed: AtomicBool::new(false),
        };
        let mut records = Vec::new();
        for (at, (first, path)) in found.iter().enumerate() {
            let last = at + 1 == found.len();
            let bytes = disk
                .read(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            if last && !is_compressed(path) && framed(&bytes).is_none() {
                if read_only {
                    break;
                }
                eprintln!(
                    "hawk: {}: removed a segment whose header a crash left unfinished",
                    path.display()
                );
                disk.remove(path)?;
                disk.sync_dir(directory)?;
                break;
            }
            let read = read(path, &bytes, after)?;
            let (tail, end) = match is_compressed(path) {
                true => (&[][..], bytes.len()),
                false => (&bytes[read.end..], read.end),
            };
            if read.header.store != store {
                bail!("{}: the segment is of another store", path.display());
            }
            if read.header.first != *first {
                bail!("{}: the segment's header gives it another first LSN", path.display());
            }
            let reserved = tail.iter().all(|byte| *byte == 0);
            let previous = log
                .closed
                .last()
                .map(|placed| placed.last)
                .unwrap_or((first.saturating_sub(1), read.header.at));
            let ending = read.last.unwrap_or(previous);
            let placed = Placed {
                path: path.clone(),
                first: *first,
                at: read.first.map(|(_, at)| at).unwrap_or(read.header.at),
                last: ending,
            };
            // NOTE: a crash may bring back a segment that a checkpoint removed, as the
            // removals are synced together, so a gap may come before `after`. The
            // records after it must follow it without one.
            for record in read.records {
                let expected = records.last().map(|record: &Record| record.lsn).unwrap_or(after) + 1;
                if record.lsn != expected {
                    bail!(
                        "{}: the record of LSN {} follows LSN {}, so the log lacks records",
                        path.display(),
                        record.lsn,
                        expected - 1
                    );
                }
                records.push(record);
            }
            if !last || is_compressed(path) || read_only {
                if !reserved && !(last && read_only) {
                    bail!("{}: a closed segment ends in a torn record", path.display());
                }
                log.closed.push(placed);
                continue;
            }
            let file = disk.open(path)?;
            if !reserved {
                eprintln!(
                    "hawk: {}: cut off {} bytes of a record that a crash left unfinished",
                    path.display(),
                    tail.len()
                );
                file.set_len(end as u64)?;
                file.sync(true)?;
            }
            let placed_last = placed.last.0;
            log.open = Some(Open {
                placed,
                end: end as u64,
                size: if reserved { bytes.len() as u64 } else { end as u64 },
                shared: Shared::new(file, placed_last, &log.tail),
            });
        }
        // `begin()` may have failed before it synced the directory. A crash would then lose the
        // segment, with every commit appended to it since.
        if log.open.is_some() {
            disk.sync_dir(directory)?;
        }
        let last = log.placed().last().map_or(after, |placed| placed.last.0.max(after));
        log.tail.synced(last);
        log.tail.place(log.placed());
        Ok((log, records))
    }

    /// Appends `record`, and with `sync`, waits until it is on disk, or while syncs are
    /// deferred, leaves the log pending. A write that fails is cut off the file. A new
    /// segment is begun with `catalog()` in its header when the open one is full; see
    /// `Settings`.
    pub fn append(&mut self, record: &Record, sync: bool, catalog: &dyn Fn() -> Catalog) -> Result<()> {
        let sync = if sync { Sync::Now } else { Sync::Never };
        self.append_encoded(record.lsn, record.at, &encoded(record), sync, catalog)
    }

    /// Appends the record `payload`, whose LSN and time are `lsn` and `at`, as `append()`
    /// does.
    pub fn append_encoded(
        &mut self,
        lsn: u64,
        at: i64,
        payload: &[u8],
        sync: Sync,
        catalog: &dyn Fn() -> Catalog,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.failed(),
            "the store's log failed a write or a sync, so it takes no more commits until the store is opened again"
        );
        let full = self.open.as_ref().is_some_and(|open| {
            let empty = open.placed.last.0 < open.placed.first;
            let aged = |age: i64| !empty && at - open.placed.at >= age;
            match self.settings.segment {
                Segment::Bytes(bytes) => open.end >= bytes || self.settings.keep.is_some_and(aged),
                Segment::Period(period) => aged(period),
            }
        });
        if full {
            self.close()?;
        }
        if self.open.is_none() {
            self.begin(lsn, at, catalog())?;
        }
        let framed = frame(payload);
        let open = self.open.as_mut().expect("a segment is open");
        reserve(open, open.end + framed.len() as u64, sync != Sync::Never)?;
        if let Err(error) = open.shared.file.write_at(&framed, open.end) {
            cut_off(open);
            return Err(error).context("cannot write to the store's log");
        }
        open.end += framed.len() as u64;
        if open.placed.last.0 < open.placed.first {
            open.placed.at = at;
        }
        open.placed.last = (lsn, at);
        open.shared.written.store(lsn, Ordering::SeqCst);
        self.tail.append(lsn, payload);
        self.since += framed.len() as u64;
        match (sync, DEFERRING.get()) {
            (Sync::After, _) => {}
            (Sync::Never, _) => self.tail.synced(lsn),
            (Sync::Now, false) => {
                open.shared.sync().context("cannot sync the store's log")?;
            }
            (Sync::Now, true) => {
                if !open.shared.pending.swap(true, Ordering::SeqCst) {
                    PENDING
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(open.shared.clone());
                }
            }
        }
        Ok(())
    }

    /// The records that are appended, to be synced without the log being held.
    pub fn unsynced(&self) -> Option<Unsynced> {
        self.open.as_ref().map(|open| Unsynced {
            shared: open.shared.clone(),
            lsn: open.placed.last.0,
        })
    }

    /// Makes a segment whose first record is of `lsn` and `at`, with `catalog` in its
    /// header, and syncs it and its name.
    fn begin(&mut self, lsn: u64, at: i64, catalog: Catalog) -> Result<()> {
        let header = Header {
            store: self.store,
            first: lsn,
            at,
            catalog,
        };
        let path = self.directory.join(segment_name(lsn));
        let file = self
            .disk
            .open(&path)
            .with_context(|| format!("cannot make {}", path.display()))?;
        let framed = frame(&header_bytes(&header));
        file.set_len(0)?;
        file.write_at(&framed, 0)?;
        file.sync(true)?;
        self.disk.sync_dir(&self.directory)?;
        self.open = Some(Open {
            placed: Placed {
                path,
                first: lsn,
                at,
                last: (lsn - 1, at),
            },
            end: framed.len() as u64,
            size: framed.len() as u64,
            shared: Shared::new(file, lsn - 1, &self.tail),
        });
        self.tail.place(self.placed());
        Ok(())
    }

    /// Closes the open segment, and compresses it; see `zipped` in the glossary. A segment
    /// that cannot be compressed is kept as it is, with a warning.
    fn close(&mut self) -> Result<()> {
        let Some(mut placed) = self.ended()? else {
            return Ok(());
        };
        match self.compressed(&placed.path) {
            Ok(path) => placed.path = path,
            Err(error) => eprintln!(
                "hawk: warning: {}: cannot compress the segment, which is kept as it is: {error:#}",
                placed.path.display()
            ),
        }
        self.closed.push(placed);
        self.tail.place(self.placed());
        Ok(())
    }

    /// Ends the open segment, uncompressed, as a checkpoint begins, so that the checkpoint
    /// can remove it though commits go on. Does nothing if the checkpoint would keep it.
    pub fn roll(&mut self) -> Result<()> {
        let holds = |open: &Open| open.placed.last.0 >= open.placed.first;
        if self.settings.keep.is_none() && self.archived.is_none() && self.open.as_ref().is_some_and(holds) {
            let placed = self.ended()?;
            self.closed.extend(placed);
            self.tail.place(self.placed());
        }
        Ok(())
    }

    /// Takes the open segment, with its reserved bytes cut off, once it is synced.
    fn ended(&mut self) -> Result<Option<Placed>> {
        let Some(open) = self.open.take() else {
            return Ok(None);
        };
        wait_for_sync();
        let ending = || -> Result<()> {
            ensure!(!open.shared.failed.load(Ordering::SeqCst), "a sync of it failed");
            open.shared.file.set_len(open.end)?;
            open.shared.file.sync(true)?;
            Ok(())
        };
        if let Err(error) = ending() {
            open.shared.failed.store(true, Ordering::SeqCst);
            self.open = Some(open);
            return Err(error).context("cannot close a segment of the store's log");
        }
        Ok(Some(open.placed))
    }

    /// Writes the compressed form of the closed segment at `path`, syncs it, removes
    /// `path`, and gives the compressed one's path.
    fn compressed(&self, path: &Path) -> Result<PathBuf> {
        let bytes = self.disk.read(path)?;
        let compressed = compress(path, &bytes)?;
        let target = path.with_extension("hlog");
        let temporary = path.with_extension("hlog.tmp");
        let file = self.disk.open(&temporary)?;
        file.set_len(0)?;
        file.write_at(&compressed, 0)?;
        file.sync(true)?;
        drop(file);
        self.disk.rename(&temporary, &target)?;
        self.disk.sync_dir(&self.directory)?;
        self.disk.remove(path)?;
        self.disk.sync_dir(&self.directory)?;
        Ok(target)
    }

    /// Removes the segments a checkpoint at `lsn` makes needless, at `now`: every one
    /// without `keep`, and those whose last record is older than it with it. `logged` is
    /// what `since()` gave as the checkpoint began.
    pub fn checkpointed(&mut self, lsn: u64, now: i64, logged: u64) -> Result<()> {
        self.since = self.since.saturating_sub(logged);
        let removable = |placed: &Placed| {
            placed.last.0 <= lsn
                && self.settings.keep.is_none_or(|keep| placed.last.1 < now - keep)
                && self.archived.is_none_or(|archived| placed.last.0 <= archived)
        };
        if self.open.as_ref().is_some_and(|open| removable(&open.placed)) && self.settings.keep.is_none() {
            let open = self.open.take().expect("a segment is open");
            self.closed.push(open.placed);
        }
        let mut removed = false;
        while let Some(placed) = self.closed.first().filter(|placed| removable(placed)) {
            self.disk
                .remove(&placed.path)
                .with_context(|| format!("cannot remove {}", placed.path.display()))?;
            self.closed.remove(0);
            removed = true;
        }
        self.tail.place(self.placed());
        if removed {
            self.disk.sync_dir(&self.directory)?;
        }
        Ok(())
    }

    /// Removes the records after LSN `last`. If it fails, the log takes no more records; see
    /// `fail()`.
    pub fn truncate(&mut self, last: u64) -> Result<()> {
        wait_for_sync();
        self.tail.truncated(last);
        // NOTE: the newest goes first, as a record missing before others stops an open.
        while let Some(placed) = self.placed().pop().filter(|placed| placed.first > last) {
            if self.open.take().is_none() {
                self.closed.pop();
            }
            self.disk.remove(&placed.path)?;
            self.disk.sync_dir(&self.directory)?;
        }
        if self.placed().last().is_some_and(|placed| placed.last.0 > last) {
            self.cut(last)?;
        }
        self.tail.place(self.placed());
        Ok(())
    }

    /// Cuts the last segment after LSN `last`, which it holds, and leaves it open.
    fn cut(&mut self, last: u64) -> Result<()> {
        let mut placed = self.placed().pop().expect("the log has a segment");
        let bytes = self.disk.read(&placed.path)?;
        let (_, start) = framed(&bytes).context("the segment's header is damaged")?;
        let mut plain = bytes[..start].to_vec();
        let records = match is_compressed(&placed.path) {
            true => decompressed(&placed.path, &bytes)?,
            false => bytes[start..].to_vec(),
        };
        let mut at = 0;
        while let Some((payload, size)) = framed(&records[at..]) {
            let mut reader = Reader::new(payload);
            let (lsn, time) = (reader.u64()?, reader.u64()? as i64);
            if lsn > last {
                break;
            }
            placed.last = (lsn, time);
            at += size;
        }
        plain.extend_from_slice(&records[..at]);
        if is_compressed(&placed.path) {
            let path = placed.path.with_extension("log");
            let temporary = placed.path.with_extension("log.tmp");
            let file = self.disk.open(&temporary)?;
            file.set_len(0)?;
            file.write_at(&plain, 0)?;
            file.sync(true)?;
            self.disk.rename(&temporary, &path)?;
            self.disk.sync_dir(&self.directory)?;
            self.disk.remove(&placed.path)?;
            self.disk.sync_dir(&self.directory)?;
            placed.path = path;
        }
        let end = plain.len() as u64;
        match &mut self.open {
            Some(open) => {
                open.shared.file.set_len(end)?;
                open.shared.file.sync(true)?;
                open.shared.written.store(last, Ordering::SeqCst);
                (open.placed, open.end, open.size) = (placed, end, end);
            }
            None => {
                self.closed.pop();
                let file = self.disk.open(&placed.path)?;
                file.set_len(end)?;
                file.sync(true)?;
                self.open = Some(Open {
                    placed,
                    end,
                    size: end,
                    shared: Shared::new(file, last, &self.tail),
                });
            }
        }
        Ok(())
    }

    /// Whether the log has failed; see the glossary.
    pub fn failed(&self) -> bool {
        let open = self.open.as_ref();
        open.is_some_and(|open| open.shared.failed.load(Ordering::SeqCst)) || self.failed.load(Ordering::SeqCst)
    }

    /// Has the log take no more records until it is opened again.
    pub fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
        if let Some(open) = &self.open {
            open.shared.failed.store(true, Ordering::SeqCst);
        }
    }

    pub fn tail(&self) -> &Arc<Tail> {
        &self.tail
    }

    /// The closed segments that are not archived, oldest first; see `archived`.
    pub fn unarchived(&self) -> Vec<Placed> {
        let archived = self.archived.unwrap_or(0);
        self.closed
            .iter()
            .filter(|placed| placed.last.0 > archived)
            .cloned()
            .collect()
    }

    /// Closes the open segment if it holds a record, so that the next record begins
    /// a new one.
    pub fn rotate(&mut self) -> Result<()> {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.placed.last.0 >= open.placed.first)
        {
            self.close()?;
        }
        Ok(())
    }

    /// The records from LSN `from` on, with those not confirmed, for a mirror.
    pub fn feed_mirror(&self, from: u64) -> feed::Feed {
        feed::Feed::mirror(self.tail.clone(), self.disk.clone(), self.store, from)
    }

    /// The records from LSN `from`, and from each later commit unless `last` ends them;
    /// see `feed`. `catalog` has the tables before the first, if they are known.
    pub fn feed(&self, catalog: Option<Catalog>, from: u64, last: Option<u64>) -> feed::Feed {
        feed::Feed::new(self.tail.clone(), self.disk.clone(), self.store, catalog, from, last)
    }

    /// Drops the closed segments whose last record is before `time`.
    #[cfg(test)]
    pub fn forget_before_for_test(&mut self, time: i64) {
        self.settings.keep = Some(0);
        self.checkpointed(u64::MAX, time, 0).unwrap();
    }

    /// The disk the log is on.
    pub fn disk(&self) -> Arc<dyn Disk> {
        self.disk.clone()
    }

    /// The LSN and time of the first record the log holds, if it holds one.
    pub fn start(&self) -> Option<(u64, i64)> {
        self.placed()
            .into_iter()
            .find(|placed| placed.last.0 >= placed.first)
            .map(|placed| (placed.first, placed.at))
    }

    /// The LSN of the first record whose time is `time` or later, if the log holds one.
    pub fn at(&self, time: i64) -> Result<Option<u64>> {
        for placed in self.placed() {
            if placed.last.0 < placed.first || placed.last.1 < time {
                continue;
            }
            let bytes = self.disk.read(&placed.path)?;
            let read = read(&placed.path, &bytes, 0)?;
            return Ok(read
                .records
                .iter()
                .find(|record| record.at >= time)
                .map(|record| record.lsn));
        }
        Ok(None)
    }

    /// The disk and the segments, for `transactions()`, which a caller can run
    /// without holding the log.
    pub fn reading(&self) -> (Arc<dyn Disk>, Vec<Placed>) {
        (self.disk.clone(), self.placed())
    }

    /// The bytes appended since the last checkpoint.
    pub fn since(&self) -> u64 {
        self.since
    }

    /// The segments, closed then open, in LSN order.
    pub fn placed(&self) -> Vec<Placed> {
        let mut placed = self.closed.clone();
        placed.extend(self.open.as_ref().map(|open| open.placed.clone()));
        placed
    }

    /// The bytes of the segments.
    pub fn bytes(&self) -> u64 {
        let open = self.open.as_ref().map(|open| open.end).unwrap_or(0);
        let closed: u64 = self
            .closed
            .iter()
            .map(|placed| {
                let file = self.disk.open(&placed.path);
                file.and_then(|file| file.size()).unwrap_or(0)
            })
            .sum();
        open + closed
    }
}

/// Cuts the file back to its whole records, after a write that may have left part
/// of a record, which would hide the records after it from `Log::open()`. The log has
/// failed if this fails too.
fn cut_off(open: &mut Open) {
    match open.shared.file.set_len(open.end) {
        Ok(()) => open.size = open.end,
        Err(_) => open.shared.failed.store(true, Ordering::SeqCst),
    }
}

/// Grows the file by `RESERVED` at a time until it holds `bytes`, up to which the caller
/// writes; see `reserved` in the glossary.
///
/// With `synced`, the zeros are written. The first write to blocks that are only allocated
/// changes the file system's metadata, which makes its sync about three times as slow on ext4.
fn reserve(open: &mut Open, bytes: u64, synced: bool) -> Result<()> {
    if bytes <= open.size {
        return Ok(());
    }
    let size = bytes.div_ceil(RESERVED) * RESERVED;
    let file = &open.shared.file;
    match synced {
        true => file.write_zeros(bytes, size),
        false => file.allocate(size),
    }
    .context("cannot grow the log")?;
    open.size = size;
    Ok(())
}

/// `payload` with its length and CRC before it.
pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(payload.len() + 8);
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    framed.extend_from_slice(payload);
    framed
}

/// The payload of the frame at the start of `bytes` and the frame's size, or `None` if
/// it is torn.
pub fn framed(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let length = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let payload = bytes.get(8..8 + length)?;
    (crc32fast::hash(payload) == crc).then_some((payload, 8 + length))
}

pub fn header_bytes(header: &Header) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&header.store.to_le_bytes());
    out.extend_from_slice(&header.first.to_le_bytes());
    out.extend_from_slice(&header.at.to_le_bytes());
    codec::varint(&mut out, header.catalog.len() as u64);
    for (id, entry) in &header.catalog {
        codec::varint(&mut out, *id);
        entry_of(&mut out, entry);
    }
    out
}

pub fn header(payload: &[u8]) -> Result<Header> {
    let mut reader = Reader::new(payload);
    for byte in MAGIC {
        if reader.byte()? != *byte {
            bail!("it is not a segment of a hawk store's log");
        }
    }
    let format = reader.u32()?;
    if format != FORMAT {
        bail!("its format is {format}, and this hawk reads {FORMAT}");
    }
    let store = u128::from(reader.u64()?) | (u128::from(reader.u64()?) << 64);
    let first = reader.u64()?;
    let at = reader.u64()? as i64;
    let mut catalog = Catalog::new();
    for _ in 0..reader.count()? {
        let id = reader.varint()?;
        catalog.insert(id, read_entry(&mut reader)?);
    }
    Ok(Header {
        store,
        first,
        at,
        catalog,
    })
}

fn read_fields(reader: &mut Reader<'_>) -> Result<Vec<String>> {
    (0..reader.count()?)
        .map(|_| reader.text().map(str::to_string))
        .collect()
}

fn entry_of(out: &mut Vec<u8>, entry: &Entry) {
    codec::text(out, &entry.name);
    for names in [&entry.fields, &entry.key] {
        codec::varint(out, names.len() as u64);
        for name in names {
            codec::text(out, name);
        }
    }
    codec::text(out, &entry.shape);
}

fn read_entry(reader: &mut Reader<'_>) -> Result<Entry> {
    Ok(Entry {
        name: reader.text()?.to_string(),
        fields: read_fields(reader)?,
        key: read_fields(reader)?,
        shape: reader.text()?.to_string(),
    })
}

/// Puts the LSN and the time of a record into `payload`, encoded with 0 for both and for
/// `confirmed`. The record is then confirmed itself.
pub(super) fn place(payload: &mut [u8], lsn: u64, at: i64) {
    payload[..8].copy_from_slice(&lsn.to_le_bytes());
    payload[8..16].copy_from_slice(&at.to_le_bytes());
}

pub(super) fn encoded(record: &Record) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&record.lsn.to_le_bytes());
    payload.extend_from_slice(&record.at.to_le_bytes());
    codec::varint(&mut payload, record.term);
    codec::varint(&mut payload, record.lsn - record.confirmed);
    codec::text(&mut payload, record.tag.as_deref().unwrap_or(""));
    ops_of(&mut payload, &record.ops);
    payload
}

pub(super) fn ops_of(out: &mut Vec<u8>, ops: &[Op]) {
    codec::varint(out, ops.len() as u64);
    for op in ops {
        match op {
            Op::Put { id, values, before } => {
                out.push(1);
                codec::varint(out, *id);
                values_of(out, values);
                before_of(out, before);
            }
            Op::Row { table, row, before } => {
                out.push(1);
                codec::varint(out, table.id);
                values_of(out, row);
                before_of(out, before);
            }
            Op::Delete { id, key, before } => {
                out.push(2);
                codec::varint(out, *id);
                values_of(out, key);
                before_of(out, before);
            }
            Op::Table { id, table } => {
                out.push(3);
                codec::varint(out, *id);
                entry_of(out, table);
            }
            Op::Remove { .. } => unreachable!("a commit logs a `Remove` as a `Delete`"),
            Op::Drop { id } => {
                out.push(5);
                codec::varint(out, *id);
            }
            Op::Reader { name, lsn, own } => {
                out.push(4);
                codec::text(out, name);
                codec::varint(out, *lsn);
                out.push(*own as u8);
            }
            Op::Prepare(prepared) => {
                out.push(6);
                prepared_of(out, prepared);
            }
            Op::Ended { id } => {
                out.push(7);
                codec::text(out, id);
            }
            Op::Columns {
                name,
                fields,
                key,
                rows,
                deleted,
            } => {
                out.push(8);
                codec::text(out, name);
                for names in [fields, key] {
                    codec::varint(out, names.len() as u64);
                    names.iter().for_each(|name| codec::text(out, name));
                }
                out.push(*deleted as u8);
                codec::varint(out, rows.len() as u64);
                rows.iter().for_each(|row| values_of(out, row));
            }
        }
    }
}

pub(super) fn prepared_of(out: &mut Vec<u8>, prepared: &Prepared) {
    codec::text(out, &prepared.id);
    out.extend_from_slice(&prepared.at.to_le_bytes());
    codec::text(out, prepared.tag.as_deref().unwrap_or(""));
    ops_of(out, &prepared.ops);
}

pub(super) fn read_prepared(reader: &mut Reader<'_>) -> Result<Prepared> {
    let (id, at) = (reader.text()?.to_string(), reader.u64()? as i64);
    let tag = Some(reader.text()?.to_string()).filter(|tag| !tag.is_empty());
    Ok(Prepared::new(id, at, tag, read_ops(reader)?))
}

/// Writes the count of `values`, then each.
fn values_of(payload: &mut Vec<u8>, values: &[Value<'_>]) {
    codec::varint(payload, values.len() as u64);
    for value in values {
        codec::put(payload, value);
    }
}

/// Writes `before` as 0 for nothing, 2 for a row not logged, or 1 and the row's values.
fn before_of(payload: &mut Vec<u8>, before: &Before) {
    match before {
        Before::Nothing => payload.push(0),
        Before::Row(values) => {
            payload.push(1);
            values_of(payload, values);
        }
        Before::Unlogged => payload.push(2),
    }
}

fn read_values(reader: &mut Reader<'_>) -> Result<Vec<Value<'static>>> {
    (0..reader.count()?).map(|_| reader.value()).collect()
}

fn read_before(reader: &mut Reader<'_>) -> Result<Before> {
    match reader.byte()? {
        0 => Ok(Before::Nothing),
        1 => read_values(reader).map(Before::Row),
        2 => Ok(Before::Unlogged),
        other => bail!("{other} does not say what a change replaced"),
    }
}

pub fn decoded(payload: &[u8]) -> Result<Record> {
    let mut reader = Reader::new(payload);
    let lsn = reader.u64()?;
    let at = reader.u64()? as i64;
    let term = reader.varint()?;
    let confirmed = lsn.saturating_sub(reader.varint()?);
    let tag = Some(reader.text()?.to_string()).filter(|tag| !tag.is_empty());
    Ok(Record {
        lsn,
        at,
        term,
        confirmed,
        tag,
        ops: read_ops(&mut reader)?,
    })
}

fn read_ops(reader: &mut Reader<'_>) -> Result<Vec<Op>> {
    let count = reader.count()?;
    let mut ops = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = reader.byte()?;
        if tag == 4 {
            ops.push(Op::Reader {
                name: reader.text()?.to_string(),
                lsn: reader.varint()?,
                own: reader.byte()? == 1,
            });
            continue;
        }
        if tag == 6 {
            ops.push(Op::Prepare(Box::new(read_prepared(reader)?)));
            continue;
        }
        if tag == 7 {
            let id = reader.text()?.to_string();
            ops.push(Op::Ended { id });
            continue;
        }
        if tag == 8 {
            let name = reader.text()?.to_string();
            let mut names =
                || -> Result<Vec<String>> { (0..reader.count()?).map(|_| Ok(reader.text()?.to_string())).collect() };
            let (fields, key) = (names()?, names()?);
            let deleted = reader.byte()? == 1;
            let rows = (0..reader.count()?)
                .map(|_| read_values(reader))
                .collect::<Result<_>>()?;
            ops.push(Op::Columns {
                name,
                fields,
                key,
                rows,
                deleted,
            });
            continue;
        }
        let id = reader.varint()?;
        ops.push(match tag {
            1 => Op::Put {
                id,
                values: read_values(reader)?,
                before: read_before(reader)?,
            },
            2 => Op::Delete {
                id,
                key: read_values(reader)?,
                before: read_before(reader)?,
            },
            3 => Op::Table {
                id,
                table: read_entry(reader)?,
            },
            5 => Op::Drop { id },
            tag => bail!("no change has the tag {tag}"),
        });
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::super::disk::Sim;
    use super::*;

    const STORE: u128 = 7;

    fn open(sim: &Arc<Sim>, settings: Settings) -> (Log, Vec<Record>) {
        Log::open(Arc::new(sim.clone()), Path::new("/log"), STORE, settings, 0).unwrap()
    }

    /// A log on a simulated disk, at `/log`.
    fn simulated() -> (Arc<Sim>, Log) {
        let sim = Sim::new();
        let (log, _) = open(&sim, Settings::default());
        (sim, log)
    }

    fn record(lsn: u64) -> Record {
        Record {
            lsn,
            at: lsn as i64 * 1_000_000,
            term: 1,
            confirmed: lsn,
            tag: None,
            ops: vec![Op::Delete {
                id: 1,
                key: vec![Value::Int(lsn as i64)],
                before: Before::Unlogged,
            }],
        }
    }

    fn append(log: &mut Log, lsn: u64) -> Result<()> {
        log.append(&record(lsn), true, &Catalog::new)
    }

    fn lsns(sim: &Arc<Sim>, settings: Settings) -> Vec<u64> {
        open(sim, settings).1.iter().map(|record| record.lsn).collect()
    }

    /// The open segment's path in `log`.
    fn open_path(log: &Log) -> PathBuf {
        log.open.as_ref().unwrap().placed.path.clone()
    }

    #[test]
    fn a_torn_record_is_cut_off() {
        let (sim, mut log) = simulated();
        for lsn in 1..=2 {
            append(&mut log, lsn).unwrap();
        }
        let path = open_path(&log);
        let whole = log.open.as_ref().unwrap().end;
        drop(log);
        let file = sim.open(&path).unwrap();
        file.set_len(whole).unwrap();
        file.write_at(&[9, 0, 0, 0, 1, 2], whole).unwrap();
        let (log, records) = open(&sim, Settings::default());
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(log.open.as_ref().unwrap().end, whole);
        assert_eq!(sim.read(&path).unwrap().len() as u64, whole);
    }

    /// A segment whose making failed is taken up when the log opens again, and keeps what is
    /// then appended through a crash.
    #[test]
    fn a_segment_left_by_a_failure_keeps_what_is_appended_after_it() {
        for seed in 0..20 {
            for failing in 1..12 {
                let (sim, mut log) = simulated();
                sim.fail_after(failing);
                let made = append(&mut log, 1).is_ok();
                sim.clear_failure();
                drop(log);
                let (mut log, records) = open(&sim, Settings::default());
                let next = records.len() as u64 + 1;
                assert!(next == 2 || !made);
                append(&mut log, next).unwrap();
                let crashed = sim.crashed(&mut super::super::crash::generator(seed));
                let kept = lsns(&crashed, Settings::default());
                assert_eq!(
                    kept,
                    (1..=next).collect::<Vec<_>>(),
                    "seed {seed}, operation {failing} fails"
                );
            }
        }
    }

    #[test]
    fn records_after_reserved_bytes_reopen_where_they_ended() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        drop(log);
        let (mut log, records) = open(&sim, Settings::default());
        assert_eq!(records.len(), 1);
        append(&mut log, 2).unwrap();
        drop(log);
        assert_eq!(lsns(&sim, Settings::default()), [1, 2]);
    }

    /// The zeros after a record that is larger than `RESERVED` leave it whole, and end the log.
    #[test]
    fn a_record_larger_than_the_reserved_bytes_is_kept() {
        for sync in [true, false] {
            let (sim, mut log) = simulated();
            append(&mut log, 1).unwrap();
            let mut large = record(2);
            large.tag = Some("x".repeat(RESERVED as usize * 2));
            log.append(&large, sync, &Catalog::new).unwrap();
            append(&mut log, 3).unwrap();
            let open = log.open.as_ref().unwrap();
            assert_eq!((open.size % RESERVED, open.size > open.end), (0, true));
            assert_eq!(sim.read(&open.placed.path).unwrap().len() as u64, open.size);
            drop(log);
            assert_eq!(lsns(&sim, Settings::default()), [1, 2, 3]);
        }
    }

    #[test]
    fn a_whole_record_that_does_not_decode_stops_the_open() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        let mut payload = [2u64.to_le_bytes(), 2u64.to_le_bytes()].concat();
        codec::text(&mut payload, "");
        codec::varint(&mut payload, 1);
        payload.push(9);
        codec::varint(&mut payload, 1);
        let open = log.open.as_mut().unwrap();
        open.shared.file.write_at(&frame(&payload), open.end).unwrap();
        open.end += frame(&payload).len() as u64;
        append(&mut log, 3).unwrap();
        let path = open_path(&log);
        drop(log);
        let before = sim.read(&path).unwrap();
        let error = Log::open(Arc::new(sim.clone()), Path::new("/log"), STORE, Settings::default(), 0)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("cannot be read"), "{error:#}");
        assert_eq!(sim.read(&path).unwrap(), before);
    }

    /// The half of a record that a failed write left is cut off, so the record
    /// appended after it, which takes its LSN, is replayed.
    #[test]
    fn a_failed_write_is_cut_off() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        sim.fail_after(1);
        assert!(append(&mut log, 2).is_err());
        append(&mut log, 2).unwrap();
        drop(log);
        assert_eq!(lsns(&sim, Settings::default()), [1, 2]);
    }

    /// A log that cannot cut off a failed write takes no more records.
    #[test]
    fn a_write_that_cannot_be_cut_off_fails_the_log() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        // The write, then the cut.
        sim.fail(1, 2);
        assert!(append(&mut log, 2).is_err());
        sim.clear_failure();
        let error = append(&mut log, 3).err().unwrap();
        assert!(error.to_string().contains("no more commits"), "{error}");
        drop(log);
        assert_eq!(lsns(&sim, Settings::default()), [1]);
    }

    /// A failed sync fails that log alone, and the other pending logs are still synced
    /// and can be pending again.
    #[test]
    fn a_failed_sync_fails_its_log_alone() {
        let (_good_disk, mut good) = simulated();
        let (bad_disk, mut bad) = simulated();
        good.append(&record(1), false, &Catalog::new).unwrap();
        bad.append(&record(1), false, &Catalog::new).unwrap();
        let shared = |log: &Log| log.open.as_ref().unwrap().shared.clone();
        for log in [&good, &bad] {
            shared(log).pending.store(true, Ordering::SeqCst);
        }
        bad_disk.fail_after(1);
        PENDING.lock().unwrap().extend([shared(&bad), shared(&good)]);
        assert!(sync_pending().is_err());
        assert!(shared(&bad).failed.load(Ordering::SeqCst));
        assert!(!shared(&good).failed.load(Ordering::SeqCst));
        assert!(!shared(&good).pending.load(Ordering::SeqCst));
        assert!(!PENDING
            .lock()
            .unwrap()
            .iter()
            .any(|log| Arc::ptr_eq(log, &shared(&good))));
        append(&mut good, 2).unwrap();
        assert!(append(&mut bad, 2).is_err());
    }

    /// A file whose syncs say that they have begun, and wait until they are let through.
    struct Gated {
        file: Arc<dyn Handle>,
        begun: mpsc::Sender<()>,
        let_through: Mutex<mpsc::Receiver<()>>,
    }

    impl Handle for Gated {
        fn read_at(&self, bytes: &mut [u8], offset: u64) -> std::io::Result<()> {
            self.file.read_at(bytes, offset)
        }
        fn write_at(&self, bytes: &[u8], offset: u64) -> std::io::Result<()> {
            self.file.write_at(bytes, offset)
        }
        fn size(&self) -> std::io::Result<u64> {
            self.file.size()
        }
        fn set_len(&self, length: u64) -> std::io::Result<()> {
            self.file.set_len(length)
        }
        fn allocate(&self, length: u64) -> std::io::Result<()> {
            self.file.allocate(length)
        }
        fn sync(&self, size: bool) -> std::io::Result<()> {
            self.file.sync(size)?;
            self.begun.send(()).unwrap();
            self.let_through.lock().unwrap().recv().unwrap();
            Ok(())
        }
    }

    /// Gates the file of the open segment of `log`. Gives the segment, what a sync of it says
    /// that it has begun to, and what lets one through.
    fn gated(log: &mut Log) -> (Arc<Shared>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (gate, let_through) = mpsc::channel();
        let (begun, begins) = mpsc::channel();
        let open = log.open.as_mut().unwrap();
        open.shared = Shared::new(
            Arc::new(Gated {
                file: open.shared.file.clone(),
                begun,
                let_through: Mutex::new(let_through),
            }),
            open.placed.last.0,
            &log.tail,
        );
        (open.shared.clone(), begins, gate)
    }

    /// Begins a sync of `logs` alone.
    fn apart(logs: Vec<Arc<Shared>>, then: impl FnOnce() + Send + 'static) -> Arc<Syncing> {
        let syncing = Arc::new(Syncing::new(Box::new(then)));
        sync_apart(syncing.clone(), Vec::new(), Some(logs));
        syncing
    }

    /// A record written while a sync is on its thread is not said to be on disk by it.
    #[test]
    fn a_sync_apart_covers_the_records_before_it_alone() {
        let (_sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        let (shared, begins, gate) = gated(&mut log);
        let unsynced = |log: &mut Log, lsn: u64| {
            let payload = encoded(&record(lsn));
            let open = log.open.as_mut().unwrap();
            let framed = frame(&payload);
            open.shared.file.write_at(&framed, open.end).unwrap();
            open.end += framed.len() as u64;
            open.shared.written.store(lsn, Ordering::SeqCst);
        };
        unsynced(&mut log, 2);
        let (told, ended) = mpsc::channel();
        let again = told.clone();
        let syncing = apart(vec![shared.clone()], move || told.send(()).unwrap());
        begins.recv().unwrap();
        assert!(!syncing.ended());
        unsynced(&mut log, 3);
        gate.send(()).unwrap();
        ended.recv().unwrap();
        syncing.wait().unwrap();
        assert_eq!(log.tail().on_disk(), 2);
        let syncing = apart(vec![shared], move || again.send(()).unwrap());
        gate.send(()).unwrap();
        ended.recv().unwrap();
        syncing.wait().unwrap();
        assert_eq!(log.tail().on_disk(), 3);
    }

    /// Once a sync of a log has failed, those after it fail though the disk takes them, and
    /// the log neither ends its segment nor takes a record.
    #[test]
    fn every_sync_after_one_that_failed_fails() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        let shared = log.open.as_ref().unwrap().shared.clone();
        sim.fail_after(1);
        assert!(apart(vec![shared.clone()], || ()).wait().is_err());
        sim.clear_failure();
        let again = apart(vec![shared], || ());
        assert!(again.wait().is_err());
        assert!(again.wait().is_err());
        assert!(log.rotate().is_err());
        assert!(append(&mut log, 2).is_err());
    }

    /// A sync that fails as a commit's own fails the log.
    #[test]
    fn a_failed_sync_of_a_commit_fails_the_log() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        // The write, then the sync.
        sim.fail_after(2);
        assert!(append(&mut log, 2).is_err());
        assert!(log.open.as_ref().unwrap().shared.failed.load(Ordering::SeqCst));
    }

    /// Records past a segment's size go to new segments, which reopen in order, and a
    /// checkpoint removes them all without `keep`.
    #[test]
    fn segments_close_by_size_and_a_checkpoint_removes_them() {
        let sim = Sim::new();
        let settings = Settings {
            keep: None,
            segment: Segment::Bytes(200),
            checkpoint: 64 << 20,
            archive: false,
        };
        let (mut log, _) = open(&sim, settings);
        for lsn in 1..=20 {
            append(&mut log, lsn).unwrap();
        }
        let placed = log.placed();
        assert!(placed.len() > 2, "{}", placed.len());
        assert!(placed.windows(2).all(|pair| pair[0].last.0 + 1 == pair[1].first));
        let (closed, last) = placed.split_at(placed.len() - 1);
        assert!(closed.iter().all(|placed| is_compressed(&placed.path)));
        assert!(!is_compressed(&last[0].path));
        drop(log);
        let (mut log, records) = open(&sim, settings);
        assert_eq!(
            records.iter().map(|record| record.lsn).collect::<Vec<_>>(),
            (1..=20).collect::<Vec<_>>()
        );
        log.checkpointed(20, 20_000_000, 0).unwrap();
        assert!(log.placed().is_empty());
        assert!(segments(&sim, Path::new("/log")).unwrap().is_empty());
        append(&mut log, 21).unwrap();
        drop(log);
        let (_, records) = Log::open(Arc::new(sim.clone()), Path::new("/log"), STORE, settings, 20).unwrap();
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [21]);
    }

    /// A crash in `close()` that leaves a segment both compressed and not keeps the
    /// compressed one if it reads whole, and the other if not.
    #[test]
    fn a_segment_left_both_compressed_and_not_keeps_one() {
        let settings = Settings {
            keep: None,
            segment: Segment::Bytes(200),
            checkpoint: 64 << 20,
            archive: false,
        };
        for torn in [false, true] {
            let sim = Sim::new();
            let (mut log, _) = open(&sim, settings);
            for lsn in 1..=20 {
                append(&mut log, lsn).unwrap();
            }
            let compressed = log.placed()[0].path.clone();
            drop(log);
            let plain = compressed.with_extension("log");
            let bytes = sim.read(&compressed).unwrap();
            let read = read(&compressed, &bytes, 0).unwrap();
            let mut original = frame(&header_bytes(&read.header));
            for record in &read.records {
                original.extend_from_slice(&frame(&encoded(record)));
            }
            let file = sim.open(&plain).unwrap();
            file.write_at(&original, 0).unwrap();
            if torn {
                sim.open(&compressed).unwrap().set_len(bytes.len() as u64 - 3).unwrap();
            }
            let (_, records) = open(&sim, settings);
            assert_eq!(
                records.iter().map(|record| record.lsn).collect::<Vec<_>>(),
                (1..=20).collect::<Vec<_>>()
            );
            let names = segments(&sim, Path::new("/log")).unwrap();
            let kept = names.iter().filter(|(first, _)| *first == 1).collect::<Vec<_>>();
            assert_eq!(kept.len(), 1);
            assert_eq!(is_compressed(&kept[0].1), !torn);
        }
    }

    /// With `keep`, a checkpoint removes only the closed segments whose last record is
    /// older than it, and records a checkpoint holds are not replayed.
    #[test]
    fn a_checkpoint_keeps_what_keep_asks() {
        let sim = Sim::new();
        let settings = Settings {
            keep: Some(5_000_000),
            segment: Segment::Period(3_000_000),
            checkpoint: 64 << 20,
            archive: false,
        };
        let (mut log, _) = open(&sim, settings);
        for lsn in 1..=12 {
            append(&mut log, lsn).unwrap();
        }
        log.checkpointed(12, 12_000_000, 0).unwrap();
        let firsts: Vec<u64> = log.placed().iter().map(|placed| placed.first).collect();
        assert_eq!(firsts, [7, 10]);
        drop(log);
        let (log, records) = Log::open(Arc::new(sim.clone()), Path::new("/log"), STORE, settings, 12).unwrap();
        assert!(records.is_empty());
        assert_eq!(log.placed().len(), 2);
    }

    #[test]
    fn a_segment_of_another_store_stops_the_open() {
        let (sim, mut log) = simulated();
        append(&mut log, 1).unwrap();
        drop(log);
        let error = Log::open(Arc::new(sim.clone()), Path::new("/log"), 8, Settings::default(), 0)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("another store"), "{error:#}");
    }
}

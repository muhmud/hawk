//! Column tables: rows of one schema that are appended and read in order, and held by
//! column once there are enough of them, so that reads take them as batches.
//!
//! Glossary:
//!   delta    the rows appended since the last freeze, held as rows
//!   freeze   sorting the delta by the table's `order` field, if it has one, and
//!            moving it into blocks, which do not change after
//!   frozen   the blocks of a table, oldest first
//!   newest   the greatest `order` value among the frozen rows. Every frozen entry
//!            follows the one before, and every row of the delta follows them
//!   late     of a row appended with an `order` value before the newest, e.g. one of 10:00
//!            after a block up to 11:00. It goes into the last frozen entry whose first
//!            value is not after its own, which is rewritten with it, after the rows of
//!            the same value
//!   adding   the rows of one append, which are moved into blocks as they come once they
//!            fill one, and are the table's only when all have come
//!   version  the frozen blocks and the delta as a read began, which appends do not
//!            change
//!   merge    replacing the last two frozen entries by one, when they are of about the same
//!            size and fit a block together, so that freezes of a few rows do not leave
//!            many small blocks
//!   drop     removing the rows before an `order` value, or all rows
//!   retired  of a frozen block that a merge or a drop removed. On disk its head goes at
//!            once, and its columns once no version holds it; see `purge()`
//!   key      the fields a keyed table's schema names as its key. At most one row has each
//!            key, which `locate()` finds by each frozen entry's range of keys
//!   deleted  of a frozen entry, the rows that a delete has marked, which reads pass over.
//!            Once `REWRITTEN` of an entry is deleted, it is rewritten without them, as a
//!            merge rewrites entries. A deleted row of the delta is removed at once
//!
//!   parts    in a store on disk, the table of rows `:columns:NAME`, which holds the delta, a
//!            row for each append, and the head of each frozen block; see `Blocks::head()`.
//!            Its row 0 holds the schema, the order and how many times frozen entries were
//!            removed. The numbers of later parts only grow. A retired block's part is
//!            negated, e.g. -7 for part 7, until its columns are deleted
//!   place    of a frozen entry on disk, what orders it among the others, and then its
//!            parts. A new entry's place is its first part. One that replaces others,
//!            as a merge, a drop or a late row makes, takes the least place of those it
//!            replaces
//!   data     in a store on disk, the table of rows `:blocks:NAME`, which holds each column
//!            of each frozen block as a row
//!   markers  in a store on disk, the table of rows `:deleted:NAME`, which holds a row for
//!            each deleted row of a frozen block: its part, and its place in that block
//!
//! A store in memory holds neither, and logs no rows of a column table. On disk an append is a
//! transaction that writes rows of both, so the log, checkpoints, bases and mirrors have them
//! as they have all rows. An append that freezes writes the delta a second time, as blocks.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{bail, ensure, Context, Result};

use super::codec::Reader;
use super::locked::{Locked, Word};
use super::shared::Declaration;
use super::{shape, Pages, Put, Row, Store, Table, Undo};
use crate::bits::Bits;
use crate::blocks::{Blocks, Source, BLOCK};
use crate::record::{Layout, Record};
use crate::scalar::{Kind as ScalarKind, Scalar};
use crate::schema::{Kind, Schema, Type};
use crate::sort::{Direction, Sort, SortKey};
use crate::stage::{Expr, Stage};
use crate::value::Value;

/// A table that rows are appended to; see the module's glossary.
pub struct Appended {
    pub name: String,
    pub schema: Arc<Schema>,
    /// The place of the `order` field among the schema's.
    order: Option<usize>,
    /// The places of the key's fields among the schema's, or none for a table without one.
    key: Vec<usize>,
    version: Locked<Version>,
    /// How many rows are held before they are moved into blocks, which is `BLOCK` but in tests.
    full: Word<usize>,
    /// Where a store on disk keeps its rows.
    disk: Locked<Option<Disk>>,
    /// How this Lua declared the table, if others may too.
    declaration: Option<Arc<Declaration>>,
    /// The schema without its functions, for the threads that read; see `published`.
    plain: OnceLock<Option<Arc<Schema>>>,
    /// How many times frozen entries were removed, as row 0 of the parts said when loaded.
    rewrites: Word<u64>,
}

/// A column table as the Luas of a store share it; see `shared`.
pub(super) struct LiveColumns {
    declaration: Arc<Declaration>,
    version: Version,
    /// For a store on disk.
    disk: Option<SharedDisk>,
}

/// The `pages`, `next` and `retired` of a `Disk`.
type SharedDisk = (Arc<Mutex<Pages>>, Arc<Word<i64>>, Retired);

/// The retired blocks, by part, which may still be read while a version holds them.
type Retired = Arc<Mutex<HashMap<i64, Weak<Blocks>>>>;

impl LiveColumns {
    /// The table once the change after `before` is undone.
    pub(super) fn restored(&self, before: Before) -> LiveColumns {
        let mut version = self.version.clone();
        version.restore(before);
        LiveColumns {
            declaration: self.declaration.clone(),
            version,
            disk: self.disk.clone(),
        }
    }
}

#[derive(Clone)]
struct Disk {
    /// See the glossary.
    parts: Arc<Table>,
    data: Arc<Table>,
    markers: Arc<Table>,
    /// The pages of `data` as they last were, from which the threads that read blocks take
    /// columns.
    pages: Arc<Mutex<Pages>>,
    /// The number of the next part. None is used twice in a run, as a block that a failed
    /// transaction took back may still be read.
    next: Arc<Word<i64>>,
    /// See the glossary. A part retired before the store opened is in no version.
    retired: Retired,
}

impl Disk {
    /// What gives the columns of the block whose part is `part`.
    fn source(&self, part: i64) -> Source {
        let (pages, name) = (self.pages.clone(), self.data.name.clone());
        Arc::new(move |position| {
            let mut key = Vec::new();
            super::codec::key(&mut key, &Value::Int(part))?;
            super::codec::key(&mut key, &Value::Int(position as i64))?;
            let pages = pages.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let lacks = || format!("{name}: there is no column {position} of block {part}");
            let (_, slot) = pages.floor(&key).with_context(lacks)?;
            let page = slot.page(&name)?;
            let at = page.find(&key).ok().with_context(lacks)?;
            let mut reader = Reader::new(page.entry(at));
            reader.bytes()?;
            ensure!(reader.varint()? == 3, "{name}: a row is damaged");
            let (_, _, bytes) = (reader.borrowed()?, reader.borrowed()?, reader.borrowed()?);
            match bytes {
                Value::Scalar(Scalar::Bytes(bytes)) => Ok(bytes),
                _ => bail!("{name}: a row holds no bytes"),
            }
        })
    }

    fn refresh(&self) {
        *self.pages.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            self.data.parts[0].rows.pages.borrow().clone();
    }
}

/// The name of the table that holds the parts of the column table `name`; see the glossary.
pub(super) fn parts_of(name: &str) -> String {
    format!(":columns:{name}")
}

fn data_of(name: &str) -> String {
    format!(":blocks:{name}")
}

fn markers_of(name: &str) -> String {
    format!(":deleted:{name}")
}

/// The share of a frozen entry's rows deleted at which it is rewritten without them, as
/// one row in this many.
const REWRITTEN: usize = 8;

/// The schemas of the tables of the parts, of the data and of the markers.
fn schemas() -> (Schema, Schema, Schema) {
    let field = |name: &str, kind: Kind| (name.to_string(), Type::new(kind));
    let parts = Schema {
        fields: vec![
            field("part", Kind::Integer),
            field("frozen", Kind::Boolean),
            field("packed", Kind::Scalar(ScalarKind::Bytes)),
            field("place", Kind::Integer),
        ],
        key: vec!["part".to_string()],
        ..Schema::default()
    };
    let data = Schema {
        fields: vec![
            field("part", Kind::Integer),
            field("position", Kind::Integer),
            field("packed", Kind::Scalar(ScalarKind::Bytes)),
        ],
        key: vec!["part".to_string(), "position".to_string()],
        ..Schema::default()
    };
    let markers = Schema {
        fields: vec![field("part", Kind::Integer), field("row", Kind::Integer)],
        key: vec!["part".to_string(), "row".to_string()],
        ..Schema::default()
    };
    (parts, data, markers)
}

fn bytes(bytes: Vec<u8>) -> Value<'static> {
    Value::Scalar(Scalar::Bytes(bytes))
}

impl Store {
    /// The column table `name`, whose rows fit `schema` and are ordered by the field
    /// `order` names, if it does. On disk its rows are those stored.
    pub fn columns(&self, name: &str, schema: Arc<Schema>, order: Option<&str>) -> Result<Arc<Appended>> {
        let _turn = self.turn()?;
        if self.tables.borrow().contains_key(name) || self.columns.borrow().contains_key(name) {
            bail!("{name}: the table is declared already");
        }
        let declaration = match self.options.shared {
            true => Some(Arc::new(Declaration::of(&schema, order, &[]))),
            false => None,
        };
        let live = self.live_columns(name);
        if let (Some(live), Some(declaration)) = (&live, &declaration) {
            live.declaration.check(name, declaration)?;
        }
        if self.holds(name) {
            bail!("{name}: the store holds a table of rows of this name");
        }
        // It is made first to check `order` before anything is stored.
        let mut table = Appended::new(name, schema.clone(), order)?;
        if self.files.as_ref().is_some_and(|files| !files.memory) {
            let parts = self.part_tables(name)?;
            let declared = shape::of(&schema);
            match definition(&parts.parts)? {
                Some((stored, by)) => {
                    let stored = &stored["schema"];
                    let same = shape::compare(stored, &declared).is_empty();
                    ensure!(
                        same && by.as_deref() == order,
                        "{name}: the schema or order of a column table cannot change, and the stored ones differ"
                    );
                    let names = shape::ordered(stored, &schema);
                    table = Appended::new(name, super::ordered(schema, &names), order)?;
                }
                None => {
                    ensure!(
                        !self.is_mirror(),
                        "{name}: the primary has no column table of this name"
                    );
                    let text = serde_json::json!({ "schema": declared, "order": order }).to_string();
                    let row = vec![
                        Value::Int(0),
                        Value::Bool(true),
                        bytes(text.into_bytes()),
                        Value::Int(0),
                    ];
                    self.put(&parts.parts, row.into(), Put::Insert)?;
                }
            }
            let shared = live.as_ref().and_then(|live| live.disk.clone());
            let parts = match shared {
                Some((pages, next, retired)) => Disk {
                    pages,
                    next,
                    retired,
                    ..parts
                },
                None => parts,
            };
            *table.disk.borrow_mut() = Some(parts);
            if live.is_none() || self.is_mirror() {
                table.load(true)?;
            }
        }
        if let Some(live) = live.filter(|_| !self.is_mirror()) {
            table.hold(&live);
        }
        table.declaration = declaration;
        let table = Arc::new(table);
        self.columns.borrow_mut().insert(name.to_string(), table.clone());
        Ok(table)
    }

    /// Declares the tables of rows that hold the column table `name`.
    fn part_tables(&self, name: &str) -> Result<Disk> {
        let (parts, data, markers) = schemas();
        let held = |name: String, schema: Schema| {
            let declared = self.tables.borrow().get(&name).cloned();
            match declared {
                Some(table) if !self.is_bare(&table) => Ok(table),
                _ => self.declare(&name, Arc::new(schema), false),
            }
        };
        Ok(Disk {
            parts: held(parts_of(name), parts)?,
            data: held(data_of(name), data)?,
            markers: held(markers_of(name), markers)?,
            pages: Arc::default(),
            next: Arc::new(Word::new(1)),
            retired: Arc::default(),
        })
    }

    /// Makes the rows of `adding` its column table's, all or none. In a keyed table, no row
    /// may have the key of one there is.
    pub fn append(&self, mut adding: Adding) -> Result<()> {
        let _turn = self.turn()?;
        let table = adding.table().clone();
        if table.keyed() {
            table.check_new(&adding.keys)?;
        }
        let logged = match self.keeps_log() {
            true => adding.rows()?,
            false => Vec::new(),
        };
        let freezes = adding.freezes();
        self.change(&table, freezes, || {
            adding.finish()?;
            self.log_columns(&table, logged, false);
            Ok(())
        })
    }

    /// Logs `rows`, which were added to `table` or deleted from it, for readers of the log
    /// of a store that keeps it; see `Op::Columns`.
    fn log_columns(&self, table: &Appended, rows: Vec<Row>, deleted: bool) {
        if rows.is_empty() || !self.keeps_log() {
            return;
        }
        if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
            transaction.ops.push(super::log::Op::Columns {
                name: table.name.clone(),
                fields: table.fields(),
                key: table.schema.key.clone(),
                rows: rows.into_iter().map(|row| row.to_vec()).collect(),
                deleted,
            });
        }
    }

    /// Makes the rows of `adding` its keyed column table's in place of those with their
    /// keys, all or none.
    pub fn upsert_columns(&self, mut adding: Adding) -> Result<()> {
        let _turn = self.turn()?;
        let table = adding.table().clone();
        ensure!(
            table.keyed(),
            "{}: upsert replaces rows by key, and the table has none",
            table.name
        );
        let keys: std::collections::BTreeSet<Vec<u8>> = adding.keys.iter().cloned().collect();
        ensure!(
            keys.len() == adding.keys.len(),
            "{}: two rows have the same key",
            table.name
        );
        let logged = match self.keeps_log() {
            true => adding.rows()?,
            false => Vec::new(),
        };
        self.transaction(|| {
            self.change(&table, true, || {
                let deleted = table.delete_keys(&keys)?;
                self.log_columns(&table, deleted, true);
                Ok(())
            })?;
            let freezes = adding.freezes();
            self.change(&table, freezes, || {
                adding.finish()?;
                self.log_columns(&table, logged, false);
                Ok(())
            })
        })
    }

    /// Deletes the rows of the keyed column table `table` whose keys are among `keys`, as
    /// `Appended::key_bytes()` gives them, and gives how many.
    pub fn delete_columns(&self, table: &Arc<Appended>, keys: Vec<Vec<u8>>) -> Result<usize> {
        let _turn = self.turn()?;
        ensure!(
            table.keyed(),
            "{}: rows are deleted by key, and the table has none",
            table.name
        );
        let keys = keys.into_iter().collect();
        let mut count = 0;
        self.change(table, true, || {
            let deleted = table.delete_keys(&keys)?;
            count = deleted.len();
            self.log_columns(table, deleted, true);
            Ok(())
        })?;
        Ok(count)
    }

    /// Moves the delta of `table` into blocks; see the glossary of `columns`.
    pub fn freeze(&self, table: &Arc<Appended>) -> Result<()> {
        let _turn = self.turn()?;
        self.change(table, true, || table.freeze())
    }

    /// Drops the rows of `table` whose `order` value is before `before`, or every row
    /// without it, and gives how many.
    pub fn drop_rows(&self, table: &Arc<Appended>, before: Option<Value<'static>>) -> Result<usize> {
        let _turn = self.turn()?;
        let had = table.version().len();
        self.change(table, true, || table.drop_rows(before.as_ref()))?;
        Ok(had - table.version().len())
    }

    /// Runs `body`, which appends to `table`, and freezes its delta only if `freezes` is set,
    /// and stores what it did. Undoes it if either fails.
    fn change(&self, table: &Arc<Appended>, freezes: bool, body: impl FnOnce() -> Result<()>) -> Result<()> {
        self.writable()?;
        let held = table.version();
        let before = table.before(freezes);
        let disk = table.disk.borrow().clone();
        let Some(disk) = disk else {
            let run = || {
                if let Err(error) = body() {
                    table.restore(before);
                    return Err(error);
                }
                if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
                    transaction.undo.push(Undo::Columns(table.clone(), before));
                }
                Ok(())
            };
            // A store that keeps its log commits the change, which logs its rows.
            return match self.keeps_log() && !self.in_transaction() {
                true => self.transaction(run),
                false => run(),
            };
        };
        let disk = match self.is_bare(&disk.parts) || self.is_bare(&disk.data) || self.is_bare(&disk.markers) {
            // The tables were made as a mirror, which has since been promoted.
            true => {
                let declared = self.part_tables(&table.name)?;
                let disk = Disk {
                    parts: declared.parts,
                    data: declared.data,
                    markers: declared.markers,
                    ..disk
                };
                table.disk.set(Some(disk.clone()));
                disk
            }
            false => disk,
        };
        self.transaction(|| {
            let mut transaction = self.transaction.borrow_mut();
            transaction
                .as_mut()
                .expect("the transaction is running")
                .undo
                .push(Undo::Columns(table.clone(), before));
            drop(transaction);
            self.purge(&disk)?;
            body()?;
            self.save_parts(table, &disk, &held)
        })
    }

    /// Deletes the columns of the retired blocks that no version holds.
    fn purge(&self, disk: &Disk) -> Result<()> {
        let mut free = Vec::new();
        {
            let retired = disk.retired.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let from = disk.parts.key_of(|_| Value::Int(i64::MIN))?;
            disk.parts.scan_from(&from, |_, values| {
                let (Value::Int(part), Value::Scalar(Scalar::Bytes(width))) = (&values[0], &values[2]) else {
                    bail!("{}: a part is damaged", disk.parts.name);
                };
                if *part >= 0 {
                    return Ok(false);
                }
                let held = retired.get(&-part).is_some_and(|blocks| blocks.strong_count() > 0);
                if !held {
                    let width = u64::from_le_bytes(width[..].try_into().context("a retired part is damaged")?);
                    free.push((*part, width));
                }
                Ok(true)
            })?;
        }
        for (part, width) in free {
            for position in 0..width {
                let key = disk.data.key_of(|at| Value::Int([-part, position as i64][at]))?;
                self.delete(&disk.data, key)?;
            }
            self.delete(&disk.parts, disk.parts.key_of(|_| Value::Int(part))?)?;
            let mut retired = disk.retired.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            retired.remove(&-part);
        }
        Ok(())
    }

    /// Stores what `table` has that it had not in `before`, and retires the frozen blocks
    /// it no longer has.
    fn save_parts(&self, table: &Appended, disk: &Disk, before: &Version) -> Result<()> {
        let after = table.version();
        let put_part = |frozen: bool, packed: Vec<u8>, place: i64| -> Result<i64> {
            let part = disk.next.replace(disk.next.get() + 1);
            let row = vec![Value::Int(part), Value::Bool(frozen), bytes(packed), Value::Int(place)];
            self.put(&disk.parts, row.into(), Put::Insert)?;
            Ok(part)
        };
        let delete_part = |part: i64| self.delete(&disk.parts, disk.parts.key_of(|_| Value::Int(part))?);
        let kept: HashSet<*const Blocks> = after.frozen.iter().map(|entry| Arc::as_ptr(&entry.blocks)).collect();
        let earlier: HashMap<*const Blocks, &Entry> = before
            .frozen
            .iter()
            .map(|entry| (Arc::as_ptr(&entry.blocks), entry))
            .collect();
        for entry in after.frozen.iter() {
            let (Some(deleted), Some(was)) = (&entry.deleted, earlier.get(&Arc::as_ptr(&entry.blocks))) else {
                continue;
            };
            for place in deleted.places(0) {
                if was.deleted.as_ref().is_some_and(|was| was.get(place as usize)) {
                    continue;
                }
                let (part, row) = entry.part_of(place as usize)?;
                self.put(
                    &disk.markers,
                    vec![Value::Int(part), Value::Int(row)].into(),
                    Put::Insert,
                )?;
            }
        }
        let mut removed = false;
        for entry in before
            .frozen
            .iter()
            .filter(|entry| !kept.contains(&Arc::as_ptr(&entry.blocks)))
        {
            removed = true;
            for place in entry.deleted.iter().flat_map(|deleted| deleted.places(0)) {
                let (part, row) = entry.part_of(place as usize)?;
                self.delete(&disk.markers, disk.markers.key_of(|at| Value::Int([part, row][at]))?)?;
            }
            let mut retired = disk.retired.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (at, part) in entry.parts.iter().enumerate() {
                delete_part(*part)?;
                let width = (entry.width(at) as u64).to_le_bytes().to_vec();
                let row = vec![Value::Int(-part), Value::Bool(false), bytes(width), Value::Int(0)];
                self.put(&disk.parts, row.into(), Put::Insert)?;
                retired.insert(*part, Arc::downgrade(&entry.blocks));
            }
        }
        let mut stored = Vec::new();
        for (index, entry) in after.frozen.iter().enumerate() {
            if !entry.parts.is_empty() {
                continue;
            }
            let place = entry.place.unwrap_or(disk.next.get());
            let mut parts = Vec::new();
            for at in 0..entry.count() {
                let part = put_part(true, entry.head(at)?, place)?;
                for position in 0..entry.width(at) {
                    let packed = bytes(entry.packed_column(at, position)?);
                    let row = vec![Value::Int(part), Value::Int(position as i64), packed];
                    self.put(&disk.data, row.into(), Put::Insert)?;
                }
                entry.read_from(at, disk.source(part));
                parts.push(part);
            }
            stored.push((index, place, parts));
        }
        let fresh = !stored.is_empty();
        if removed || !fresh && after.delta.len() < before.delta.len() {
            self.count_rewrite(table, disk)?;
        }
        // A delta that changed other than by an append is stored again whole.
        let replaced = removed || fresh || after.delta.len() < before.delta.len();
        let mut delta_parts = match replaced {
            true => {
                before
                    .delta_parts
                    .iter()
                    .try_for_each(|part| delete_part(*part).map(drop))?;
                Vec::new()
            }
            false => before.delta_parts.to_vec(),
        };
        let added = if replaced { 0 } else { before.delta.len() };
        if added < after.delta.len() {
            let mut blocks = Blocks::default();
            after.delta.iter_from(added).try_for_each(|row| blocks.push(row))?;
            blocks.finish()?;
            for at in 0..blocks.count() {
                delta_parts.push(put_part(false, blocks.packed(at)?, 0)?);
            }
        }
        // A version held here would have the lists below copied.
        drop(after);
        disk.refresh();
        let mut version = table.version.borrow_mut();
        if fresh {
            let frozen = Arc::make_mut(&mut version.frozen);
            for (index, place, parts) in stored {
                frozen[index].place = Some(place);
                frozen[index].parts = parts;
            }
        }
        version.delta_parts = Arc::new(delta_parts);
        Ok(())
    }

    /// Adds one to the rewrites that row 0 of the parts of `table` holds, by which a mirror
    /// knows to load the table again.
    fn count_rewrite(&self, table: &Appended, disk: &Disk) -> Result<()> {
        let (mut stored, _) =
            definition(&disk.parts)?.with_context(|| format!("{}: the schema is missing", table.name))?;
        let rewrites = stored["rewrites"].as_u64().unwrap_or(0) + 1;
        stored["rewrites"] = rewrites.into();
        let row = vec![
            Value::Int(0),
            Value::Bool(true),
            bytes(stored.to_string().into_bytes()),
            Value::Int(0),
        ];
        self.put(&disk.parts, row.into(), Put::Upsert)?;
        table.rewrites.set(rewrites);
        Ok(())
    }

    /// Has the column tables of a mirror hold what its tables of rows now do. With `all`,
    /// nothing of what they held is kept.
    pub(super) fn reload_columns(&self, all: bool) -> Result<()> {
        self.complete()?;
        self.column_tables()
            .iter()
            .try_for_each(|table| self.reload(table, all))
    }

    /// `reload_columns()` for `table`, once the tables of rows that hold it are made.
    pub(super) fn reload(&self, table: &Appended, all: bool) -> Result<()> {
        let Some(disk) = table.disk.borrow().clone() else {
            return Ok(());
        };
        let retired = disk.parts.retired.get() || disk.data.retired.get() || disk.markers.retired.get();
        if retired {
            let found = |name: String| {
                let table = self.tables.borrow().get(&name).cloned();
                table.with_context(|| format!("{name}: there is no such table"))
            };
            table.disk.set(Some(Disk {
                parts: found(parts_of(&table.name))?,
                data: found(data_of(&table.name))?,
                markers: found(markers_of(&table.name))?,
                pages: Arc::default(),
                next: Arc::new(Word::new(1)),
                retired: Arc::default(),
            }));
        }
        table.load(all || retired)
    }
}

/// What row 0 of `parts` holds, `{ schema, order, rewrites }`, and the order.
fn definition(parts: &Table) -> Result<Option<(serde_json::Value, Option<String>)>> {
    let Some(row) = parts.get(&parts.key_of(|_| Value::Int(0))?)? else {
        return Ok(None);
    };
    let Value::Scalar(Scalar::Bytes(bytes)) = &row[2] else {
        bail!("{}: the schema is damaged", parts.name);
    };
    let stored: serde_json::Value = serde_json::from_slice(bytes)?;
    let order = stored["order"].as_str().map(str::to_string);
    Ok(Some((stored, order)))
}

/// Puts the rows it is given into blocks.
struct Into(Rc<RefCell<Blocks>>);

impl Stage for Into {
    fn start(&mut self, _layout: &Layout) -> Result<()> {
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.0.borrow_mut().push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.0.borrow_mut().finish()
    }
}

/// Keeps the rows it is given.
struct Collect<'a>(&'a mut Vec<Row>);

impl Stage for Collect<'_> {
    fn start(&mut self, _layout: &Layout) -> Result<()> {
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.0
            .push((0..record.len()).map(|at| record.get(at).owned()).collect());
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Parts the rows it is given into those before `newest` and the rest.
struct Split<'a> {
    table: &'a Appended,
    at: usize,
    newest: &'a Value<'static>,
    late: Vec<Row>,
    rest: Packed,
}

impl Stage for Split<'_> {
    fn start(&mut self, _layout: &Layout) -> Result<()> {
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row: Row = (0..record.len()).map(|at| record.get(at).owned()).collect();
        match self.table.compare(&row[self.at], self.newest)? {
            Ordering::Less => self.late.push(row),
            _ => self.rest.push(self.table, &row)?,
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Puts the rows it is given into blocks, less those whose `order` value is before
/// `before`.
struct From<'a> {
    into: Into,
    table: &'a Appended,
    at: usize,
    before: &'a Value<'static>,
    dropped: usize,
}

impl Stage for From<'_> {
    fn start(&mut self, _layout: &Layout) -> Result<()> {
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if self.table.compare(&record.get(self.at), self.before)? == Ordering::Less {
            self.dropped += 1;
            return Ok(());
        }
        self.into.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.into.finish()
    }
}

/// See the glossary.
pub struct Adding {
    table: Arc<Appended>,
    /// The rows so far, while they are few.
    rows: Vec<Row>,
    packed: Option<Packed>,
    count: usize,
    /// The keys of the rows, in a keyed table.
    keys: Vec<Vec<u8>>,
}

/// Rows in blocks, in the order they came.
#[derive(Default)]
struct Packed {
    blocks: Blocks,
    /// Their least and greatest `order` values, in a table that has an order.
    bounds: Option<(Value<'static>, Value<'static>)>,
    /// Whether a row came after one with a greater `order` value.
    unsorted: bool,
}

impl Packed {
    fn push(&mut self, table: &Appended, row: &Row) -> Result<()> {
        if let Some(at) = table.order {
            let value = &row[at];
            match &mut self.bounds {
                None => self.bounds = Some((value.clone(), value.clone())),
                Some((least, greatest)) => {
                    if table.compare(value, greatest)? != Ordering::Less {
                        *greatest = value.clone();
                    } else {
                        self.unsorted = true;
                        if table.compare(value, least)? == Ordering::Less {
                            *least = value.clone();
                        }
                    }
                }
            }
        }
        self.blocks.push(row)
    }
}

impl Adding {
    /// Adds `row`, which fits the schema.
    pub fn push(&mut self, row: Row) -> Result<()> {
        self.count += 1;
        if self.table.keyed() {
            self.keys.push(self.table.key_of(&row)?);
        }
        if let Some(packed) = &mut self.packed {
            return packed.push(&self.table, &row);
        }
        self.rows.push(row);
        if self.rows.len() >= self.table.full.get() {
            let mut packed = Packed::default();
            for row in self.rows.drain(..) {
                packed.push(&self.table, &row)?;
            }
            self.packed = Some(packed);
        }
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// The rows, in the order they came.
    fn rows(&mut self) -> Result<Vec<Row>> {
        let Some(packed) = &mut self.packed else {
            return Ok(self.rows.clone());
        };
        packed.blocks.finish()?;
        let mut rows = Vec::with_capacity(self.count);
        packed.blocks.visit(0, usize::MAX, &mut |record| {
            rows.push((0..record.len()).map(|at| record.get(at).owned()).collect());
        });
        Ok(rows)
    }

    /// Whether `finish()` will freeze the delta.
    fn freezes(&self) -> bool {
        let version = self.table.version.borrow();
        let late = |newest: &Value<'static>, at: usize| {
            let before = |row: &Row| self.table.compare(&row[at], newest).map_or(true, Ordering::is_lt);
            self.rows.iter().any(before)
        };
        let late = match (&version.newest, self.table.order) {
            (Some(newest), Some(at)) => late(newest, at),
            _ => false,
        };
        self.packed.is_some() || late || version.delta.len() + self.rows.len() >= self.table.full.get()
    }

    /// Makes the rows the table's, after those that it has now.
    pub(super) fn finish(self) -> Result<()> {
        let Some(packed) = self.packed else {
            return self.table.append(self.rows);
        };
        self.table.append_packed(packed)
    }

    pub(super) fn table(&self) -> &Arc<Appended> {
        &self.table
    }
}

/// A table's rows as a read began; see the glossary.
#[derive(Clone, Default)]
pub struct Version {
    frozen: Arc<Vec<Entry>>,
    delta: Arc<Delta>,
    newest: Option<Value<'static>>,
    /// The parts that hold the delta, on disk.
    delta_parts: Arc<Vec<i64>>,
    /// Whether a row of the delta came after one with a greater `order` value.
    unsorted: bool,
    /// The delta sorted, once an append or a read has made it.
    sorted: Arc<OnceLock<Arc<Delta>>>,
}

/// A frozen entry: blocks, and where they are on disk.
#[derive(Clone)]
struct Entry {
    blocks: Arc<Blocks>,
    /// See the glossary. An entry that replaces others has the least of their places before
    /// it is stored, and a new one has none.
    place: Option<i64>,
    /// The part of each block, once it is stored.
    parts: Vec<i64>,
    /// See the glossary. None when no row is deleted.
    deleted: Option<Arc<Bits>>,
    /// The least and greatest key of the rows, deleted or not, once `locate()` has
    /// needed them, or none if there are no rows.
    keys: Arc<OnceLock<Option<KeyRange>>>,
}

impl Entry {
    fn new(blocks: Blocks) -> Entry {
        Entry::replacing(blocks, None)
    }

    /// An entry of `blocks` in the place of entries whose least place is `place`.
    fn replacing(blocks: Blocks, place: Option<i64>) -> Entry {
        Entry::stored(Arc::new(blocks), place, Vec::new())
    }

    fn stored(blocks: Arc<Blocks>, place: Option<i64>, parts: Vec<i64>) -> Entry {
        Entry {
            blocks,
            place,
            parts,
            deleted: None,
            keys: Arc::default(),
        }
    }

    /// How many of the rows are not deleted.
    fn live(&self) -> usize {
        self.len() - self.deleted.as_ref().map_or(0, |deleted| deleted.count())
    }

    /// Calls `each` with the place and the fields of each row that is not deleted, until
    /// it gives false.
    fn visit_live(&self, each: &mut dyn FnMut(usize, &dyn Record) -> Result<bool>) -> Result<()> {
        let (mut place, mut going, mut outcome) = (0, true, Ok(()));
        self.blocks.visit(0, usize::MAX, &mut |record| {
            let at = place;
            place += 1;
            if !going || self.deleted.as_ref().is_some_and(|deleted| deleted.get(at)) {
                return;
            }
            match each(at, record) {
                Ok(true) => {}
                Ok(false) => going = false,
                Err(error) => {
                    outcome = Err(error);
                    going = false;
                }
            }
        });
        outcome
    }

    /// Gives the rows that are not deleted to `stage`: as `Blocks::replay()` gives them if
    /// none is, and otherwise one by one, as a batch would hold deleted rows.
    fn replay_live(&self, stage: &mut dyn Stage, layout: &Layout) -> Result<()> {
        if self.deleted.is_none() {
            return self.blocks.replay(stage, layout);
        }
        self.visit_live(&mut |_, record| {
            stage.push(record)?;
            Ok(!stage.done())
        })
    }

    /// The part of the block that holds the row at `place`, and the row's place in it.
    fn part_of(&self, mut place: usize) -> Result<(i64, i64)> {
        for (at, part) in self.parts.iter().enumerate() {
            let rows = self.rows_of(at);
            if place < rows {
                return Ok((*part, place as i64));
            }
            place -= rows;
        }
        bail!("a row of a column table is in no stored block")
    }

    /// See `keys` in the struct.
    fn keys(&self, table: &Appended) -> Result<Option<&KeyRange>> {
        if self.keys.get().is_none() {
            let mut range: Option<KeyRange> = None;
            let mut failed = None;
            self.blocks
                .visit(0, usize::MAX, &mut |record| match table.key_of(record) {
                    Ok(key) => match &mut range {
                        None => range = Some((key.clone(), key)),
                        Some((least, greatest)) => {
                            if key < *least {
                                *least = key;
                            } else if key > *greatest {
                                *greatest = key;
                            }
                        }
                    },
                    Err(error) => {
                        failed.get_or_insert(error);
                    }
                });
            if let Some(error) = failed {
                return Err(error);
            }
            let _ = self.keys.set(range);
        }
        Ok(self.keys.get().and_then(Option::as_ref))
    }
}

/// The least and greatest of some keys.
type KeyRange = (Vec<u8>, Vec<u8>);

/// Where a row of a version is: a frozen entry and the row's place in it, or its place
/// in the delta.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Frozen(usize, usize),
    Delta(usize),
}

impl std::ops::Deref for Entry {
    type Target = Blocks;

    fn deref(&self) -> &Blocks {
        &self.blocks
    }
}

/// The rows of a delta, in chunks of `CHUNK`, so that an append to a delta that a version
/// read holds copies one chunk. Every chunk but the last is full.
#[derive(Clone, Default)]
pub(super) struct Delta {
    chunks: Vec<Arc<Chunk>>,
    len: usize,
}

#[derive(Clone, Default)]
struct Chunk {
    rows: Vec<Row>,
    /// The rows as a block, once a read has needed them so. Only a full chunk has one.
    blocks: OnceLock<Arc<Blocks>>,
}

#[cfg(not(test))]
const CHUNK: usize = 1024;
/// Small, so that the tests' deltas span chunks.
#[cfg(test)]
const CHUNK: usize = 4;

impl Delta {
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn get(&self, place: usize) -> &Row {
        &self.chunks[place / CHUNK].rows[place % CHUNK]
    }

    fn last(&self) -> Option<&Row> {
        self.len.checked_sub(1).map(|place| self.get(place))
    }

    fn iter_from(&self, from: usize) -> impl Iterator<Item = &Row> {
        let chunks = self.chunks.iter().skip(from / CHUNK);
        chunks.flat_map(|chunk| chunk.rows.iter()).skip(from % CHUNK)
    }

    fn iter(&self) -> impl Iterator<Item = &Row> {
        self.iter_from(0)
    }

    fn push(&mut self, row: Row) {
        match self.chunks.last_mut().filter(|chunk| chunk.rows.len() < CHUNK) {
            Some(chunk) => Arc::make_mut(chunk).rows.push(row),
            None => self.chunks.push(Arc::new(Chunk {
                rows: vec![row],
                blocks: OnceLock::new(),
            })),
        }
        self.len += 1;
    }

    fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        self.chunks.truncate(len.div_ceil(CHUNK));
        if let Some(chunk) = self.chunks.last_mut().filter(|_| !len.is_multiple_of(CHUNK)) {
            let chunk = Arc::make_mut(chunk);
            chunk.rows.truncate(len % CHUNK);
            chunk.blocks = OnceLock::new();
        }
        self.len = len;
    }
}

impl Delta {
    /// Gives the rows to `stage`, those of full chunks as blocks.
    fn read(&self, stage: &mut dyn Stage, layout: &Layout) -> Result<()> {
        for chunk in &self.chunks {
            if stage.done() {
                break;
            }
            if chunk.rows.len() < CHUNK {
                for row in &chunk.rows {
                    stage.push(row)?;
                    if stage.done() {
                        break;
                    }
                }
                continue;
            }
            let blocks = match chunk.blocks.get() {
                Some(blocks) => blocks,
                None => {
                    let mut blocks = Blocks::default();
                    chunk.rows.iter().try_for_each(|row| blocks.push(row))?;
                    blocks.finish()?;
                    chunk.blocks.get_or_init(|| Arc::new(blocks))
                }
            };
            blocks.replay_on(stage, layout, 1)?;
        }
        Ok(())
    }
}

impl FromIterator<Row> for Delta {
    fn from_iter<I: IntoIterator<Item = Row>>(rows: I) -> Delta {
        let mut delta = Delta::default();
        rows.into_iter().for_each(|row| delta.push(row));
        delta
    }
}

/// What puts a table back as it was before a change. A whole version keeps the delta shared,
/// which has the next append copy its last chunk, so it is held only by a change that replaces
/// the delta.
pub(super) enum Before {
    /// How many rows and parts the delta had, and whether it was unsorted.
    Added(usize, usize, bool),
    Frozen(Version),
}

impl Version {
    /// How many rows there are.
    pub fn len(&self) -> usize {
        self.frozen.iter().map(Entry::live).sum::<usize>() + self.delta.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn same(&self, other: &Version) -> bool {
        Arc::ptr_eq(&self.frozen, &other.frozen)
            && Arc::ptr_eq(&self.delta, &other.delta)
            && Arc::ptr_eq(&self.delta_parts, &other.delta_parts)
    }

    fn clear_delta(&mut self) {
        self.delta = Arc::default();
        self.unsorted = false;
        self.sorted = Arc::default();
    }

    fn restore(&mut self, before: Before) {
        match before {
            Before::Frozen(whole) => *self = whole,
            Before::Added(rows, parts, unsorted) => {
                Arc::make_mut(&mut self.delta).truncate(rows);
                Arc::make_mut(&mut self.delta_parts).truncate(parts);
                self.unsorted = unsorted;
                self.sorted = Arc::default();
            }
        }
    }
}

impl Appended {
    /// The table `name` of rows of `schema`, ordered by the field `order` names.
    pub(super) fn new(name: &str, schema: Arc<Schema>, order: Option<&str>) -> Result<Appended> {
        if !schema.indexes.is_empty() {
            bail!("{name}: a column table has no index, so its schema names none");
        }
        let mut key = Vec::with_capacity(schema.key.len());
        for field in &schema.key {
            let Some(at) = schema.fields.iter().position(|(known, _)| known == field) else {
                bail!("{name}: the key names {field}, which is not a field of the schema");
            };
            let kind = &schema.fields[at].1;
            if kind.optional {
                bail!("{name}: the key names {field}, which may be missing, so it could not name a row");
            }
            if matches!(kind.kind, Kind::Any | Kind::List(_) | Kind::Object(_)) {
                bail!(
                    "{name}: the key names {field}, a field of {}, which cannot name a row",
                    kind.name()
                );
            }
            key.push(at);
        }
        let order = match order {
            None => None,
            Some(field) => {
                let Some(at) = schema.fields.iter().position(|(known, _)| known == field) else {
                    bail!("{name}: order names {field}, which is not a field of the schema");
                };
                let kind = &schema.fields[at].1;
                if kind.optional {
                    bail!("{name}: order names {field}, which may be missing, so a row could not be placed");
                }
                if matches!(kind.kind, Kind::Any | Kind::List(_) | Kind::Object(_) | Kind::Enum(_)) {
                    bail!(
                        "{name}: order names {field}, a field of {}, whose values have no order",
                        kind.name()
                    );
                }
                Some(at)
            }
        };
        Ok(Appended {
            name: name.to_string(),
            schema,
            order,
            key,
            version: Locked::default(),
            full: Word::new(BLOCK),
            disk: Locked::default(),
            declaration: None,
            plain: OnceLock::new(),
            rewrites: Word::new(0),
        })
    }

    /// The table as it is now, for the threads that read, or none if its schema calls the
    /// program's functions as rows are read. Nothing changes the table it gives.
    pub(super) fn published(&self) -> Option<Appended> {
        let plain = self
            .plain
            .get_or_init(|| super::published::plain(&self.schema).map(Arc::new));
        Some(Appended {
            name: self.name.clone(),
            schema: plain.clone()?,
            order: self.order,
            key: self.key.clone(),
            version: Locked::new(self.version()),
            full: Word::new(self.full.get()),
            disk: Locked::default(),
            declaration: None,
            plain: OnceLock::new(),
            rewrites: Word::new(0),
        })
    }

    /// Whether `published` holds the rows this table has now.
    pub(super) fn holds_now(&self, published: &Appended) -> bool {
        self.version.borrow().same(&published.version.borrow())
    }

    /// The rows as they are now, which later appends do not change.
    pub fn version(&self) -> Version {
        self.version.borrow().clone()
    }

    /// What puts back the rows there are now, after a change that freezes the delta or does not.
    fn before(&self, freezes: bool) -> Before {
        let version = self.version.borrow();
        match freezes {
            true => Before::Frozen(version.clone()),
            false => Before::Added(version.delta.len(), version.delta_parts.len(), version.unsorted),
        }
    }

    /// Puts back the rows of `before`, as a transaction that fails does.
    ///
    /// NOTE: the changes after `before` have to be undone first, the last one first.
    pub(super) fn restore(&self, before: Before) {
        self.version.borrow_mut().restore(before);
    }

    /// Takes the rows of `live`, which another Lua may have added to.
    pub(super) fn hold(&self, live: &LiveColumns) {
        self.version.set(live.version.clone());
    }

    /// Whether `live` has the rows of this table.
    pub(super) fn is(&self, live: &LiveColumns) -> bool {
        live.version.same(&self.version.borrow())
    }

    /// The table for the other Luas.
    pub(super) fn live(&self) -> LiveColumns {
        let disk = self.disk.borrow();
        LiveColumns {
            declaration: self.declaration.clone().expect("a table of a shared store has one"),
            version: self.version(),
            disk: disk
                .as_ref()
                .map(|disk| (disk.pages.clone(), disk.next.clone(), disk.retired.clone())),
        }
    }

    /// Adds `rows`, which fit the schema, after those there are, and freezes the delta
    /// once it holds a block. Adds none if a row's `order` value is before the newest.
    fn append(&self, mut rows: Vec<Row>) -> Result<()> {
        let newest = self.version.borrow().newest.clone();
        if let (Some(at), Some(newest)) = (self.order, newest) {
            let mut late = Vec::new();
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                match self.compare(&row[at], &newest)? {
                    Ordering::Less => late.push(row),
                    _ => kept.push(row),
                }
            }
            rows = kept;
            if !late.is_empty() {
                self.place_late(late, at)?;
            }
        }
        let mut version = self.version.borrow_mut();
        let sorted = match version.unsorted {
            true => version.sorted.get().cloned(),
            false => Some(version.delta.clone()),
        };
        let from = version.delta.len();
        let held = Arc::make_mut(&mut version.delta);
        rows.iter().for_each(|row| held.push(row.clone()));
        self.note_order(&mut version, from)?;
        if let (Some(at), Some(sorted), true) = (self.order, sorted, version.unsorted) {
            let merged = self.merged(&sorted, rows, at)?;
            version.sorted = Arc::new(OnceLock::from(Arc::new(merged)));
        }
        let full = version.delta.len() >= self.full.get();
        drop(version);
        if full {
            self.freeze()?;
        }
        Ok(())
    }

    /// Takes the rows that the parts hold. Unless `all` is set, it reads only the parts after
    /// those it has taken.
    fn load(&self, all: bool) -> Result<()> {
        let Some(disk) = self.disk.borrow().clone() else {
            return Ok(());
        };
        let stored = definition(&disk.parts)?.map(|(stored, _)| stored);
        let rewrites = stored
            .as_ref()
            .and_then(|stored| stored["rewrites"].as_u64())
            .unwrap_or(0);
        let all = all || rewrites != self.rewrites.replace(rewrites);
        let mut version = match all {
            true => Version::default(),
            false => self.version(),
        };
        let frozen = version.frozen.iter().flat_map(|entry| entry.parts.iter()).max();
        let taken = frozen.max(version.delta_parts.last()).copied();
        let mut last = taken.unwrap_or(0);
        let mut heads = Vec::new();
        let mut delta = Blocks::default();
        let mut delta_parts = Vec::new();
        // NOTE: a part that a retired one names is not used again, as `purge()` would delete
        // its columns.
        let mut named = 0;
        let from = disk
            .parts
            .key_of(|_| Value::Int(if all { i64::MIN } else { last + 1 }))?;
        disk.parts.scan_from(&from, |_, values| {
            let (Value::Int(part), Value::Bool(frozen), Value::Scalar(Scalar::Bytes(packed)), Value::Int(place)) =
                (&values[0], &values[1], &values[2], &values[3])
            else {
                bail!("{}: a part is damaged", self.name);
            };
            if *part <= 0 {
                named = named.max(-part);
                return Ok(true);
            }
            last = *part;
            match frozen {
                true => heads.push((*place, *part, packed.clone())),
                false => {
                    delta.push_packed(packed)?;
                    delta_parts.push(*part);
                }
            }
            Ok(true)
        })?;
        disk.refresh();
        disk.next.set(disk.next.get().max(last.max(named) + 1));
        if !heads.is_empty() {
            heads.sort_by_key(|(place, part, _)| (*place, *part));
            // The commit that froze these blocks removed the delta there was.
            version.clear_delta();
            version.delta_parts = Arc::default();
            let frozen = Arc::make_mut(&mut version.frozen);
            for (place, part, head) in &heads {
                let mut blocks = Blocks::default();
                blocks.push_stored(head, disk.source(*part))?;
                frozen.push(Entry::stored(Arc::new(blocks), Some(*place), vec![*part]));
            }
            if let (Some(at), Some(blocks)) = (self.order, frozen.last()) {
                version.newest = Some(blocks.last(at)?);
            }
        }
        if !delta_parts.is_empty() {
            Arc::make_mut(&mut version.delta_parts).extend(delta_parts);
            let from = version.delta.len();
            let rows = Arc::make_mut(&mut version.delta);
            delta.visit(0, usize::MAX, &mut |record| {
                rows.push((0..record.len()).map(|at| record.get(at).owned()).collect());
            });
            self.note_order(&mut version, from)?;
        }
        self.mark_deleted(&disk, &mut version)?;
        *self.version.borrow_mut() = version;
        Ok(())
    }

    /// Begins an append.
    pub fn adding(self: &Arc<Self>) -> Adding {
        Adding {
            table: self.clone(),
            rows: Vec::new(),
            packed: None,
            count: 0,
            keys: Vec::new(),
        }
    }

    /// Puts `late`, rows whose `order` value is before the newest, into the frozen entries
    /// they fall in; see the glossary.
    fn place_late(&self, mut late: Vec<Row>, at: usize) -> Result<()> {
        self.sort(&mut late, at)?;
        let mut version = self.version.borrow_mut();
        let frozen = Arc::make_mut(&mut version.frozen);
        let firsts = frozen
            .iter()
            .map(|blocks| blocks.first(at))
            .collect::<Result<Vec<_>>>()?;
        let mut targets: Vec<(usize, Vec<Row>)> = Vec::new();
        for row in late {
            // The first entry whose first value is after the row's.
            let (mut low, mut high) = (0, firsts.len());
            while low < high {
                let middle = (low + high) / 2;
                match self.compare(&firsts[middle], &row[at])? {
                    Ordering::Greater => high = middle,
                    _ => low = middle + 1,
                }
            }
            let target = low.saturating_sub(1);
            match targets.last_mut().filter(|(last, _)| *last == target) {
                Some((_, rows)) => rows.push(row),
                None => targets.push((target, vec![row])),
            }
        }
        for (target, rows) in targets {
            let mut held: Vec<Row> = Vec::with_capacity(frozen[target].live() + rows.len());
            frozen[target].visit_live(&mut |_, record| {
                held.push((0..record.len()).map(|at| record.get(at).owned()).collect());
                Ok(true)
            })?;
            let mut blocks = Blocks::default();
            let mut given = rows.into_iter().peekable();
            for row in held {
                while let Some(new) =
                    given.next_if(|new| matches!(self.compare(&new[at], &row[at]), Ok(Ordering::Less)))
                {
                    blocks.push(&new)?;
                }
                blocks.push(&row)?;
            }
            given.try_for_each(|row| blocks.push(&row))?;
            blocks.finish()?;
            frozen[target] = Entry::replacing(blocks, frozen[target].place);
        }
        Ok(())
    }

    /// `packed` less its late rows, which go into the frozen entries they fall in.
    fn without_late(&self, packed: Packed, at: usize) -> Result<Packed> {
        let newest = self.version.borrow().newest.clone();
        let (Some(newest), Some((least, _))) = (newest, &packed.bounds) else {
            return Ok(packed);
        };
        if self.compare(least, &newest)? != Ordering::Less {
            return Ok(packed);
        }
        let mut split = Split {
            table: self,
            at,
            newest: &newest,
            late: Vec::new(),
            rest: Packed::default(),
        };
        packed.blocks.replay(&mut split, &Layout::named(self.fields()))?;
        let Split { late, mut rest, .. } = split;
        rest.blocks.finish()?;
        self.place_late(late, at)?;
        Ok(rest)
    }

    /// Adds `packed` after the rows there are, and freezes the delta. Its late rows go into
    /// the frozen entries they fall in.
    fn append_packed(&self, mut packed: Packed) -> Result<()> {
        packed.blocks.finish()?;
        if let Some(at) = self.order {
            packed = self.without_late(packed, at)?;
        }
        if packed.blocks.is_empty() {
            return Ok(());
        }
        if let (Some(at), Some((least, greatest))) = (self.order, packed.bounds.take()) {
            let delta = self.version.borrow().delta.clone();
            let mut newest = greatest;
            let mut mixed = packed.unsorted;
            for row in delta.iter() {
                mixed |= self.compare(&row[at], &least)? == Ordering::Greater;
                if self.compare(&row[at], &newest)? == Ordering::Greater {
                    newest = row[at].clone();
                }
            }
            let blocks = match mixed {
                true => self.sorted_blocks(at, &delta, &packed.blocks)?,
                false => {
                    self.freeze()?;
                    packed.blocks
                }
            };
            let mut version = self.version.borrow_mut();
            Arc::make_mut(&mut version.frozen).push(Entry::new(blocks));
            version.clear_delta();
            version.newest = Some(newest);
            return Ok(());
        }
        self.freeze()?;
        Arc::make_mut(&mut self.version.borrow_mut().frozen).push(Entry::new(packed.blocks));
        Ok(())
    }

    /// The rows of `delta` and then those of `blocks`, in blocks sorted by the field at `at`,
    /// as `sorted()` sorts them.
    fn sorted_blocks(&self, at: usize, delta: &Delta, blocks: &Blocks) -> Result<Blocks> {
        let made = Rc::new(RefCell::new(Blocks::default()));
        let key = SortKey {
            expr: Expr::Position(at),
            direction: Direction::default(),
        };
        let layout = Layout::named(self.fields());
        let mut sort = Sort::new(vec![key], None, Box::new(Into(made.clone())));
        sort.start(&layout)?;
        delta.iter().try_for_each(|row| sort.push(row))?;
        blocks.replay(&mut sort, &layout)?;
        sort.finish()?;
        drop(sort);
        Ok(made.take())
    }

    /// Moves the delta into blocks; see the glossary.
    fn freeze(&self) -> Result<()> {
        let mut version = self.version.borrow_mut();
        if version.delta.is_empty() {
            return Ok(());
        }
        let rows = self.delta(&version)?;
        let mut blocks = Blocks::default();
        for row in rows.iter() {
            blocks.push(row)?;
        }
        blocks.finish()?;
        if let Some(at) = self.order {
            version.newest = rows.last().map(|row| row[at].clone());
        }
        Arc::make_mut(&mut version.frozen).push(Entry::new(blocks));
        version.clear_delta();
        self.merge(&mut version)
    }

    /// Merges the last frozen entries while they are of about the same size and fit a
    /// block together; see the glossary. Each row is then rewritten about as many times
    /// as the size of a block doubles from that of the freeze that made it.
    fn merge(&self, version: &mut Version) -> Result<()> {
        let layout = Layout::named(self.fields());
        loop {
            let frozen = Arc::make_mut(&mut version.frozen);
            let [.., earlier, later] = &frozen[..] else {
                return Ok(());
            };
            let (earlier_rows, later_rows) = (earlier.live(), later.live());
            if earlier_rows + later_rows > self.full.get() || later_rows * 2 < earlier_rows {
                return Ok(());
            }
            let made = Rc::new(RefCell::new(Blocks::default()));
            let mut into = Into(made.clone());
            earlier.replay_live(&mut into, &layout)?;
            later.replay_live(&mut into, &layout)?;
            into.finish()?;
            drop(into);
            let place = [earlier.place, later.place].into_iter().flatten().min();
            frozen.truncate(frozen.len() - 2);
            frozen.push(Entry::replacing(made.take(), place));
        }
    }

    /// Drops the rows whose `order` value is before `before`, or every row without it.
    fn drop_rows(&self, before: Option<&Value<'static>>) -> Result<()> {
        let mut version = self.version.borrow_mut();
        let Some(before) = before else {
            *version = Version::default();
            return Ok(());
        };
        let Some(at) = self.order else {
            bail!("{}: rows are dropped by their order, and the table has none", self.name);
        };
        let layout = Layout::named(self.fields());
        let mut frozen = Vec::with_capacity(version.frozen.len());
        let mut kept_whole = false;
        for blocks in version.frozen.iter() {
            if kept_whole {
                frozen.push(blocks.clone());
                continue;
            }
            if self.compare(&blocks.last(at)?, before)? == Ordering::Less {
                continue;
            }
            // The first entry with a row to keep, after which every row is kept.
            kept_whole = true;
            let made = Rc::new(RefCell::new(Blocks::default()));
            let mut from = From {
                into: Into(made.clone()),
                table: self,
                at,
                before,
                dropped: 0,
            };
            blocks.replay_live(&mut from, &layout)?;
            from.into.finish()?;
            let dropped = from.dropped;
            drop(from);
            frozen.push(match dropped {
                0 => blocks.clone(),
                _ => Entry::replacing(made.take(), blocks.place),
            });
        }
        if frozen.is_empty() {
            version.newest = None;
        }
        version.frozen = Arc::new(frozen);
        let mut kept = Vec::with_capacity(version.delta.len());
        for row in version.delta.iter() {
            if self.compare(&row[at], before)? != Ordering::Less {
                kept.push(row.clone());
            }
        }
        if kept.len() < version.delta.len() {
            version.clear_delta();
            version.delta = Arc::new(kept.into_iter().collect());
            self.note_order(&mut version, 0)?;
        }
        Ok(())
    }

    /// The type of the `order` field, if there is one.
    pub fn order_type(&self) -> Option<&Type> {
        self.order.map(|at| &self.schema.fields[at].1)
    }

    /// The names of the fields, in the schema's order.
    pub fn fields(&self) -> Vec<String> {
        self.schema.fields.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Gives the rows of `version` to `stage`, ordered by the `order` field if there is
    /// one, and otherwise as they were appended: the frozen blocks as batches, then the
    /// delta row by row. Calls neither `start()` nor `finish()`.
    pub fn read(&self, version: &Version, stage: &mut dyn Stage) -> Result<()> {
        let layout = Layout::named(self.fields());
        for entry in version.frozen.iter() {
            if stage.done() {
                return Ok(());
            }
            entry.replay_live(stage, &layout)?;
        }
        self.delta(version)?.read(stage, &layout)
    }

    /// The delta of `version` in the order it is read in: sorted by the `order` field if
    /// there is one, and otherwise as the rows were appended. A sort keeps the order rows
    /// were appended in among those with the same value.
    fn delta(&self, version: &Version) -> Result<Arc<Delta>> {
        let Some(at) = self.order.filter(|_| version.unsorted) else {
            return Ok(version.delta.clone());
        };
        if let Some(sorted) = version.sorted.get() {
            return Ok(sorted.clone());
        }
        let mut rows: Vec<Row> = version.delta.iter().cloned().collect();
        self.sort(&mut rows, at)?;
        Ok(version
            .sorted
            .get_or_init(|| Arc::new(rows.into_iter().collect()))
            .clone())
    }

    /// Sorts `rows` by the field at `at`, keeping the order of those with the same value.
    fn sort(&self, rows: &mut [Row], at: usize) -> Result<()> {
        let mut failed = None;
        rows.sort_by(|a, b| {
            self.compare(&a[at], &b[at]).unwrap_or_else(|error| {
                failed.get_or_insert(error);
                Ordering::Equal
            })
        });
        failed.map_or(Ok(()), Err)
    }

    /// `sorted`, a sorted delta, with `rows` after it, as `delta()` would sort them. The
    /// chunks before the first place a row goes are kept, with their blocks.
    fn merged(&self, sorted: &Delta, mut rows: Vec<Row>, at: usize) -> Result<Delta> {
        self.sort(&mut rows, at)?;
        let Some(first) = rows.first() else {
            return Ok(sorted.clone());
        };
        // The first place whose row is after `first`, as rows with the same value stay
        // in the order they came.
        let (mut low, mut high) = (0, sorted.len());
        while low < high {
            let middle = (low + high) / 2;
            match self.compare(&sorted.get(middle)[at], &first[at])? {
                Ordering::Greater => high = middle,
                _ => low = middle + 1,
            }
        }
        let kept = low / CHUNK;
        let mut merged = Delta {
            chunks: sorted.chunks[..kept].to_vec(),
            len: kept * CHUNK,
        };
        let mut held = sorted.iter_from(kept * CHUNK).peekable();
        let mut given = rows.into_iter().peekable();
        loop {
            let take_held = match (held.peek(), given.peek()) {
                (Some(old), Some(new)) => self.compare(&new[at], &old[at])? != Ordering::Less,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            match take_held {
                true => merged.push(held.next().expect("peeked").clone()),
                false => merged.push(given.next().expect("peeked")),
            }
        }
        Ok(merged)
    }

    /// Notes whether the rows of the delta from `from` on keep it sorted.
    fn note_order(&self, version: &mut Version, from: usize) -> Result<()> {
        version.sorted = Arc::default();
        let Some(at) = self.order.filter(|_| !version.unsorted) else {
            return Ok(());
        };
        for place in from.max(1)..version.delta.len() {
            let (before, row) = (version.delta.get(place - 1), version.delta.get(place));
            if self.compare(&row[at], &before[at])? == Ordering::Less {
                version.unsorted = true;
                break;
            }
        }
        Ok(())
    }

    fn compare(&self, a: &Value<'_>, b: &Value<'_>) -> Result<Ordering> {
        crate::group::compare(&self.name, a, b)
    }

    /// The rows as they are now, as `read()` gives them.
    pub fn rows(&self) -> Result<Vec<Row>> {
        let mut rows = Vec::with_capacity(self.version().len());
        self.read(&self.version(), &mut Collect(&mut rows))?;
        Ok(rows)
    }

    /// Whether the schema names a key; see the glossary.
    pub fn keyed(&self) -> bool {
        !self.key.is_empty()
    }

    /// The key of the row `record`, as `key_bytes()` gives it.
    fn key_of(&self, record: &dyn Record) -> Result<Vec<u8>> {
        let mut key = Vec::new();
        for at in &self.key {
            super::codec::key(&mut key, &record.get(*at)).with_context(|| self.name.clone())?;
        }
        Ok(key)
    }

    /// The key whose fields have `values`, in the key's order and of their fields' types.
    pub fn key_bytes(&self, values: &[Value<'_>]) -> Result<Vec<u8>> {
        ensure!(
            values.len() == self.key.len(),
            "{}: a key has {} fields",
            self.name,
            self.key.len()
        );
        let mut key = Vec::new();
        for value in values {
            super::codec::key(&mut key, value).with_context(|| self.name.clone())?;
        }
        Ok(key)
    }

    /// The places of the rows of `version` whose keys are among `keys`, with the rows.
    /// A frozen entry is read only if its range of keys holds one of them.
    fn locate(&self, version: &Version, keys: &std::collections::BTreeSet<Vec<u8>>) -> Result<Vec<(Place, Row)>> {
        let mut found = Vec::new();
        if keys.is_empty() {
            return Ok(found);
        }
        for (index, entry) in version.frozen.iter().enumerate() {
            let Some((least, greatest)) = entry.keys(self)? else {
                continue;
            };
            if keys.range(least.clone()..=greatest.clone()).next().is_none() {
                continue;
            }
            entry.visit_live(&mut |place, record| {
                if keys.contains(&self.key_of(record)?) {
                    let row = (0..record.len()).map(|at| record.get(at).owned()).collect();
                    found.push((Place::Frozen(index, place), row));
                }
                Ok(true)
            })?;
        }
        for (place, row) in version.delta.iter().enumerate() {
            if keys.contains(&self.key_of(row)?) {
                found.push((Place::Delta(place), row.clone()));
            }
        }
        Ok(found)
    }

    /// Fails if a row has one of `keys`, or two of them are the same.
    fn check_new(&self, keys: &[Vec<u8>]) -> Result<()> {
        let set: std::collections::BTreeSet<Vec<u8>> = keys.iter().cloned().collect();
        ensure!(set.len() == keys.len(), "{}: two rows have the same key", self.name);
        ensure!(
            self.locate(&self.version(), &set)?.is_empty(),
            "{}: a row has this key",
            self.name
        );
        Ok(())
    }

    /// Deletes the rows whose keys are among `keys`, and gives them. A row of the delta
    /// goes at once, and one of a frozen entry is marked; see `deleted` in the glossary.
    fn delete_keys(&self, keys: &std::collections::BTreeSet<Vec<u8>>) -> Result<Vec<Row>> {
        let found = self.locate(&self.version(), keys)?;
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let mut version = self.version.borrow_mut();
        let mut gone = HashSet::new();
        let mut marked: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
        for (place, _) in &found {
            match *place {
                Place::Delta(at) => drop(gone.insert(at)),
                Place::Frozen(index, at) => marked.entry(index).or_default().push(at),
            }
        }
        if !gone.is_empty() {
            let kept: Delta = version
                .delta
                .iter()
                .enumerate()
                .filter(|(at, _)| !gone.contains(at))
                .map(|(_, row)| row.clone())
                .collect();
            version.clear_delta();
            version.delta = Arc::new(kept);
            self.note_order(&mut version, 0)?;
        }
        if !marked.is_empty() {
            let layout = Layout::named(self.fields());
            let frozen = Arc::make_mut(&mut version.frozen);
            let mut emptied = Vec::new();
            for (index, places) in marked {
                let entry = &mut frozen[index];
                let mut deleted = entry
                    .deleted
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| Bits::zeros(entry.len()));
                places.iter().for_each(|at| deleted.set(*at));
                let count = deleted.count();
                if count == entry.len() {
                    emptied.push(index);
                    continue;
                }
                entry.deleted = Some(Arc::new(deleted));
                if count * REWRITTEN >= entry.len() {
                    let made = Rc::new(RefCell::new(Blocks::default()));
                    let mut into = Into(made.clone());
                    entry.replay_live(&mut into, &layout)?;
                    into.finish()?;
                    drop(into);
                    *entry = Entry::replacing(made.take(), entry.place);
                }
            }
            emptied.into_iter().rev().for_each(|index| drop(frozen.remove(index)));
            if frozen.is_empty() {
                version.newest = None;
            }
        }
        Ok(found.into_iter().map(|(_, row)| row).collect())
    }

    /// Marks the deleted rows of the frozen entries of `version` as the markers on disk
    /// say; see the glossary.
    fn mark_deleted(&self, disk: &Disk, version: &mut Version) -> Result<()> {
        let mut blocks = HashMap::new();
        for (index, entry) in version.frozen.iter().enumerate() {
            let mut offset = 0;
            for (at, part) in entry.parts.iter().enumerate() {
                blocks.insert(*part, (index, offset));
                offset += entry.rows_of(at);
            }
        }
        let mut marked: HashMap<usize, Bits> = HashMap::new();
        disk.markers.scan(|_, values| {
            let (Value::Int(part), Value::Int(row)) = (&values[0], &values[1]) else {
                bail!("{}: a marker is damaged", disk.markers.name);
            };
            if let Some((index, offset)) = blocks.get(part) {
                let len = version.frozen[*index].len();
                marked
                    .entry(*index)
                    .or_insert_with(|| Bits::zeros(len))
                    .set(offset + *row as usize);
            }
            Ok(true)
        })?;
        let changed = |(index, entry): (usize, &Entry)| entry.deleted.as_deref() != marked.get(&index);
        if version.frozen.iter().enumerate().any(changed) {
            let frozen = Arc::make_mut(&mut version.frozen);
            for (index, entry) in frozen.iter_mut().enumerate() {
                entry.deleted = marked.remove(&index).map(Arc::new);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::schema::Type;
    use crate::stage::testing::Gather;

    /// A table of `value` and `n`, ordered by `value` if `ordered`, that moves 20 rows into blocks.
    fn table(ordered: bool, text: bool) -> Arc<Appended> {
        let kind = if text { Kind::Text } else { Kind::Integer };
        let schema = Schema {
            fields: vec![
                ("value".to_string(), Type::new(kind)),
                ("n".to_string(), Type::new(Kind::Integer)),
            ],
            ..Schema::default()
        };
        let table = Appended::new("t", Arc::new(schema), ordered.then_some("value")).unwrap();
        table.full.set(20);
        Arc::new(table)
    }

    fn read(table: &Appended, version: &Version) -> Vec<Vec<Value<'static>>> {
        let gather = Gather::new(true);
        let read = gather.rows.clone();
        let mut stage: Box<dyn Stage> = Box::new(gather);
        stage.start(&Layout::named(table.fields())).unwrap();
        table.read(version, &mut *stage).unwrap();
        stage.finish().unwrap();
        drop(stage);
        read.take()
    }

    proptest! {
        /// A delta gives the rows a list would, through pushes and truncations of any size,
        /// and a copy taken before them keeps its rows.
        #[test]
        fn a_delta_holds_what_a_list_would(steps in prop::collection::vec((any::<bool>(), 0usize..30), 1..20)) {
            let (mut delta, mut list, mut n) = (Delta::default(), Vec::new(), 0i64);
            let mut copies = Vec::new();
            for (pushes, count) in steps {
                copies.push((delta.clone(), list.clone()));
                match pushes {
                    true => (0..count).for_each(|_| {
                        n += 1;
                        let row: Row = vec![Value::Int(n)].into();
                        delta.push(row.clone());
                        list.push(row);
                    }),
                    false => {
                        let len = count.min(list.len());
                        delta.truncate(len);
                        list.truncate(len);
                    }
                }
                prop_assert_eq!(delta.len(), list.len());
                let from = count.min(list.len());
                prop_assert!(delta.iter_from(from).eq(list[from..].iter()));
                prop_assert_eq!(delta.last(), list.last());
            }
            for (delta, list) in copies {
                prop_assert!(delta.iter().eq(list.iter()));
            }
        }

        /// Whatever the sizes of the appends and the order of their rows, late ones included, a
        /// table gives every row that it did not drop, sorted by its order and then as they
        /// came, and a version read later is as it was.
        #[test]
        fn appends_of_any_size_are_read_as_if_sorted_at_once(
            ordered: bool,
            text: bool,
            appends in prop::collection::vec((0i64..60, prop::collection::vec(0i64..40, 0..40), 0u8..8), 1..16),
        ) {
            let table = table(ordered, text);
            let value = |value: i64| match text {
                true => Value::Str(value.to_string().into()),
                false => Value::Int(value),
            };
            let order = |a: &Value<'static>, b: &Value<'static>| crate::group::compare("t", a, b).unwrap();
            let mut expected: Vec<Vec<Value<'static>>> = Vec::new();
            let mut n = 0;
            let mut before = None;
            for (from, values, then) in appends {
                let given: Vec<Vec<Value<'static>>> = values
                    .iter()
                    .map(|of| {
                        n += 1;
                        vec![value(from + of), Value::Int(n)]
                    })
                    .collect();
                let mut adding = table.adding();
                given.iter().for_each(|row| adding.push(row.clone().into()).unwrap());
                adding.finish().unwrap();
                expected.extend(given);
                if ordered {
                    expected.sort_by(|a, b| order(&a[0], &b[0]));
                }
                if then == 0 {
                    table.freeze().unwrap();
                }
                if then == 2 && ordered {
                    let before = value(from + 10);
                    table.drop_rows(Some(&before)).unwrap();
                    expected.retain(|row| order(&row[0], &before) != Ordering::Less);
                }
                if then == 3 && from % 4 == 0 {
                    table.drop_rows(None).unwrap();
                    expected.clear();
                }
                prop_assert_eq!(read(&table, &table.version()), expected.clone());
                prop_assert_eq!(table.version().len(), expected.len());
                if then == 1 {
                    before = Some((table.version(), expected.clone()));
                }
            }
            if let Some((version, expected)) = before {
                prop_assert_eq!(read(&table, &version), expected);
            }
        }
    }

    /// Freezes of a row or two are merged into few blocks, and a table without an order drops
    /// only every row.
    #[test]
    fn small_freezes_are_merged() {
        let table = table(false, false);
        for n in 0..200 {
            let mut adding = table.adding();
            adding.push(vec![Value::Int(n), Value::Int(n)].into()).unwrap();
            adding.finish().unwrap();
            table.freeze().unwrap();
        }
        let version = table.version();
        assert!(version.frozen.len() < 20, "{} entries", version.frozen.len());
        let expected: Vec<Vec<Value<'static>>> = (0..200).map(|n| vec![Value::Int(n), Value::Int(n)]).collect();
        assert_eq!(read(&table, &version), expected);
        assert!(table.drop_rows(Some(&Value::Int(5))).is_err());
        table.drop_rows(None).unwrap();
        assert_eq!(table.version().len(), 0);
    }

    /// A block that a drop retired keeps its columns on disk while a version holds it, and
    /// loses them at the next change after.
    #[test]
    fn a_retired_block_keeps_its_columns_while_a_version_holds_it() {
        use crate::store::disk::Sim;
        use crate::store::{Durability, Options};
        let sim = Arc::new(Sim::new());
        let store = Store::open_on(
            sim,
            Some(std::path::Path::new("/shop")),
            Options::new(Durability::Commit),
        )
        .unwrap();
        let made = table(true, false);
        let columns = store.columns("t", made.schema.clone(), Some("value")).unwrap();
        columns.full.set(20);
        let append = |from: i64| {
            let mut adding = columns.adding();
            (from..from + 20).for_each(|n| adding.push(vec![Value::Int(n), Value::Int(n)].into()).unwrap());
            store.append(adding).unwrap();
        };
        let stored = || {
            let data = columns.disk.borrow().as_ref().unwrap().data.clone();
            let mut count = 0;
            data.scan_from(&[], |_, _| {
                count += 1;
                Ok(true)
            })
            .unwrap();
            count
        };
        append(0);
        append(20);
        assert_eq!(stored(), 4);
        let held = columns.version();
        assert_eq!(store.drop_rows(&columns, Some(Value::Int(20))).unwrap(), 20);
        append(40);
        assert_eq!(stored(), 6);
        assert_eq!(read(&columns, &held).len(), 40);
        drop(held);
        append(60);
        assert_eq!(stored(), 6);
        let expected: Vec<Vec<Value<'static>>> = (20..80).map(|n| vec![Value::Int(n), Value::Int(n)]).collect();
        assert_eq!(read(&columns, &columns.version()), expected);
    }

    /// A column table on disk opens with the rows of every append that succeeded and of no
    /// other, through operations that fail, transactions that fail, drops, checkpoints and
    /// crashes. An append that failed as the disk did may be there whole after a crash.
    #[test]
    fn a_column_table_on_disk_keeps_what_it_took_through_failures_and_crashes() {
        use crate::store::crash::{generator, runs};
        use crate::store::disk::Sim;
        use crate::store::{Durability, Options};
        type Rows = Vec<Vec<Value<'static>>>;
        let open = |sim: &Arc<Sim>, ordered: bool| -> Result<(Store, Arc<Appended>)> {
            let disk = Arc::new(sim.clone());
            let options = Options::new(Durability::Commit);
            let store = Store::open_on(disk, Some(std::path::Path::new("/shop")), options)?;
            let made = table(ordered, false);
            let table = store.columns("t", made.schema.clone(), ordered.then_some("value"))?;
            table.full.set(20);
            Ok((store, table))
        };
        for seed in runs(60) {
            let mut random = generator(seed);
            let ordered = random(2) == 0;
            let mut sim = Sim::new();
            let (mut store, mut columns) = open(&sim, ordered).unwrap();
            let sorted = |mut rows: Rows| {
                if ordered {
                    rows.sort_by(|a, b| crate::group::compare("t", &a[0], &b[0]).unwrap());
                }
                rows
            };
            let (mut expected, mut unsure, mut n, mut from): (Rows, Option<Rows>, _, _) = (Vec::new(), None, 0, 0);
            for _ in 0..40 {
                let mut rows = |random: &mut dyn FnMut(u64) -> u64| -> Rows {
                    let count = [1, 2, 5, 20][random(4) as usize];
                    let rows = (0..count).map(|_| {
                        n += 1;
                        let late = if random(6) == 0 { random(40) as i64 } else { 0 };
                        vec![Value::Int(from + random(6) as i64 - late), Value::Int(n)]
                    });
                    let rows = rows.collect();
                    from += 6;
                    rows
                };
                let append = |store: &Store, rows: &Rows| -> Result<()> {
                    let mut adding = columns.adding();
                    rows.iter().try_for_each(|row| adding.push(row.clone().into()))?;
                    store.append(adding)
                };
                if random(8) == 0 {
                    sim.fail_after(1 + random(5));
                }
                let mut then = expected.clone();
                let outcome = match random(12) {
                    0 => store.freeze(&columns),
                    10 if ordered => {
                        let before = Value::Int(from - random(30) as i64);
                        let order = |row: &Vec<Value<'static>>| crate::group::compare("t", &row[0], &before).unwrap();
                        then.retain(|row| order(row) != Ordering::Less);
                        store.drop_rows(&columns, Some(before)).map(drop)
                    }
                    11 if random(4) == 0 => {
                        then.clear();
                        store.drop_rows(&columns, None).map(drop)
                    }
                    1 => store.checkpoint(),
                    2 => {
                        let (first, second) = (rows(&mut random), rows(&mut random));
                        let failed: Result<()> = store.transaction(|| {
                            append(&store, &first)?;
                            append(&store, &second)?;
                            bail!("the transaction fails")
                        });
                        assert!(failed.is_err());
                        Ok(())
                    }
                    3 => {
                        let (first, second) = (rows(&mut random), rows(&mut random));
                        then.extend(first.iter().chain(&second).cloned());
                        store.transaction(|| append(&store, &first).and_then(|()| append(&store, &second)))
                    }
                    _ => {
                        let rows = rows(&mut random);
                        then.extend(rows.iter().cloned());
                        append(&store, &rows)
                    }
                };
                let failed = outcome.is_err();
                match outcome {
                    Ok(()) => expected = then,
                    Err(_) => unsure = Some(then),
                }
                sim.clear_failure();
                assert_eq!(
                    read(&columns, &columns.version()),
                    sorted(expected.clone()),
                    "seed {seed}"
                );
                if failed || random(6) == 0 {
                    let crashed = sim.crashed(&mut random);
                    sim = crashed;
                    (store, columns) = open(&sim, ordered).unwrap_or_else(|error| panic!("seed {seed}: {error:#}"));
                    let found = read(&columns, &columns.version());
                    if let Some(unsure) = unsure.take().filter(|unsure| found == sorted(unsure.clone())) {
                        expected = unsure;
                    }
                    assert_eq!(found, sorted(expected.clone()), "seed {seed}: after a crash");
                }
            }
        }
    }

    /// A keyed column table on disk holds the rows a map by key would, through upserts,
    /// deletes, appends, freezes, checkpoints, transactions that fail and crashes, with
    /// deleted rows marked in frozen blocks and rewritten out of them.
    #[test]
    fn a_keyed_column_table_holds_what_a_map_would_through_deletes_and_crashes() {
        use std::collections::BTreeMap;

        use crate::store::crash::{generator, runs};
        use crate::store::disk::Sim;
        use crate::store::{Durability, Options};
        type Map = BTreeMap<i64, (i64, i64)>;
        let open = |sim: &Arc<Sim>| -> Result<(Store, Arc<Appended>)> {
            let disk = Arc::new(sim.clone());
            // The log is kept so that replay meets the rows logged as `Op::Columns`.
            let mut options = Options::new(Durability::Commit);
            options.log.keep = Some(i64::MAX);
            let store = Store::open_on(disk, Some(std::path::Path::new("/shop")), options)?;
            let field = |name: &str| (name.to_string(), Type::new(Kind::Integer));
            let schema = Schema {
                fields: vec![field("id"), field("value"), field("n")],
                key: vec!["id".to_string()],
                ..Schema::default()
            };
            let table = store.columns("t", Arc::new(schema), Some("value"))?;
            table.full.set(20);
            Ok((store, table))
        };
        let found = |table: &Appended| -> Map {
            let rows = read(table, &table.version());
            assert_eq!(rows.len(), table.version().len());
            let mut map = Map::new();
            for row in rows {
                let [Value::Int(id), Value::Int(value), Value::Int(n)] = row[..] else {
                    panic!("a row is three numbers");
                };
                assert!(map.insert(id, (value, n)).is_none(), "two rows have the key {id}");
            }
            map
        };
        for seed in runs(60) {
            let mut random = generator(seed);
            let mut sim = Sim::new();
            let (mut store, mut columns) = open(&sim).unwrap();
            let (mut expected, mut unsure, mut n): (Map, Option<Map>, i64) = (Map::new(), None, 0);
            for _ in 0..60 {
                let mut rows = |random: &mut dyn FnMut(u64) -> u64, fresh: bool| -> Vec<(i64, i64, i64)> {
                    let count = [1, 3, 10, 25][random(4) as usize];
                    let mut ids: Vec<i64> = (0..count)
                        .map(|_| {
                            if fresh {
                                1000 + n + random(1000) as i64 * 1000
                            } else {
                                random(80) as i64
                            }
                        })
                        .collect();
                    ids.sort_unstable();
                    ids.dedup();
                    ids.into_iter()
                        .map(|id| {
                            n += 1;
                            (id, random(200) as i64, n)
                        })
                        .collect()
                };
                let adding = |rows: &[(i64, i64, i64)]| -> Result<Adding> {
                    let mut adding = columns.adding();
                    for (id, value, n) in rows {
                        adding.push(vec![Value::Int(*id), Value::Int(*value), Value::Int(*n)].into())?;
                    }
                    Ok(adding)
                };
                let key = |id: i64| columns.key_bytes(&[Value::Int(id)]).unwrap();
                if random(8) == 0 {
                    sim.fail_after(1 + random(5));
                }
                let mut then = expected.clone();
                let outcome = match random(10) {
                    0 => store.freeze(&columns),
                    1 => store.checkpoint(),
                    2 | 3 => {
                        let ids: Vec<i64> = (0..1 + random(12)).map(|_| random(80) as i64).collect();
                        ids.iter().for_each(|id| {
                            then.remove(id);
                        });
                        let keys = ids.iter().map(|id| key(*id)).collect();
                        store.delete_columns(&columns, keys).map(drop)
                    }
                    4 => {
                        let rows = rows(&mut random, false);
                        let failed: Result<()> = store.transaction(|| {
                            store.upsert_columns(adding(&rows)?)?;
                            bail!("the transaction fails")
                        });
                        assert!(failed.is_err());
                        Ok(())
                    }
                    5 => {
                        let rows = rows(&mut random, true);
                        rows.iter().for_each(|(id, value, n)| {
                            then.insert(*id, (*value, *n));
                        });
                        store.append(adding(&rows).unwrap())
                    }
                    _ => {
                        let rows = rows(&mut random, false);
                        rows.iter().for_each(|(id, value, n)| {
                            then.insert(*id, (*value, *n));
                        });
                        store.upsert_columns(adding(&rows).unwrap())
                    }
                };
                let failed = outcome.is_err();
                match outcome {
                    Ok(()) => expected = then,
                    Err(_) => unsure = Some(then),
                }
                sim.clear_failure();
                assert_eq!(found(&columns), expected, "seed {seed}");
                if failed || random(6) == 0 {
                    sim = sim.crashed(&mut random);
                    (store, columns) = open(&sim).unwrap_or_else(|error| panic!("seed {seed}: {error:#}"));
                    let after = found(&columns);
                    if let Some(unsure) = unsure.take().filter(|unsure| after == *unsure) {
                        expected = unsure;
                    }
                    assert_eq!(after, expected, "seed {seed}: after a crash");
                }
            }
        }
    }
}

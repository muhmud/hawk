//! The Lua side of stores: `store()`, a store's `table()` and `transaction()`, the
//! writes and reads of a table, and archives of the log: `archive.to()` and `logs()`.
//!
//! Glossary:
//!   shop    a store, as `local shop = store("data/shop")` names it in examples
//!   key     the value of a table's key field, or a list of the values of its key
//!           fields in the schema's order, or a row that has them, e.g. `5`,
//!           `{ "eu", 5 }` or `{ region = "eu", id = 5 }`

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};

use super::merge::{policy, Policy};
use super::plan::Session;
use super::row::{from_lua, present, to_lua};
use super::stream::Stream;
use crate::bound::Bound;
use crate::schema::{Invalid, Partition, Schema};
use crate::store::log::Segment;
use crate::store::mirror::Confirm;
use crate::store::plan::Choice;
use crate::store::shared;
use crate::store::{self, Durability, Options, Put, Row, Store};
use crate::value::Value as Field;
use crate::wire::mirror::Mirroring;

pub(super) struct LuaStore {
    pub(super) store: Arc<Store>,
    /// The session whose streams read the store's tables.
    session: Rc<Session>,
    /// The views declared, by name; see `LuaView`.
    views: RefCell<std::collections::HashMap<String, AnyUserData>>,
    /// For a store that `mirror()` opened as a mirror, how that is doing.
    pub(super) mirroring: Option<Arc<Mirroring>>,
}

/// `shop:view(name, fn)`: a named stream, which `fn` makes each time the view is read.
/// It is not stored, as `fn` is a function of the program.
pub(super) struct LuaView {
    pub(super) name: String,
    function: Function,
}

impl LuaView {
    /// The stream of the view's rows, as its function makes it now.
    pub(super) fn stream(&self) -> mlua::Result<AnyUserData> {
        match self.function.call::<Value>(())? {
            Value::UserData(data) if data.is::<Stream>() => Ok(data),
            other => Err(mlua::Error::runtime(format!(
                "{}: a view's function returns a stream, not {}",
                self.name,
                other.type_name()
            ))),
        }
    }
}

impl UserData for LuaView {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `v:rows()`: the view's stream, which `where` and `select` take further as
        // they do a table's rows.
        methods.add_method("rows", |_, this, ()| this.stream());
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("view {}", this.name))
        });
    }
}

pub(super) struct LuaTable {
    pub(super) store: Arc<Store>,
    pub(super) table: Arc<store::Table>,
    pub(super) session: Rc<Session>,
    /// The names of the table's fields as a Lua array, made once; see `object()`.
    names: std::cell::OnceCell<Table>,
}

/// The names tables of `names_of()`, each with the table it names the fields of, kept in the
/// Lua's app data.
#[derive(Default)]
struct Names(RefCell<Vec<(std::sync::Weak<store::Table>, Table)>>);

/// The names of the fields of `table` as a Lua array, which the Lua keeps from one
/// `LuaTable` of the table to the next, as a request makes one of each.
fn names_of(lua: &Lua, table: &Arc<store::Table>) -> mlua::Result<Table> {
    if lua.app_data_ref::<Names>().is_none() {
        lua.set_app_data(Names::default());
    }
    let kept = lua.app_data_ref::<Names>().expect("set above");
    let mut kept = kept.0.borrow_mut();
    if let Some((_, names)) = kept
        .iter()
        .find(|(named, _)| std::ptr::eq(named.as_ptr(), Arc::as_ptr(table)))
    {
        return Ok(names.clone());
    }
    kept.retain(|(named, _)| named.strong_count() > 0);
    let names = lua.create_sequence_from(table.schema.fields.iter().map(|(name, _)| name.as_str()))?;
    kept.push((Arc::downgrade(table), names.clone()));
    Ok(names)
}

pub(super) fn failed(name: &str) -> impl Fn(anyhow::Error) -> mlua::Error + '_ {
    move |error| mlua::Error::runtime(format!("{name}: {error:#}"))
}

/// Gives `value` once `store` has given its queued commits to its listeners; see
/// `Store::dispatch()`. Each method that writes ends with it.
pub(super) fn dispatched<T>(store: &Store, value: mlua::Result<T>) -> mlua::Result<T> {
    let value = value?;
    store.dispatch().map_err(failed("on_commit"))?;
    Ok(value)
}

/// Fails if `name` is not for a program's reader.
pub(super) fn own_reader(name: &str) -> mlua::Result<()> {
    match name.starts_with(':') {
        true => Err(mlua::Error::runtime(format!(
            "reader: a name that starts with \":\" is hawk's, e.g. \"{}\"",
            store::ARCHIVED
        ))),
        false => Ok(()),
    }
}

/// `shop:reader(name)`; see `reader` in `store::log`.
/// The error of following a mirror as a reader, whose position only the primary can keep.
pub(super) const MIRRORS_NO_READER: &str =
    "follow: the store is a mirror, which keeps no reader's position; follow the primary, or use on_commit()";

struct LuaReader {
    store: Arc<Store>,
    name: String,
    session: Rc<Session>,
}

impl UserData for LuaReader {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `r:follow(function(tx) ... end)`: calls the function with each transaction
        // after the reader's position, then with each later commit, as `on_commit`
        // does. A transaction may come again after the program stops, so the function
        // must be idempotent. With `{ into = olap }`, each is given once, inside a
        // transaction of `olap` that keeps the position, and `tables` names what the
        // first is given; see `followed`.
        methods.add_method("follow", |lua, this, (function, options): (Function, Option<Table>)| {
            super::parts::alone("follow")?;
            let mut into = super::followed::Target::default();
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                let (name, value) = pair?;
                if !into.take(&name, &value)? {
                    return Err(mlua::Error::runtime(format!(
                        "follow: no option is called \"{name}\"; there are into and tables"
                    )));
                }
            }
            into.check()?;
            if this.store.is_mirror() {
                return Err(mlua::Error::runtime(MIRRORS_NO_READER));
            }
            keep(lua, &this.store)?;
            let mut handle = handler(lua, &this.session, Some(this.store.clone()), function);
            if let Some(target) = &into.store {
                let (source, failed) = (this.store.id(), failed("follow"));
                handle = super::followed::handler(handle, target.clone(), this.name.clone(), source);
                match super::followed::position(target, &this.name).map_err(&failed)? {
                    Some(position) => {
                        position.of(&this.name, source).map_err(&failed)?;
                        this.store.seek(&this.name, position.lsn);
                    }
                    None if !into.tables.is_empty() => {
                        let base = this.store.base_transaction(&into.tables).map_err(&failed)?;
                        handle(&base).map_err(&failed)?;
                        this.store.seek(&this.name, base.lsn);
                    }
                    None => {}
                }
            }
            let result = this
                .store
                .follow(&this.name, handle)
                .map_err(|error| match this.store.keeps_log() {
                    true => failed("follow")(error),
                    false => {
                        failed("follow")(error.context("a reader needs a store that keeps its log, e.g. keep = \"7d\""))
                    }
                });
            dispatched(&this.store, result)
        });
        // `r:lsn()`: the LSN of the last transaction the reader has handled, or nil.
        methods.add_method("lsn", |_, this, ()| Ok(this.store.reader(&this.name)));
        // `r:seek(lsn)`: makes `lsn` the reader's position, e.g. that of the base a
        // reader that fell behind the log starts again from.
        methods.add_method("seek", |_, this, lsn: u64| {
            this.store.seek(&this.name, lsn);
            this.store.save().map_err(failed("seek"))
        });
    }
}

/// A store that a Lua holds on to; see `keep()`.
struct Kept(#[allow(dead_code)] Arc<Store>);

impl UserData for Kept {}

/// Keeps `store` open until `lua` ends, as it has a function to call for it. The program may
/// have the store only in a local, which Lua collects.
fn keep(lua: &Lua, store: &Arc<Store>) -> mlua::Result<()> {
    const KEPT: &str = "hawk.kept";
    let kept = match lua.named_registry_value::<Option<Table>>(KEPT)? {
        Some(kept) => kept,
        None => {
            let kept = lua.create_table()?;
            lua.set_named_registry_value(KEPT, &kept)?;
            kept
        }
    };
    kept.raw_set(
        mlua::LightUserData(Arc::as_ptr(store) as *mut std::ffi::c_void),
        Kept(store.clone()),
    )
}

/// The handler that calls `function` with each commit, as `tx_to_lua()` gives it. `store`
/// is the store of the commits, if it is this program's.
pub(super) fn handler(
    lua: &Lua,
    session: &Rc<Session>,
    store: Option<Arc<Store>>,
    function: Function,
) -> store::Handler {
    let own = Bound::new((lua.weak(), session.clone(), store, function));
    Arc::new(move |tx| {
        let own = own.get()?;
        let (lua, session, store, function) = &*own;
        let lua = lua.upgrade();
        let tx = tx_to_lua(&lua, session, store.clone(), tx).map_err(|error| anyhow::anyhow!("{error}"))?;
        function.call::<()>(tx).map_err(|error| anyhow::anyhow!("{error}"))
    })
}

/// The Lua table for a commit: `lsn`, `at`, `tag`, and two methods. `changes` gives an
/// iterator of its changes, of every table or of `{ table = name }`. A change has
/// `table`, `op`, `key`, `before` and `after`, as `shop:log()` gives them. `rows` gives
/// a table's changes as a stream of ledger rows; see `ledger()`.
fn tx_to_lua(lua: &Lua, session: &Rc<Session>, store: Option<Arc<Store>>, tx: &store::log::Tx) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("lsn", tx.lsn)?;
    table.set("at", super::row::to_lua(lua, timestamp(tx.at))?)?;
    table.set("tag", tx.tag.clone())?;
    let changes = lua.create_table()?;
    for change in &tx.changes {
        let row = change_row(change.clone());
        let item = lua.create_table()?;
        for (name, at) in [("table", 3), ("op", 4), ("key", 5), ("before", 6), ("after", 7)] {
            item.set(name, super::row::to_lua(lua, row[at].clone())?)?;
        }
        changes.push(item)?;
    }
    let each = lua.create_function(move |lua, (_, options): (Table, Option<Table>)| {
        let only = match &options {
            Some(options) => options.get::<Option<String>>("table")?,
            None => None,
        };
        let changes = changes.clone();
        let mut at = 0;
        lua.create_function_mut(move |_, ()| loop {
            at += 1;
            let change = changes.get::<Option<Table>>(at)?;
            let Some(change) = change else {
                return Ok(None);
            };
            if only
                .as_ref()
                .is_none_or(|only| change.get::<String>("table").is_ok_and(|table| &table == only))
            {
                return Ok(Some(change));
            }
        })
    })?;
    table.set("changes", each)?;
    let (session, held) = (session.clone(), Rc::new(tx.clone()));
    let rows = lua.create_function(move |_, (_, options): (Table, Option<Table>)| {
        let failed = |error: String| mlua::Error::runtime(format!("rows: {error}"));
        let mut name = None;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            match pair? {
                (option, Value::String(table)) if option == "table" => name = Some(table.to_str()?.to_string()),
                (option, _) if option == "table" => return Err(failed("table is a table's name".into())),
                (option, _) => return Err(failed(format!("no option is called \"{option}\"; there is table"))),
            }
        }
        let name = name.ok_or_else(|| failed("name the table, e.g. tx:rows { table = \"orders\" }".into()))?;
        let columns = store.as_ref().and_then(|store| store.column_table(&name));
        let (fields, rows) = ledger(&held, &name, columns.map(|table| table.fields())).map_err(failed)?;
        let rows = Rc::new(rows);
        let generator: super::plan::Generator = Rc::new(move |give| {
            for row in rows.iter() {
                if !give(row.clone())? {
                    break;
                }
            }
            Ok(())
        });
        Ok(Stream::generated(&session, fields, generator))
    })?;
    table.set("rows", rows)?;
    Ok(table)
}

/// The changes `tx` makes to the table `name` as ledger rows, and their fields: the
/// table's fields, then `sign`. An insert is its new row with `sign = 1`, a delete its
/// old row with `sign = -1`, and an update both, old first. So a sum of `x * sign`
/// over every commit's rows is the sum of `x` over the table. A column table is not
/// among the tables of `tx`, so `columns` gives its fields, if the program has declared
/// it.
///
/// NOTE: a migration logs the table's rows again as inserts, with no deletes of the
/// rows it replaced, so a ledger cannot take it and this is an error.
fn ledger(
    tx: &store::log::Tx,
    name: &str,
    columns: Option<Vec<String>>,
) -> Result<(Vec<String>, Vec<Vec<Field<'static>>>), String> {
    let changed = || tx.changes.iter().filter(|change| change.table == name);
    let row_fields = |row: &Vec<(String, Field<'static>)>| row.iter().map(|(field, _)| field.clone()).collect();
    let mut fields: Vec<String> = match tx.tables.values().find(|entry| entry.name == name) {
        Some(entry) => entry.fields.clone(),
        None if columns.is_some() => columns.unwrap_or_default(),
        None => changed()
            .find_map(|change| {
                change
                    .before
                    .as_ref()
                    .or(change.after.as_ref())
                    .filter(|_| change.of_row())
            })
            .map(row_fields)
            .ok_or_else(|| format!("the store has no table called \"{name}\""))?,
    };
    if fields.iter().any(|field| field == "sign") {
        return Err(format!(
            "the table \"{name}\" has a field called sign, which a ledger row adds"
        ));
    }
    let signed = |row: &Vec<(String, Field<'static>)>, sign: i64| {
        let value = |field: &String| {
            row.iter()
                .find(|(name, _)| name == field)
                .map(|(_, value)| value.clone())
        };
        let mut values: Vec<Field<'static>> = fields.iter().map(|field| value(field).unwrap_or(Field::Null)).collect();
        values.push(Field::Int(sign));
        values
    };
    let unlogged =
        || format!("the store did not log the row a change to \"{name}\" replaced; it needs keep, e.g. keep = \"7d\"");
    let mut rows = Vec::new();
    for change in changed() {
        if change.kind == store::log::Kind::Migrate {
            return Err(format!(
                "the commit migrated \"{name}\", which a ledger cannot follow; use tx:changes()"
            ));
        }
        if !change.of_row() {
            continue;
        }
        if change.kind != store::log::Kind::Insert {
            rows.push(signed(change.before.as_ref().ok_or_else(unlogged)?, -1));
        }
        if let Some(after) = &change.after {
            rows.push(signed(after, 1));
        }
    }
    fields.push("sign".to_string());
    Ok((fields, rows))
}

/// The store's prepared transactions, as `shop:prepared()` gives them.
pub(super) fn prepared_values(store: &Store) -> Vec<Field<'static>> {
    let described = |held: Arc<store::prepared::Prepared>| {
        let tag = held.tag.clone().map_or(Field::Null, |tag| Field::Str(tag.into()));
        let fields = vec![
            ("id".to_string(), Field::Str(held.id.clone().into())),
            ("at".to_string(), timestamp(held.at)),
            ("tag".to_string(), tag),
            ("changes".to_string(), Field::Int(held.ops.len() as i64)),
        ];
        Field::Object(fields.into())
    };
    store.prepared().into_iter().map(described).collect()
}

pub(super) fn prepared_list(lua: &Lua, prepared: Vec<Field<'static>>) -> mlua::Result<Table> {
    let list = lua.create_table()?;
    for held in prepared {
        list.push(super::row::to_lua(lua, held)?)?;
    }
    Ok(list)
}

/// The field for the commit time `at`; see `time` in `store::log`.
pub(super) fn timestamp(at: i64) -> Field<'static> {
    jiff::Timestamp::from_microsecond(at)
        .map(|at| Field::Scalar(crate::scalar::Scalar::Timestamp(at)))
        .unwrap_or(Field::Null)
}

pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>) -> mlua::Result<()> {
    let program = session.clone();
    env.set(
        "store",
        lua.create_function(move |lua, (directory, options): (Option<String>, Option<Table>)| {
            super::parts::began("store");
            let options = match options {
                Some(options) => {
                    store_options(&options).map_err(|error| mlua::Error::runtime(format!("store: {error}")))?
                }
                None => Opened {
                    options: Options::new(Durability::Commit),
                    archive: None,
                    bases: None,
                    given: false,
                },
            };
            opened(lua, &program, directory.as_deref().map(Path::new), options, None)
        })?,
    )?;
    // `archive.to(destination)`: a function that copies the segment it is given into
    // `destination`; see `store::archive::copy_to()`.
    let archive = lua.create_table()?;
    archive.set(
        "to",
        lua.create_function(|lua, destination: String| {
            lua.create_function(move |_, segment: AnyUserData| {
                let segment = segment.borrow::<LuaSegment>()?;
                let disk = store::disk::Real;
                store::archive::copy_to(&destination, &segment.0, &disk).map_err(failed("archive.to"))?;
                Ok(())
            })
        })?,
    )?;
    // `archive.remove(where)`: removes a segment or a base, as `past:needed()` names
    // them; see `store::archive::remove()`.
    archive.set(
        "remove",
        lua.create_function(|_, location: String| {
            store::archive::remove(&location).map_err(failed("archive.remove"))?;
            Ok(())
        })?,
    )?;
    env.set("archive", archive)?;
    // `logs(sources, shop)`: the segments in `sources`, a path or a list of them, and
    // in the log of `shop` if it is given; see `LuaLogs`.
    let read = session.clone();
    env.set(
        "logs",
        lua.create_function(move |_, (sources, live): (Value, Option<AnyUserData>)| {
            let sources: Vec<String> = match sources {
                Value::String(source) => vec![source.to_str()?.to_string()],
                Value::Table(sources) => sources.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                _ => return Err(mlua::Error::runtime("logs: sources are a path or a list of paths")),
            };
            let live = live
                .map(|live| live.borrow::<LuaStore>().map(|live| live.store.clone()))
                .transpose()?;
            let logs = store::archive::Logs::open(&sources, live.as_deref()).map_err(failed("logs"))?;
            Ok(LuaLogs {
                logs: Rc::new(logs),
                session: read.clone(),
            })
        })?,
    )?;
    Ok(())
}

/// A segment that a store gives its archiver: `path`, `store`, `first`, `last`,
/// `first_time`, `last_time`, `size` and `name`; see `store::log::Described`.
struct LuaSegment(store::log::Described);

impl UserData for LuaSegment {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::Index, |lua, this, name: String| {
            let segment = &this.0;
            Ok(match name.as_str() {
                "path" => Value::String(lua.create_string(segment.path.to_string_lossy().as_bytes())?),
                "store" => Value::String(lua.create_string(format!("{:032x}", segment.store))?),
                "first" => Value::Integer(segment.first.0 as i64),
                "last" => Value::Integer(segment.last.0 as i64),
                "first_time" => to_lua(lua, timestamp(segment.first.1))?,
                "last_time" => to_lua(lua, timestamp(segment.last.1))?,
                "size" => Value::Integer(segment.size as i64),
                "name" => Value::String(lua.create_string(segment.name())?),
                _ => Value::Nil,
            })
        });
    }
}

/// The archiver that calls `function` with each segment, as `LuaSegment`.
fn archiver(lua: &Lua, function: Function) -> store::Archiver {
    let own = Bound::new((lua.weak(), function));
    Arc::new(move |segment| {
        let own = own.get()?;
        let (lua, function) = &*own;
        let lua = lua
            .try_upgrade()
            .ok_or_else(|| anyhow::anyhow!("the program has ended"))?;
        let segment = lua
            .create_userdata(LuaSegment(segment.clone()))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        function.call::<()>(segment).map_err(|error| anyhow::anyhow!("{error}"))
    })
}

/// `function` as a `store::Convert`, which gives it a row as a table and takes the row it
/// returns.
fn converter(lua: &Lua, function: Function) -> store::Convert {
    let own = Bound::new((lua.weak(), function));
    Arc::new(move |row| {
        let own = own.get()?;
        let (lua, function) = &*own;
        let lua = lua
            .try_upgrade()
            .ok_or_else(|| anyhow::anyhow!("the program has ended"))?;
        let given = to_lua(&lua, row).map_err(|error| anyhow::anyhow!("{error}"))?;
        let returned: Value = function.call(given).map_err(|error| anyhow::anyhow!("{error}"))?;
        super::row::from_lua(returned, 0)
    })
}

/// `logs(sources)`: the segments that sources hold, read without the store; see
/// `store::archive`.
struct LuaLogs {
    logs: Rc<store::archive::Logs>,
    session: Rc<Session>,
}

impl UserData for LuaLogs {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `past:describe()`: the stores, bases, runs and gaps the sources hold, as text.
        methods.add_method("describe", |_, this, ()| Ok(this.logs.describe()));
        // `past:needed { from = time or lsn }`: `{ needed = where, unneeded = where }`,
        // the bases and segments that a replay to any time from `from` on needs, and
        // the rest; see `Archived::needed()`.
        methods.add_method("needed", |lua, this, options: Table| {
            let from = position(options.get::<Value>("from")?).map_err(failed("needed"))?;
            let (needed, unneeded) = this
                .logs
                .one()
                .and_then(|archived| archived.needed(from))
                .map_err(failed("needed"))?;
            let list = |locations: Vec<String>| lua.create_sequence_from(locations);
            let result = lua.create_table()?;
            result.set("needed", list(needed)?)?;
            result.set("unneeded", list(unneeded)?)?;
            Ok(result)
        });
        // `past:log { from, to, tables }`: the changes, as `shop:log()` gives them.
        methods.add_method("log", |_, this, options: Option<Table>| {
            let (from, to, tables) = log_options(options)?;
            let logs = this.logs.clone();
            let rows: super::plan::Generator = Rc::new(move |give| {
                let mut each = |tx: store::log::Tx| {
                    for change in tx.changes {
                        if tables.as_ref().is_some_and(|tables| !tables.contains(&change.table)) {
                            continue;
                        }
                        if !give(change_row(change))? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                };
                logs.one()?
                    .transactions(from, to, &mut each)
                    .map_err(|error| error.context("log"))
            });
            Ok(Stream::generated(
                &this.session,
                CHANGE.map(str::to_string).to_vec(),
                rows,
            ))
        });
        // `past:at(lsn or time):table(name)`: the rows of the table as they were then,
        // replayed from the first segment, as a stream.
        methods.add_method("at", |_, this, place: Value| {
            Ok(LuaLogsAt {
                logs: this.logs.clone(),
                position: position(place).map_err(failed("at"))?,
                session: this.session.clone(),
            })
        });
        // `past:history(name)`: every version of every row of the table, with
        // `valid_from` and `valid_to`, as a stream; see `Archived::history()`.
        methods.add_method("history", |_, this, name: String| {
            let mut fields = this
                .logs
                .one()
                .and_then(|archived| archived.table(&name))
                .map_err(failed("history"))?
                .fields;
            fields.extend(["valid_from".to_string(), "valid_to".to_string()]);
            let logs = this.logs.clone();
            let rows: super::plan::Generator = Rc::new(move |give| {
                logs.one()?
                    .history(&name, give)
                    .map_err(|error| error.context("history"))
            });
            Ok(Stream::generated(&this.session, fields, rows))
        });
    }
}

/// `past:at(position)`, whose `table(name)` gives the table's rows then.
struct LuaLogsAt {
    logs: Rc<store::archive::Logs>,
    position: store::Position,
    session: Rc<Session>,
}

impl UserData for LuaLogsAt {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("table", |_, this, name: String| {
            let fields = this
                .logs
                .one()
                .and_then(|archived| archived.table(&name))
                .map_err(failed("at"))?
                .fields;
            let (logs, position) = (this.logs.clone(), this.position);
            let rows: super::plan::Generator = Rc::new(move |give| {
                logs.one()?
                    .at(position, &name, give)
                    .map_err(|error| error.context("at"))
            });
            Ok(Stream::generated(&this.session, fields, rows))
        });
    }
}

/// The fields of the rows that `shop:log()` gives; see `change_row()`.
const CHANGE: [&str; 8] = ["lsn", "at", "tag", "table", "op", "key", "before", "after"];

/// The `from`, `to` and `tables` options of `shop:log()` and `past:log()`.
#[allow(clippy::type_complexity)]
fn log_options(
    options: Option<Table>,
) -> mlua::Result<(Option<store::Position>, Option<store::Position>, Option<Vec<String>>)> {
    let (mut from, mut to, mut tables) = (None, None, None);
    for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
        let (name, value) = pair?;
        match name.as_str() {
            "from" => from = Some(position(value).map_err(failed("log"))?),
            "to" => to = Some(position(value).map_err(failed("log"))?),
            "tables" => {
                let Value::Table(names) = value else {
                    return Err(mlua::Error::runtime("log: tables is a list of names"));
                };
                tables = Some(names.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?);
            }
            name => return Err(mlua::Error::runtime(format!("log: no option is called \"{name}\""))),
        }
    }
    Ok((from, to, tables))
}

/// Opens the store in `directory`, or one in memory, with what `store_options()` read.
pub(super) fn opened(
    lua: &Lua,
    session: &Rc<Session>,
    directory: Option<&Path>,
    options: Opened,
    mirroring: Option<Arc<Mirroring>>,
) -> mlua::Result<LuaStore> {
    let Opened {
        options,
        archive,
        bases,
        given,
    } = options;
    let on_disk = directory.is_some_and(|directory| !shared::is_memory(directory));
    if archive.is_some() {
        super::parts::alone("archive")?;
    }
    if bases.is_some() {
        super::parts::alone("bases")?;
    }
    if archive.is_some() && !on_disk {
        return Err(mlua::Error::runtime("store: archive is for a store on disk"));
    }
    if options.confirm.count > 0 && (!on_disk || options.read_only) {
        return Err(mlua::Error::runtime(
            "store: mirrors confirm the commits of a store on disk",
        ));
    }
    let store = super::mirror::open(directory, options, given).map_err(failed("store"))?;
    if let Some(function) = archive {
        keep(lua, &store)?;
        store.set_archiver(archiver(lua, function));
        store.dispatch().map_err(failed("store"))?;
    }
    if let Some((when, destination, catch_up)) = bases {
        let weak = Arc::downgrade(&store);
        let run: store::schedule::Run = Arc::new(move || {
            let store = weak.upgrade().ok_or_else(|| anyhow::anyhow!("the store is closed"))?;
            store::base::write(&store, &destination).map(|_| ())
        });
        keep(lua, &store)?;
        store::schedule::watch(&store);
        store.schedule(":base", when, catch_up, run).map_err(failed("store"))?;
    }
    Ok(LuaStore {
        store,
        session: session.clone(),
        views: RefCell::default(),
        mirroring,
    })
}

/// The options of `store(directory, options)`:
/// - `sync = "commit" | "none"`, whether a commit waits for the log to reach the disk,
/// - `keep = "30d"`, how long the log keeps records a checkpoint holds,
/// - `segment = "64MB" | "1d"`, when a segment of the log is closed, by size or by age,
/// - `clock = { ahead = "1h" | "any" }`, how far the last commit's time may be ahead of
///   the clock as the store opens,
/// - `log = false`, which leaves a store in memory without a log,
/// - `read_only = true`, which opens a store that another process may be writing; see
///   `Store::open_on()`,
/// - `archive = function(segment) ... end`, which the store gives each segment of its
///   log once it closes, e.g. `archive.to("/backups/shop")`; see `Store::archive()`,
/// - `bases = { every = "30d", to = "/backups/bases", catch_up = true }`, a schedule
///   that writes a base; see `store::base` and `store::schedule`,
/// - `mirrors = { confirm = 1, at = "disk", timeout = "5s" }`, how many mirrors must have a
///   commit on disk, or with `at = "applied"` also show it, before its caller is told; see
///   `store::mirror`.
pub(super) fn store_options(table: &Table) -> Result<Opened, String> {
    let mut options = Options::new(Durability::Commit);
    let (mut archive, mut bases) = (None, None);
    let given = !table.is_empty();
    for pair in table.pairs::<String, Value>() {
        let (name, value) = pair.map_err(|error| error.to_string())?;
        let text = match &value {
            Value::String(text) => Some(text.to_string_lossy()),
            _ => None,
        };
        match (name.as_str(), text.as_deref()) {
            ("sync", Some("commit")) => options.sync = Durability::Commit,
            ("sync", Some("none")) => options.sync = Durability::None,
            ("sync", _) => return Err("\"sync\" is \"commit\" or \"none\"".to_string()),
            ("read_only", _) => {
                let Value::Boolean(read_only) = value else {
                    return Err("\"read_only\" is true or false".to_string());
                };
                options.read_only = read_only;
            }
            ("log", _) => {
                let Value::Boolean(logged) = value else {
                    return Err("\"log\" is true or false".to_string());
                };
                options.logged = logged;
            }
            ("keep", Some(text)) => options.log.keep = Some(duration(text)?),
            ("keep", _) => return Err("\"keep\" is a duration, e.g. \"30d\"".to_string()),
            ("segment", Some(text)) => {
                options.log.segment = match bytes(text) {
                    Some(bytes) => Segment::Bytes(bytes),
                    None => Segment::Period(duration(text)?),
                }
            }
            ("checkpoint", Some(text)) => match bytes(text) {
                Some(bytes) if bytes > 0 => options.log.checkpoint = bytes,
                _ => return Err("\"checkpoint\" is a size, e.g. \"1GB\"".to_string()),
            },
            ("checkpoint", _) => return Err("\"checkpoint\" is a size, e.g. \"1GB\"".to_string()),
            ("segment", _) => {
                return Err("\"segment\" is a size, e.g. \"64MB\", or a duration, e.g. \"1d\"".to_string())
            }
            ("clock", _) => {
                let Value::Table(clock) = &value else {
                    return Err("\"clock\" is a table, e.g. { ahead = \"1h\" }".to_string());
                };
                for pair in clock.pairs::<String, Value>() {
                    let (name, value) = pair.map_err(|error| error.to_string())?;
                    let text = match &value {
                        Value::String(text) => text.to_string_lossy(),
                        _ => String::new(),
                    };
                    match (name.as_str(), text.as_str()) {
                        ("ahead", "any") => options.ahead = None,
                        ("ahead", text) if !text.is_empty() => options.ahead = Some(duration(text)?),
                        _ => return Err("\"clock\" takes ahead = a duration, e.g. \"1h\", or \"any\"".to_string()),
                    }
                }
            }
            ("bases", _) => {
                let Value::Table(table) = &value else {
                    return Err("\"bases\" is a table, e.g. { every = \"30d\", to = \"/backups/bases\" }".to_string());
                };
                let text = |name: &str| table.get::<Option<String>>(name).map_err(|error| error.to_string());
                let (Some(every), Some(to)) = (text("every")?, text("to")?) else {
                    return Err("\"bases\" needs every, e.g. \"30d\", and to, a directory".to_string());
                };
                let when =
                    store::schedule::When::parse(&every, duration).map_err(|error| format!("bases: {error:#}"))?;
                let catch_up = table
                    .get::<Option<bool>>("catch_up")
                    .map_err(|error| error.to_string())?;
                bases = Some((when, to, catch_up.unwrap_or(false)));
            }
            ("mirrors", _) => options.confirm = confirm(&value)?,
            ("archive", _) => {
                let Value::Function(function) = value else {
                    return Err("\"archive\" is a function, e.g. archive.to(\"/backups/shop\")".to_string());
                };
                archive = Some(function);
            }
            (name, _) => return Err(format!("no option is called \"{name}\"")),
        }
    }
    if options.confirm.count > 0 && options.log.keep.is_none() {
        return Err("mirrors need keep, e.g. keep = \"1d\", as they copy the log".to_string());
    }
    if archive.is_some() {
        if options.read_only {
            return Err("a store open read-only does not archive its log; the process that writes it does".to_string());
        }
        if options.log.keep.is_none() {
            return Err(
                "archive needs keep, e.g. keep = \"0s\", which drops each segment once it is archived".to_string(),
            );
        }
        options.log.archive = true;
    }
    Ok(Opened {
        options,
        archive,
        given,
        bases,
    })
}

/// The `mirrors` of `store_options()`.
fn confirm(value: &Value) -> Result<Confirm, String> {
    let invalid =
        || "\"mirrors\" is a table, e.g. { confirm = 1, at = \"disk\" or \"applied\", timeout = \"5s\" }".to_string();
    let Value::Table(table) = value else {
        return Err(invalid());
    };
    let mut confirm = Confirm::default();
    for pair in table.pairs::<String, Value>() {
        let (name, value) = pair.map_err(|error| error.to_string())?;
        let text = match &value {
            Value::String(text) => text.to_string_lossy(),
            _ => String::new(),
        };
        match (name.as_str(), &value, text.as_str()) {
            ("confirm", Value::Integer(count), _) if (0..=64).contains(count) => confirm.count = *count as usize,
            ("at", _, "disk") => confirm.applied = false,
            ("at", _, "applied") => confirm.applied = true,
            ("timeout", Value::String(_), text) => {
                confirm.timeout = crate::server::interval(text).map_err(|error| error.to_string())?
            }
            _ => return Err(invalid()),
        }
    }
    Ok(confirm)
}

/// What `store_options()` reads.
pub(super) struct Opened {
    pub(super) options: Options,
    archive: Option<Function>,
    /// When to write a base, where, and whether a missed one is written at open.
    bases: Option<(store::schedule::When, String, bool)>,
    /// Whether the program gave any.
    given: bool,
}

/// The place in the log that `value` names: an LSN, or a time such as
/// `"2026-12-17T10:00:00Z"` or a timestamp.
fn position(value: Value) -> anyhow::Result<store::Position> {
    match value {
        Value::Integer(lsn) if lsn >= 0 => return Ok(store::Position::Lsn(lsn as u64)),
        Value::Number(lsn) if lsn >= 0.0 && lsn.fract() == 0.0 => return Ok(store::Position::Lsn(lsn as u64)),
        _ => {}
    }
    let field = super::row::from_lua(value, 0)?;
    match crate::temporal::convert(crate::scalar::Kind::Timestamp, &field)? {
        Some(crate::scalar::Scalar::Timestamp(at)) => Ok(store::Position::Time(at.as_microsecond())),
        _ => anyhow::bail!("a place in the log is an LSN or a time, e.g. \"2026-12-17T10:00:00Z\""),
    }
}

/// The row that `shop:log()` gives for `change`.
fn change_row(change: store::log::Change) -> Vec<Field<'static>> {
    let object = |fields: Vec<(String, Field<'static>)>| Field::Object(fields.into());
    let text = |text: String| Field::Str(text.into());
    vec![
        Field::Int(change.lsn as i64),
        timestamp(change.at),
        change.tag.map(text).unwrap_or(Field::Null),
        text(change.table),
        text(change.kind.name().to_string()),
        object(change.key),
        change.before.map(object).unwrap_or(Field::Null),
        change.after.map(object).unwrap_or(Field::Null),
    ]
}

/// The microseconds of a duration such as `"30d"`, `"1h 30m"` or `"500ms"`, whose
/// units are `w`, `d`, `h`, `m`, `s` and `ms`.
pub(super) fn duration(text: &str) -> Result<i64, String> {
    let invalid = || format!("{text:?} is not a duration, e.g. \"30d\" or \"1h 30m\"");
    let mut total: i64 = 0;
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err(invalid());
    }
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let number: i64 = rest[..digits].parse().map_err(|_| invalid())?;
        rest = &rest[digits..];
        let unit = rest
            .find(|c: char| c.is_ascii_digit() || c == ' ')
            .unwrap_or(rest.len());
        let scale: i64 = match &rest[..unit] {
            "w" => 604_800_000_000,
            "d" => 86_400_000_000,
            "h" => 3_600_000_000,
            "m" => 60_000_000,
            "s" => 1_000_000,
            "ms" => 1_000,
            _ => return Err(invalid()),
        };
        total = number
            .checked_mul(scale)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(invalid)?;
        rest = rest[unit..].trim_start();
    }
    Ok(total)
}

/// The bytes of a size such as `"64MB"`, `"512KB"` or `"1GB"`, or `None` if `text` is
/// not one.
fn bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let number: u64 = text[..digits].parse().ok()?;
    let scale: u64 = match text[digits..].trim() {
        "B" => 1,
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        _ => return None,
    };
    number.checked_mul(scale)
}

impl UserData for LuaStore {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `shop:table(name, schema, options)`: the table `name`, whose rows fit `schema`.
        // `{ engine = "columns", order = "ts" }` makes it a column table, whose rows are
        // appended, ordered by `ts`; see `store::columns`. `{ partition = "customer" }` divides
        // the rows by that field; see `store::parts`. `{ migrate = true }` converts
        // the stored rows to a schema they do not fit; see `Store::declare()`.
        methods.add_method(
            "table",
            |lua, this, (name, schema, options): (String, AnyUserData, Option<Table>)| {
                let schema = super::schema::schema_of(&schema)
                    .ok_or_else(|| mlua::Error::runtime("table: expected a schema, as schema() makes"))?;
                let (mut columns, mut order, mut migrate, mut partition) = (false, None, false, None);
                let (mut version, mut up, mut down, mut dropped) = (1, None, None, Vec::new());
                let mut prints = Vec::new();
                let (mut reference, mut seed): (Option<Table>, Option<Table>) = (None, None);
                for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                    match pair? {
                        (name, Value::String(engine)) if name == "engine" => match &*engine.to_str()? {
                            "rows" => columns = false,
                            "columns" => columns = true,
                            other => {
                                return Err(mlua::Error::runtime(format!(
                                    "table: engine is \"rows\" or \"columns\", not \"{other}\""
                                )))
                            }
                        },
                        (name, Value::String(field)) if name == "order" => order = Some(field.to_str()?.to_string()),
                        (name, Value::Boolean(on)) if name == "migrate" => migrate = on,
                        (name, Value::Integer(number)) if name == "version" && number >= 1 => version = number as u32,
                        (name, _) if name == "version" => {
                            return Err(mlua::Error::runtime("table: version is a whole number from 1"))
                        }
                        (name, Value::Function(function)) if name == "up" || name == "down" => {
                            prints.push((format!("the function {name}"), super::fingerprint::of(lua, &function)));
                            let converter = Some(converter(lua, function));
                            match name.as_str() {
                                "up" => up = converter,
                                _ => down = converter,
                            }
                        }
                        (name, _) if name == "up" || name == "down" => {
                            return Err(mlua::Error::runtime(format!(
                                "table: {name} is a function of a row"
                            )))
                        }
                        (name, Value::String(field)) if name == "partition" => {
                            partition = Some(field.to_str()?.to_string())
                        }
                        (name, _) if name == "partition" => {
                            return Err(mlua::Error::runtime("table: partition is the name of a field"))
                        }
                        (name, Value::Table(names)) if name == "drop" => {
                            dropped = names.sequence_values::<String>().collect::<mlua::Result<_>>()?
                        }
                        (name, Value::Table(rows)) if name == "rows" => reference = Some(rows),
                        (name, Value::Table(rows)) if name == "seed" => seed = Some(rows),
                        (name, _) if name == "rows" || name == "seed" => {
                            return Err(mlua::Error::runtime(format!("table: {name} is a list of rows")))
                        }
                        (name, _) if name == "migrate" => {
                            return Err(mlua::Error::runtime("table: migrate is true or false"))
                        }
                        (name, _) if name == "engine" || name == "order" => {
                            return Err(mlua::Error::runtime(format!("table: {name} is a name")))
                        }
                        (name, _) => return Err(mlua::Error::runtime(format!("table: no option is called \"{name}\""))),
                    }
                }
                if reference.is_some() && seed.is_some() {
                    return Err(mlua::Error::runtime(
                        "table: rows are the table's rows on every run, and seed its rows when it is made, so a table has one or the other",
                    ));
                }
                if columns && (reference.is_some() || seed.is_some()) {
                    return Err(mlua::Error::runtime("table: rows and seed are for a table of rows"));
                }
                let schema = match partition {
                    Some(_) if columns => {
                        return Err(mlua::Error::runtime("table: partition is for a table of rows"));
                    }
                    Some(field) => Arc::new(Schema {
                        partition: Some(Partition { field, count: 0 }),
                        ..(*schema).clone()
                    }),
                    None => schema,
                };
                if store::hidden(&name) {
                    return Err(mlua::Error::runtime("table: a name that starts with \":\" is hawk's"));
                }
                let stored = match version {
                    1 => name.clone(),
                    version => format!("{name}@{version}"),
                };
                // The table may be seeded, which is a part of declaring it.
                let _turn = this.store.turn().map_err(failed("table"))?;
                let made = !this.store.holds(&stored);
                if columns {
                    let table = this
                        .store
                        .columns(&name, schema, order.as_deref())
                        .map_err(failed("table"))?;
                    let columns = LuaColumns {
                        store: this.store.clone(),
                        table,
                        session: this.session.clone(),
                    };
                    dispatched(&this.store, Ok(()))?;
                    return lua.create_userdata(columns).map(Value::UserData);
                }
                if order.is_some() {
                    return Err(mlua::Error::runtime(
                        "table: order is for a column table, which engine = \"columns\" makes; a table of rows is in key order",
                    ));
                }
                let declared = match version {
                    1 if up.is_none() && down.is_none() && dropped.is_empty() => this.store.declare(&name, schema, migrate),
                    _ => this
                        .store
                        .version(&name, schema, version, up, down, &dropped, migrate, &prints),
                }
                .map_err(failed("table"));
                let table = dispatched(&this.store, declared)?;
                let table = LuaTable::new(&this.store, table, &this.session);
                let given = |rows: Table| -> mlua::Result<Vec<Row>> {
                    rows.sequence_values::<Value>().map(|row| table.row(row?, None)).collect()
                };
                // A mirror has the rows that its primary's program gave.
                let (reference, made) = match this.store.is_mirror() {
                    true => (None, false),
                    false => (reference, made),
                };
                if let Some(rows) = reference {
                    let rows = given(rows)?;
                    let changed = this.store.reference(&table.table, rows).map_err(failed("table"));
                    dispatched(&this.store, changed)?;
                }
                if let (Some(rows), true) = (seed, made) {
                    let rows = given(rows)?;
                    let seeded = this
                        .store
                        .transaction(|| {
                            for row in rows {
                                this.store.put(&table.table, row, Put::Insert)?;
                            }
                            Ok(())
                        })
                        .map_err(failed("table"));
                    dispatched(&this.store, seeded)?;
                }
                lua.create_userdata(table).map(Value::UserData)
            },
        );
        // `shop:view(name, fn)` declares a view, and `shop:view(name)` gives the one
        // declared; see `LuaView`.
        methods.add_method("view", |lua, this, (name, function): (String, Option<Function>)| {
            let Some(function) = function else {
                return match this.views.borrow().get(&name) {
                    Some(view) => Ok(Value::UserData(view.clone())),
                    None => Err(mlua::Error::runtime(format!("view: no view is called {name}"))),
                };
            };
            if this.views.borrow().contains_key(&name) || this.store.holds(&name) {
                return Err(mlua::Error::runtime(format!(
                    "view: {name} is a view or a table already"
                )));
            }
            let view = lua.create_userdata(LuaView {
                name: name.clone(),
                function,
            })?;
            this.views.borrow_mut().insert(name, view.clone());
            Ok(Value::UserData(view))
        });
        // `shop:once(name, fn)`: calls `fn` as one transaction unless the store has run
        // `name` before, and gives whether it ran; see `Store::once()`.
        methods.add_method("once", |_, this, (name, body): (String, Function)| {
            if this.store.is_mirror() {
                return Ok(false);
            }
            let ran = this
                .store
                .once(&name, || {
                    body.call::<()>(()).map_err(|error| anyhow::anyhow!("{error}"))
                })
                .map_err(failed("once"));
            dispatched(&this.store, ran)
        });
        // `shop:repartition(64)`: the number of partitions of the divided tables declared from
        // now on; see `Store::repartition()`.
        methods.add_method("repartition", |_, this, count: usize| {
            this.store.repartition(count).map_err(failed("repartition"))
        });
        // `shop:upgrade("people")`: upgrades the lowest version of `people` declared, as
        // `v1:upgrade()` does, until only the newest is left; see
        // `Store::upgrade_family()`.
        methods.add_method("upgrade", |_, this, name: String| {
            let moved = this.store.upgrade_family(&name).map_err(failed(&name));
            dispatched(&this.store, moved)
        });
        // `shop:transaction(fn, { tag = "checkout", confirm = 0 })`: calls `fn`, whose writes
        // are one commit if it returns and are undone if it fails. Gives what `fn` gives. The
        // tag names the commit in the log, and `confirm` is how many mirrors confirm it, in
        // place of what the store's `mirrors` option says. `partitions = { "ann" }` and
        // `tables = { rates }` take the turns of the rows with those values in the field that
        // divides their table, and of tables to write, before `fn` runs; see `store::portions`.
        methods.add_method("transaction", |_, this, (body, options): (Function, Option<Table>)| {
            let (mut tag, mut confirm) = (None, None);
            let (mut partitions, mut tables) = (Vec::new(), Vec::new());
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                match pair? {
                    (name, Value::Table(values)) if name == "partitions" => {
                        let values = values.sequence_values::<Value>().map(|value| {
                            from_lua(value?, 1).map_err(|error| mlua::Error::runtime(format!("transaction: {error}")))
                        });
                        partitions = values.collect::<mlua::Result<_>>()?;
                    }
                    (name, _) if name == "partitions" => {
                        return Err(mlua::Error::runtime(
                            "transaction: partitions is a list of values, e.g. { \"ann\", \"bob\" }",
                        ))
                    }
                    (name, Value::Table(list)) if name == "tables" => {
                        for table in list.sequence_values::<mlua::UserDataRef<LuaTable>>() {
                            let table = table.ok().filter(|table| table.store.is(&this.store));
                            let table = table.ok_or_else(|| {
                                mlua::Error::runtime("transaction: tables is a list of tables of rows of the store")
                            })?;
                            tables.push(table.table.clone());
                        }
                    }
                    (name, _) if name == "tables" => {
                        return Err(mlua::Error::runtime(
                            "transaction: tables is a list of tables of rows of the store",
                        ))
                    }
                    (name, Value::String(text)) if name == "tag" => tag = Some(text.to_str()?.to_string()),
                    (name, _) if name == "tag" => return Err(mlua::Error::runtime("transaction: tag is a name")),
                    (name, Value::Integer(count)) if name == "confirm" && (0..=64).contains(&count) => {
                        confirm = Some(count as usize)
                    }
                    (name, _) if name == "confirm" => {
                        return Err(mlua::Error::runtime("transaction: confirm is a number of mirrors"))
                    }
                    (name, _) => {
                        return Err(mlua::Error::runtime(format!(
                            "transaction: no option is called \"{name}\""
                        )))
                    }
                }
            }
            let raised = RefCell::new(None);
            let result = this.store.transaction_confirmed(confirm, || {
                if let Some(tag) = &tag {
                    this.store.tag(tag)?;
                }
                if !partitions.is_empty() || !tables.is_empty() {
                    this.store.touch_first(&partitions, &tables)?;
                }
                body.call::<MultiValue>(()).map_err(|error| {
                    *raised.borrow_mut() = Some(error);
                    anyhow::anyhow!("the transaction failed")
                })
            });
            let result = match (result, raised.into_inner()) {
                (Ok(values), _) => Ok(values),
                (Err(_), Some(error)) => Err(error),
                (Err(error), None) => Err(failed("transaction")(error)),
            };
            dispatched(&this.store, result)
        });
        // `shop:prepare(id, fn, ...)`: calls `fn` with what follows it, as a transaction that
        // is not seen until `shop:commit(id)`, and gives what it gives; see
        // `store::prepared`. `shop:rollback(id)` drops it. Those two give whether there was
        // one.
        methods.add_method(
            "prepare",
            |_, this, (id, body, rest): (String, Function, MultiValue)| {
                let raised = RefCell::new(None);
                let result = this.store.prepare(&id, || {
                    body.call::<MultiValue>(rest).map_err(|error| {
                        *raised.borrow_mut() = Some(error);
                        anyhow::anyhow!("the transaction failed")
                    })
                });
                match (result, raised.into_inner()) {
                    (Ok(values), _) => Ok(values),
                    (Err(_), Some(error)) => Err(error),
                    (Err(error), None) => Err(failed("prepare")(error)),
                }
            },
        );
        methods.add_method("commit", |_, this, id: String| {
            let committed = this.store.commit_prepared(&id).map_err(failed("commit"));
            dispatched(&this.store, committed)
        });
        methods.add_method("rollback", |_, this, id: String| {
            this.store.rollback_prepared(&id).map_err(failed("rollback"))
        });
        // `shop:prepared()`: a list of the transactions that are prepared, each with its `id`,
        // the time `at` which it was, its `tag` and how many rows it writes as `changes`.
        methods.add_method("prepared", |lua, this, ()| {
            prepared_list(lua, prepared_values(&this.store))
        });
        // `shop:log { from = 1042, to = "2026-12-17T10:00Z", tables = { "orders" } }`:
        // the changes the log holds from `from` to `to`, both included, each an LSN or a
        // time, as a stream of rows: `lsn`, `at`, `tag`, `table`, `op`, `key`, `before`
        // and `after`; see `store::log::Change`. The log is read when the stream runs.
        methods.add_method("log", |_, this, options: Option<Table>| {
            let (from, to, tables) = log_options(options)?;
            let store = this.store.clone();
            let rows: super::plan::Generator = Rc::new(move |give| {
                let mut each = |change: store::log::Change| {
                    if tables.as_ref().is_some_and(|tables| !tables.contains(&change.table)) {
                        return Ok(true);
                    }
                    give(change_row(change))
                };
                store.changes(from, to, &mut each).map_err(|error| error.context("log"))
            });
            Ok(Stream::generated(
                &this.session,
                CHANGE.map(str::to_string).to_vec(),
                rows,
            ))
        });
        // `shop:base(dir)`: writes a base of the store's declared tables as they are now
        // into `dir`, and gives its path; see `store::base`.
        methods.add_method("base", |_, this, destination: String| {
            let path = store::base::write(&this.store, &destination).map_err(failed("base"))?;
            Ok(path)
        });
        // `shop:schedule(name, when, fn, { catch_up = true })`: runs `fn` whenever `when`
        // is due, an interval such as "1d" or a cron expression such as "0 2 * * *",
        // while a program has the store open; see `store::schedule`.
        methods.add_method(
            "schedule",
            |lua, this, (name, when, function, options): (String, String, Function, Option<Table>)| {
                super::parts::alone("schedule")?;
                if name.starts_with(':') {
                    return Err(mlua::Error::runtime(
                        "schedule: a name that starts with \":\" is hawk's",
                    ));
                }
                let when = store::schedule::When::parse(&when, duration).map_err(failed("schedule"))?;
                let catch_up = match &options {
                    Some(options) => options.get::<Option<bool>>("catch_up")?.unwrap_or(false),
                    None => false,
                };
                let function = Bound::new(function);
                let run: store::schedule::Run = Arc::new(move || {
                    let function = function.get()?;
                    function.call::<()>(()).map_err(|error| anyhow::anyhow!("{error}"))
                });
                keep(lua, &this.store)?;
                store::schedule::watch(&this.store);
                let result = this
                    .store
                    .schedule(&name, when, catch_up, run)
                    .map_err(failed("schedule"));
                dispatched(&this.store, result)
            },
        );
        // `shop:archive()`: closes the open segment of the log and gives each segment
        // that is not archived to the store's archive; see `Store::archive()`.
        methods.add_method("archive", |_, this, ()| {
            this.store.archive(true).map_err(failed("archive"))
        });
        // `shop:on_commit(function(tx) ... end)`: calls the function with each later
        // commit that changes a row, once the write that made it returns, except those
        // the function makes. A commit has stood by then, so a function that fails
        // does not undo it.
        methods.add_method("on_commit", |lua, this, function: Function| {
            super::parts::alone("on_commit")?;
            keep(lua, &this.store)?;
            this.store
                .on_commit(handler(lua, &this.session, Some(this.store.clone()), function));
            Ok(())
        });
        // `shop:readers()`: a list of the program's readers, each with its `name`, the `lsn`
        // it has handled, how far that is behind as `lag`, and whether it is `following`.
        methods.add_method("readers", |lua, this, ()| {
            let list = lua.create_table()?;
            for (name, lsn, following) in this.store.followers() {
                let reader = lua.create_table()?;
                reader.set("name", name)?;
                reader.set("lsn", lsn)?;
                reader.set("lag", lsn.map(|lsn| this.store.lsn().saturating_sub(lsn)))?;
                reader.set("following", following)?;
                list.push(reader)?;
            }
            Ok(list)
        });
        // `olap:positions()`: what followers with `{ into = olap }` have applied, each
        // with the `reader`, the id of the `store` it follows, the `lsn` of the last
        // transaction it applied, and the time `at` which that was committed.
        methods.add_method("positions", |lua, this, ()| {
            let positions = super::followed::positions(&this.store).map_err(failed("positions"))?;
            prepared_list(lua, positions)
        });
        // `shop:status()` and `shop:mirrors()`; see `mirror::status()` and
        // `mirror::mirrors()`.
        methods.add_method("status", |lua, this, ()| super::mirror::status(lua, this));
        methods.add_method("mirrors", |lua, this, ()| super::mirror::mirrors(lua, &this.store));
        // `shop:promote { others = { "hawk://c:7070/shop" } }`: makes this mirror the primary,
        // and gives its term; see `wire::mirror::promote()`.
        methods.add_method("promote", |_, this, options: Option<Table>| {
            let (others, force) = super::mirror::promotion(options)?;
            let token = this.mirroring.as_ref().map_or("", |mirroring| &mirroring.homes.token);
            crate::wire::mirror::promote(&this.store, &others, token, force).map_err(failed("promote"))
        });
        // `shop:reader(name)`: the reader `name`, whose position the store keeps; see
        // `LuaReader`.
        methods.add_method("reader", |_, this, name: String| {
            own_reader(&name)?;
            Ok(LuaReader {
                store: this.store.clone(),
                name,
                session: this.session.clone(),
            })
        });
        // `shop:lsn()`: the LSN of the last commit.
        methods.add_method("lsn", |_, this, ()| {
            this.store.refresh();
            Ok(this.store.viewed())
        });
        methods.add_method("checkpoint", |_, this, ()| {
            this.store.checkpoint().map_err(failed("checkpoint"))
        });
    }
}

/// A column table of a store, as `shop:table(name, schema, { engine = "columns" })`
/// gives it.
pub(super) struct LuaColumns {
    store: Arc<Store>,
    table: Arc<store::columns::Appended>,
    session: Rc<Session>,
}

impl LuaColumns {
    pub fn new(store: &Arc<Store>, table: Arc<store::columns::Appended>, session: &Rc<Session>) -> LuaColumns {
        LuaColumns {
            store: store.clone(),
            table,
            session: session.clone(),
        }
    }

    fn fitting(&self) -> Fitting<'_> {
        Fitting {
            name: &self.table.name,
            schema: &self.table.schema,
        }
    }

    /// `t:append(rows)` and `t:upsert(rows)`; see `add_methods()`.
    fn append(&self, rows: Value, upsert: bool) -> mlua::Result<usize> {
        let fitting = self.fitting();
        let refused = |error: anyhow::Error| mlua::Error::runtime(format!("{error:#}"));
        let mut adding = self.table.adding();
        match rows {
            Value::Table(list) if list.raw_len() > 0 => {
                for row in list.sequence_values::<Value>() {
                    adding.push(fitting.row(row?, None)?).map_err(refused)?;
                }
            }
            Value::Table(row) => adding.push(fitting.lua_row(&row, None)?).map_err(refused)?,
            rows => {
                let table = self.table.clone();
                let shared = Rc::new(RefCell::new(adding));
                let to = shared.clone();
                each_present(rows, move |row| {
                    let fitting = Fitting {
                        name: &table.name,
                        schema: &table.schema,
                    };
                    let row = fitting.filled(row, None)?;
                    to.borrow_mut().push(row).map_err(refused)
                })?;
                adding = shared.replace(self.table.adding());
            }
        }
        let count = adding.count();
        let written = match upsert {
            true => self.store.upsert_columns(adding),
            false => self.store.append(adding),
        };
        dispatched(&self.store, written.map(|()| count).map_err(refused))
    }

    /// The key that `value` gives: the value of a key of one field, or a table of the
    /// key's fields, each converted to its field's type.
    fn key(&self, value: Value) -> mlua::Result<Vec<u8>> {
        let (name, schema) = (&self.table.name, &self.table.schema);
        let fail = |message: String| mlua::Error::runtime(format!("{name}: {message}"));
        let given = |value: Value| from_lua(value, 1).map_err(|error| fail(error.to_string()));
        let values = match value {
            Value::Table(fields)
                if schema
                    .key
                    .iter()
                    .all(|key| fields.contains_key(key.as_str()).unwrap_or(false)) =>
            {
                let field = |key: &String| given(fields.raw_get::<Value>(key.as_str())?);
                schema.key.iter().map(field).collect::<mlua::Result<Vec<_>>>()?
            }
            value if schema.key.len() == 1 => vec![given(value)?],
            _ => {
                return Err(fail(format!(
                    "a key is a table of its fields, {}",
                    schema.key.join(" and ")
                )))
            }
        };
        let mut converted = Vec::with_capacity(values.len());
        for (key, value) in schema.key.iter().zip(values) {
            let (_, kind) = schema
                .fields
                .iter()
                .find(|(field, _)| field == key)
                .expect("a key names fields");
            converted.push(kind.converted(value).map_err(|error| fail(format!("{key}: {error}")))?);
        }
        self.table
            .key_bytes(&converted)
            .map_err(|error| fail(format!("{error:#}")))
    }
}

impl UserData for LuaColumns {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `t:append(rows)`: adds a row, a list of rows or a stream's rows after those
        // there are, all or none, and gives how many.
        methods.add_method("append", |_, this, rows: Value| this.append(rows, false));
        // `t:upsert(rows)`: in a table with a key, adds rows as `append()` does, each in
        // place of the row with its key if there is one, and gives how many.
        methods.add_method("upsert", |_, this, rows: Value| this.append(rows, true));
        // `t:delete(key)` and `t:delete { key, ... }`: in a table with a key, deletes the rows
        // with those keys, and gives how many there were. A key of more than one field is
        // a table of them, e.g. `{ day = d, sku = "pen" }`.
        methods.add_method("delete", |_, this, keys: Value| {
            let keys = match keys {
                Value::Table(list) if list.raw_len() > 0 => list
                    .sequence_values::<Value>()
                    .map(|key| this.key(key?))
                    .collect::<mlua::Result<Vec<_>>>()?,
                key => vec![this.key(key)?],
            };
            let deleted = this.store.delete_columns(&this.table, keys);
            dispatched(
                &this.store,
                deleted.map_err(|error| mlua::Error::runtime(format!("{error:#}"))),
            )
        });
        // `t:rows()`: a stream of the rows, ordered by the table's `order` field or as
        // they were appended, as the table is when the stream runs.
        methods.add_method("rows", |_, this, ()| {
            Ok(Stream::appended(&this.session, this.table.clone()))
        });
        // `t:freeze()`: holds the rows appended since the last freeze by column.
        methods.add_method("freeze", |_, this, ()| {
            let frozen = this.store.freeze(&this.table);
            dispatched(
                &this.store,
                frozen.map_err(|error| mlua::Error::runtime(format!("{error:#}"))),
            )
        });
        // `t:drop { before = value }`: drops the rows whose `order` value is before
        // `value`, and `t:drop()` every row. Each gives how many.
        methods.add_method("drop", |_, this, options: Option<Table>| {
            let name = &this.table.name;
            let fail = |message: String| mlua::Error::runtime(format!("{name}: {message}"));
            let before = match options {
                None => None,
                Some(options) => {
                    let value: Value = options.get("before")?;
                    if value.is_nil() {
                        return Err(fail(
                            "drop takes { before = value }, or nothing to drop every row".to_string(),
                        ));
                    }
                    let value = from_lua(value, 0).map_err(|error| fail(error.to_string()))?;
                    let kind = this
                        .table
                        .order_type()
                        .ok_or_else(|| fail("rows are dropped by their order, and the table has none".to_string()))?;
                    Some(kind.converted(value).map_err(fail)?)
                }
            };
            let dropped = this.store.drop_rows(&this.table, before);
            dispatched(
                &this.store,
                dropped.map_err(|error| mlua::Error::runtime(format!("{error:#}"))),
            )
        });
        methods.add_meta_method(mlua::MetaMethod::Len, |_, this, ()| {
            this.store.refresh();
            Ok(this.table.version().len())
        });
    }
}

/// Converts rows to fit the schema of the table `name`, for either kind of table.
pub(super) struct Fitting<'a> {
    pub(super) name: &'a str,
    pub(super) schema: &'a crate::schema::Schema,
}

impl Fitting<'_> {
    /// `value`, a row of Lua, converted by the table's schema. With `stored`, fields
    /// that `value` lacks keep the values of `stored`.
    fn row(&self, value: Value, stored: Option<&Row>) -> mlua::Result<Row> {
        if let Value::Table(given) = value {
            return self.lua_row(&given, stored);
        }
        let given = from_lua(value, 0).map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.name)))?;
        self.filled(given, stored)
    }

    /// `given`, a table of fields, converted as `filled()` converts a row, read field
    /// by field into the schema's order.
    fn lua_row(&self, given: &Table, stored: Option<&Row>) -> mlua::Result<Row> {
        self.lua_row_from(given, stored, false)
    }

    /// `lua_row()`, which with `copied` drops the generated fields of `given`, as a
    /// copy of a stored row has them.
    fn lua_row_from(&self, given: &Table, stored: Option<&Row>, copied: bool) -> mlua::Result<Row> {
        let schema = self.schema;
        let fail = |message: String| mlua::Error::runtime(format!("{}: {message}", self.name));
        let mut values: Vec<Option<Field<'static>>> = vec![None; schema.fields.len()];
        let mut problems = Vec::new();
        given.for_each::<Value, Value>(|name, value| {
            let Value::String(name) = name else {
                return Err(fail("a row is a table of fields".to_string()));
            };
            let name = name.as_bytes();
            match schema
                .fields
                .iter()
                .position(|(known, _)| known.as_bytes() == &name[..])
            {
                Some(at) if copied && schema.fields[at].1.generated.is_some() => {}
                Some(at) => values[at] = Some(from_lua(value, 1).map_err(|error| fail(error.to_string()))?),
                None => problems.push(crate::schema::Problem {
                    row: None,
                    field: String::from_utf8_lossy(&name).into_owned(),
                    message: "is not in the schema".to_string(),
                }),
            }
            Ok(())
        })?;
        if let Some(stored) = stored {
            for (((_, kind), value), old) in schema.fields.iter().zip(values.iter_mut()).zip(stored.iter()) {
                if kind.generated.is_none() && value.is_none() {
                    *value = Some(old.clone());
                }
            }
        }
        match schema.values(values) {
            Ok(row) if problems.is_empty() => Ok(row.into()),
            Ok(_) => Err(mlua::Error::external(Invalid(problems))),
            Err(more) => {
                problems.extend(more);
                Err(mlua::Error::external(Invalid(problems)))
            }
        }
    }

    /// `given`, a row as an object, converted as `row()` converts a row of Lua.
    pub(super) fn filled(&self, given: Field<'static>, stored: Option<&Row>) -> mlua::Result<Row> {
        let given = match given {
            Field::Object(fields) => fields.into_owned(),
            Field::Array(items) if items.is_empty() => Vec::new(),
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "{}: a row is a table of fields",
                    self.name
                )))
            }
        };
        let mut fields = given;
        if let Some(stored) = stored {
            for ((name, kind), value) in self.schema.fields.iter().zip(stored.iter()) {
                if kind.generated.is_none() && !fields.iter().any(|(known, _)| known == name) {
                    fields.push((name.clone(), value.clone()));
                }
            }
        }
        let checked = self
            .schema
            .check(&Field::Object(Cow::Owned(fields)))
            .map_err(|problems| mlua::Error::external(Invalid(problems)))?;
        let Field::Object(fields) = checked else {
            unreachable!("a schema checks a row into an object")
        };
        Ok(fields.into_owned().into_iter().map(|(_, value)| value).collect())
    }
}

impl LuaTable {
    pub(super) fn new(store: &Arc<Store>, table: Arc<store::Table>, session: &Rc<Session>) -> LuaTable {
        LuaTable {
            store: store.clone(),
            table,
            session: session.clone(),
            names: Default::default(),
        }
    }

    /// The stored row whose key is `key` as `change` makes it, which has to keep its key.
    pub(super) fn changed(&self, key: &[u8], change: impl FnOnce(&Row) -> mlua::Result<Row>) -> mlua::Result<Row> {
        let name = &self.table.name;
        let Some(stored) = self.store.get(&self.table, key).map_err(failed(name))? else {
            return Err(mlua::Error::runtime(format!("{name}: no row has this key")));
        };
        let row = change(&stored)?;
        match self.table.key(&row).map_err(failed(name))? == key {
            true => Ok(row),
            false => Err(mlua::Error::runtime(format!("{name}: update cannot change a key"))),
        }
    }

    /// `t:update(row)` or `t:update(filter, changes)`; see `add_methods()`.
    fn update(&self, lua: &Lua, row: Value, changes: Option<Value>) -> mlua::Result<Value> {
        if let Some(changes) = changes {
            return self
                .update_where(lua, row, changes)
                .map(|count| Value::Integer(count as i64));
        }
        let key = self.key(row.clone())?;
        let _turn = self
            .store
            .turn_on(&self.table, std::slice::from_ref(&key))
            .map_err(failed(&self.table.name))?;
        let row = self.changed(&key, |stored| self.row(row, Some(stored)))?;
        self.put(lua, row, Put::Update)
    }

    fn fitting(&self) -> Fitting<'_> {
        Fitting {
            name: &self.table.name,
            schema: &self.table.schema,
        }
    }

    /// `value`, a row of Lua, converted by the table's schema. With `stored`, fields
    /// that `value` lacks keep the values of `stored`.
    fn row(&self, value: Value, stored: Option<&Row>) -> mlua::Result<Row> {
        self.fitting().row(value, stored)
    }

    /// `lua_row()`, which with `copied` drops the generated fields of `given`, as a
    /// copy of a stored row has them.
    fn lua_row_from(&self, given: &Table, stored: Option<&Row>, copied: bool) -> mlua::Result<Row> {
        self.fitting().lua_row_from(given, stored, copied)
    }

    /// `given`, a row as an object, converted as `row()` converts a row of Lua.
    pub(super) fn filled(&self, given: Field<'static>, stored: Option<&Row>) -> mlua::Result<Row> {
        self.fitting().filled(given, stored)
    }

    /// `row` as a Lua table of its fields, each as `to_lua()` gives it, but for a
    /// null, which is `null`.
    pub(super) fn object(&self, lua: &Lua, row: &[Field<'_>]) -> mlua::Result<Value> {
        let names = match self.names.get() {
            Some(names) => names,
            None => {
                let names = names_of(lua, &self.table)?;
                self.names.get_or_init(|| names)
            }
        };
        let plain = row.iter().all(|value| {
            matches!(
                value,
                Field::Null | Field::Bool(_) | Field::Int(_) | Field::Float(_) | Field::Str(_)
            )
        });
        if !plain {
            let table = lua.create_table_with_capacity(0, row.len())?;
            for (at, value) in row.iter().enumerate() {
                let value = match value {
                    Field::Null => Value::NULL,
                    value => to_lua(lua, value.borrowed())?,
                };
                table.raw_set(names.raw_get::<Value>(at + 1)?, value)?;
            }
            return Ok(Value::Table(table));
        }
        use mlua::ffi;
        // SAFETY: the closure holds only borrows, so an error that a push raises skips
        // nothing that must be dropped. It leaves the new table alone on the stack.
        unsafe {
            lua.exec_raw::<Value>(names, |state| {
                ffi::lua_createtable(state, 0, row.len() as i32);
                for (at, value) in row.iter().enumerate() {
                    ffi::lua_rawgeti(state, -2, at as ffi::lua_Integer + 1);
                    match value {
                        Field::Null => ffi::lua_pushlightuserdata(state, std::ptr::null_mut()),
                        Field::Bool(value) => ffi::lua_pushboolean(state, *value as i32),
                        Field::Int(value) => ffi::lua_pushinteger(state, *value),
                        Field::Float(value) => ffi::lua_pushnumber(state, *value),
                        Field::Str(value) => {
                            ffi::lua_pushlstring(state, value.as_ptr().cast(), value.len());
                        }
                        _ => unreachable!("only a plain row is pushed"),
                    }
                    ffi::lua_rawset(state, -3);
                }
                ffi::lua_remove(state, -2);
            })
        }
    }

    /// The key that `value` gives; see the glossary.
    pub(super) fn key(&self, value: Value) -> mlua::Result<Vec<u8>> {
        // A row of Lua that has every field of the key gives it with no need to read
        // its other fields.
        if let Value::Table(given) = &value {
            let names = &self.table.schema.key;
            let mut values = Vec::with_capacity(names.len());
            for name in names {
                match given.raw_get::<Value>(name.as_str())? {
                    Value::Nil => break,
                    field => values.push(
                        from_lua(field, 1)
                            .map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.table.name)))?,
                    ),
                }
            }
            if values.len() == names.len() {
                return self.key_of(Field::Array(values.into()), names);
            }
        }
        let given =
            from_lua(value, 0).map_err(|error| mlua::Error::runtime(format!("{}: {error}", self.table.name)))?;
        self.key_of(given, &self.table.schema.key)
    }

    /// The bytes of the fields `names` of `given`, a key or a row as the glossary says,
    /// each converted to the type of its field.
    pub(super) fn key_of(&self, given: Field<'static>, names: &[String]) -> mlua::Result<Vec<u8>> {
        let schema = &self.table.schema;
        let fail = |message: String| mlua::Error::runtime(format!("{}: {message}", self.table.name));
        let values: Vec<Field<'static>> = match given {
            Field::Object(fields) => names
                .iter()
                .map(|name| {
                    fields
                        .iter()
                        .find(|(known, _)| known == name)
                        .map(|(_, value)| value.clone())
                        .ok_or_else(|| fail(format!("the key has no \"{name}\"")))
                })
                .collect::<mlua::Result<_>>()?,
            Field::Array(items) => items.into_owned(),
            value => vec![value],
        };
        if values.len() != names.len() {
            return Err(fail(format!(
                "the key is {} value(s), of {}",
                names.len(),
                names.join(", ")
            )));
        }
        let mut key = Vec::new();
        for (name, value) in names.iter().zip(values) {
            let (_, kind) = schema
                .fields
                .iter()
                .find(|(field, _)| field == name)
                .expect("a schema's key names its fields");
            let value = kind
                .converted(value)
                .map_err(|message| fail(format!("{name} {message}")))?;
            store::codec::key(&mut key, &value).map_err(|error| fail(format!("{name}: {error}")))?;
        }
        Ok(key)
    }

    /// Runs `body` as one transaction of the store; see `Store::transaction()`.
    pub(super) fn atomically<T>(&self, body: impl FnOnce() -> mlua::Result<T>) -> mlua::Result<T> {
        let raised = RefCell::new(None);
        let result = self.store.transaction(|| {
            body().map_err(|error| {
                *raised.borrow_mut() = Some(error);
                anyhow::anyhow!("the transaction failed")
            })
        });
        match (result, raised.into_inner()) {
            (Ok(value), _) => Ok(value),
            (Err(_), Some(error)) => Err(error),
            (Err(error), None) => Err(failed(&self.table.name)(error)),
        }
    }

    /// Adds each row of `rows`, a stream or a list of rows, as `put` says, in one
    /// transaction, and gives how many there were.
    fn put_all(&self, rows: Value, put: Put) -> mlua::Result<usize> {
        if let Value::Table(list) = &rows {
            let count = list.raw_len();
            let rows = list.sequence_values::<Value>();
            let rows = rows.map(|row| self.row(row?, None)).collect::<mlua::Result<Vec<_>>>()?;
            let _turn = self
                .store
                .turn_for(&self.table, &rows)
                .map_err(failed(&self.table.name))?;
            return self.atomically(|| {
                for row in rows {
                    self.store
                        .put(&self.table, row, put)
                        .map_err(failed(&self.table.name))?;
                }
                Ok(count)
            });
        }
        self.put_rows(incoming(rows)?, put)
    }

    /// `put_all()` of rows that are each an object.
    pub(super) fn put_rows(&self, rows: Vec<Field<'static>>, put: Put) -> mlua::Result<usize> {
        let count = rows.len();
        let rows = rows.into_iter().map(|row| self.filled(row, None));
        let rows = rows.collect::<mlua::Result<Vec<_>>>()?;
        let _turn = self
            .store
            .turn_for(&self.table, &rows)
            .map_err(failed(&self.table.name))?;
        self.atomically(|| {
            for row in rows {
                self.store
                    .put(&self.table, row, put)
                    .map_err(failed(&self.table.name))?;
            }
            Ok(count)
        })
    }

    /// `t:merge(rows, options)`; see `merge()` of the guide.
    fn merge(&self, lua: &Lua, rows: Value, options: Option<Table>) -> mlua::Result<usize> {
        let (mut names, mut matched, mut unmatched) = (self.table.schema.key.clone(), Policy::Take, Policy::Take);
        let options = options.map_or_else(|| lua.create_table(), Ok)?;
        for pair in options.pairs::<String, Value>() {
            let (name, value) = pair?;
            match name.as_str() {
                "key" => {
                    names = match value {
                        Value::String(name) => vec![name.to_str()?.to_string()],
                        Value::Table(names) => names.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "merge: key is a field or a list of fields, got {}",
                                other.type_name()
                            )))
                        }
                    }
                }
                "matched" => matched = policy(lua, &name, value)?,
                "unmatched" => unmatched = policy(lua, &name, value)?,
                _ => return Err(mlua::Error::runtime(format!("merge: unknown option \"{name}\""))),
            }
        }
        for name in &names {
            if !self.table.schema.fields.iter().any(|(field, _)| field == name) {
                return Err(mlua::Error::runtime(format!(
                    "merge: {} has no field \"{name}\"",
                    self.table.name
                )));
            }
        }
        let rows = incoming(rows)?;
        // The new rows by their key, in the order each key first comes.
        let mut order: Vec<Vec<u8>> = Vec::new();
        let mut by_key: std::collections::HashMap<Vec<u8>, Vec<Field<'static>>> = Default::default();
        for row in rows {
            let key = self.key_of(row.clone(), &names)?;
            let news = by_key.entry(key.clone()).or_default();
            if news.is_empty() {
                order.push(key);
            }
            news.push(row);
        }
        let by_table_key = names == self.table.schema.key;
        let known = if by_table_key { &order[..] } else { &[] };
        let _turn = self
            .store
            .turn_on(&self.table, known)
            .map_err(failed(&self.table.name))?;
        self.atomically(|| {
            let mut written = 0;
            if by_table_key {
                for key in &order {
                    let stored = self.store.get(&self.table, key).map_err(failed(&self.table.name))?;
                    let news = by_key.remove(key).expect("each key has its rows");
                    written += self.merged(lua, stored, news, &matched, &unmatched)?;
                }
                return Ok(written);
            }
            let positions: Vec<usize> = names
                .iter()
                .map(|name| {
                    self.table
                        .schema
                        .fields
                        .iter()
                        .position(|(field, _)| field == name)
                        .expect("checked above")
                })
                .collect();
            let mut found = Vec::new();
            self.store.reads(&self.table, None).map_err(failed(&self.table.name))?;
            self.table
                .scan(|_, row| {
                    let mut key = Vec::new();
                    for position in &positions {
                        if store::codec::key(&mut key, &row[*position]).is_err() {
                            return Ok(true);
                        }
                    }
                    if by_key.contains_key(&key) {
                        found.push((key, row.iter().map(Field::owned).collect::<Row>()));
                    }
                    Ok(true)
                })
                .map_err(failed(&self.table.name))?;
            let mut matched_keys = std::collections::HashSet::new();
            for (key, stored) in found {
                let news = by_key[&key].clone();
                matched_keys.insert(key);
                written += self.merged(lua, Some(stored), news, &matched, &unmatched)?;
            }
            for key in order.iter().filter(|key| !matched_keys.contains(*key)) {
                let news = by_key.remove(key).expect("each key has its rows");
                written += self.merged(lua, None, news, &matched, &unmatched)?;
            }
            Ok(written)
        })
    }

    /// Applies `news`, in turn, to `stored` or, without it, to the row the first of
    /// them adds, and writes the result. Gives 1 if a row was written.
    fn merged(
        &self,
        lua: &Lua,
        stored: Option<Row>,
        news: Vec<Field<'static>>,
        matched: &Policy,
        unmatched: &Policy,
    ) -> mlua::Result<usize> {
        let existed = stored
            .as_ref()
            .map(|row| self.table.key(row))
            .transpose()
            .map_err(failed(&self.table.name))?;
        let mut current = stored;
        let mut changed = false;
        for new in news {
            let next = match (&current, matched, unmatched) {
                (Some(_), Policy::Skip, _) | (None, _, Policy::Skip) => None,
                (Some(row), Policy::Take, _) => Some(self.filled(new, Some(row))?),
                (None, _, Policy::Take) => Some(self.filled(new, None)?),
                (Some(row), Policy::Function(_, function), _) => {
                    let old = self.object(lua, row)?;
                    match function.call::<Value>((old, to_lua(lua, new)?))? {
                        Value::Nil | Value::Boolean(false) => None,
                        changes @ Value::Table(_) => Some(self.row(changes, Some(row))?),
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "merge: expected matched to return a table, false or nothing, got {}",
                                other.type_name()
                            )))
                        }
                    }
                }
                (None, _, Policy::Function(_, function)) => match function.call::<Value>(to_lua(lua, new)?)? {
                    Value::Nil | Value::Boolean(false) => None,
                    row @ Value::Table(_) => Some(self.row(row, None)?),
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "merge: expected unmatched to return a table, false or nothing, got {}",
                            other.type_name()
                        )))
                    }
                },
            };
            if let Some(next) = next {
                current = Some(next);
                changed = true;
            }
        }
        let (Some(row), true) = (current, changed) else {
            return Ok(0);
        };
        let put = match existed {
            Some(key) if self.table.key(&row).map_err(failed(&self.table.name))? != key => {
                return Err(mlua::Error::runtime(format!(
                    "{}: merge cannot change a row's key",
                    self.table.name
                )))
            }
            Some(_) => Put::Update,
            None => Put::Insert,
        };
        self.store
            .put(&self.table, row, put)
            .map_err(failed(&self.table.name))?;
        Ok(1)
    }

    /// The rows that `filter` passes, as `where` takes it, each with its key, read in
    /// one scan of the table as it is now. With `whole` false a row is given empty.
    fn passing(&self, lua: &Lua, filter: Value, whole: bool) -> mlua::Result<Vec<(Vec<u8>, Row)>> {
        // NOTE: the filter runs here, so it is not a stream that the program built and
        // left unused; see `Session::derived`.
        let derived = self.session.derived.get();
        let passed = self.stream(Choice::Auto)?.filter(lua, filter, None)?;
        self.session.derived.set(derived);
        let read = Rc::new(RefCell::new(Vec::new()));
        let kept = read.clone();
        let table = self.table.clone();
        let each: super::plan::Each = Rc::new(RefCell::new(move |row: crate::record::Row<'_>| {
            let key = table.key_of(|at| row.at(at))?;
            let values: Row = match whole {
                true => (0..row.record.len()).map(|at| row.at(at).owned()).collect(),
                false => Row::from([]),
            };
            kept.borrow_mut().push((key, values));
            Ok(())
        }));
        passed
            .each(each)
            .map_err(|error| mlua::Error::runtime(format!("{error:#}")))?;
        Ok(read.take())
    }

    fn delete_where(&self, lua: &Lua, filter: Value) -> mlua::Result<usize> {
        let _turn = self.store.turn_on(&self.table, &[]).map_err(failed(&self.table.name))?;
        let rows = self.passing(lua, filter, false)?;
        let keys = rows.into_iter().map(|(key, _)| key).collect();
        self.atomically(|| {
            self.store
                .delete_sorted(&self.table, keys)
                .map_err(failed(&self.table.name))
        })
    }

    fn update_where(&self, lua: &Lua, filter: Value, changes: Value) -> mlua::Result<usize> {
        let changes = Changes::new(lua, self, changes)?;
        let _turn = self.store.turn_on(&self.table, &[]).map_err(failed(&self.table.name))?;
        let rows = self.passing(lua, filter, true)?;
        self.atomically(|| {
            let mut keys = Vec::with_capacity(rows.len());
            let mut changed = Vec::with_capacity(rows.len());
            for (key, stored) in rows {
                let row = changes.apply(lua, self, &stored)?;
                if self.table.key(&row).map_err(failed(&self.table.name))? != key {
                    return Err(mlua::Error::runtime(format!(
                        "{}: update cannot change a key",
                        self.table.name
                    )));
                }
                keys.push(key);
                changed.push(row);
            }
            let updated = changed.len();
            // A row read from another version is moved to this one; see `Store::put()`.
            if self.store.versioned(&self.table).map_err(failed(&self.table.name))? {
                for row in changed {
                    self.store
                        .put(&self.table, row, Put::Upsert)
                        .map_err(failed(&self.table.name))?;
                }
                return Ok(updated);
            }
            self.store
                .update_sorted(&self.table, keys, changed)
                .map_err(failed(&self.table.name))?;
            Ok(updated)
        })
    }

    /// The stream of the table's rows, as `t:rows()` gives it, which for a table with
    /// other versions declared has theirs converted; see `Store::versions_rows()`.
    pub(super) fn stream(&self, choice: Choice) -> mlua::Result<Stream> {
        if !self.store.versioned(&self.table).map_err(failed(&self.table.name))? {
            return Ok(Stream::stored(&self.session, self.table.clone(), choice));
        }
        let (store, table) = (self.store.clone(), self.table.clone());
        let fields = table.schema.fields.iter().map(|(name, _)| name.clone()).collect();
        let rows: super::plan::Generator =
            Rc::new(move |give| store.versions_rows(&table, &mut |row| give(row.to_vec())));
        Ok(Stream::generated(&self.session, fields, rows))
    }

    fn put(&self, lua: &Lua, row: Row, put: Put) -> mlua::Result<Value> {
        self.store
            .put(&self.table, row.clone(), put)
            .map_err(failed(&self.table.name))?;
        self.object(lua, &row)
    }
}

/// Whether `rows` is a stream or a list of rows, and not one row.
pub(super) fn many(rows: &Value) -> bool {
    match rows {
        Value::UserData(data) => data.is::<Stream>() || data.is::<super::remote::RemoteStream>(),
        Value::Table(table) => {
            table.raw_len() > 0 && matches!(table.raw_get::<Value>(1), Ok(Value::Table(_) | Value::UserData(_)))
        }
        _ => false,
    }
}

/// The rows of `stream`, which is run now, each as an object without its null fields.
fn present_rows(stream: &Stream) -> mlua::Result<Vec<Field<'static>>> {
    let read = Rc::new(RefCell::new(Vec::new()));
    let kept = read.clone();
    present_each(stream, move |row| {
        kept.borrow_mut().push(row);
        Ok(())
    })?;
    Ok(read.take())
}

/// Calls `each` with the rows that `present_rows()` gives, as they come, until it fails.
fn present_each(
    stream: &Stream,
    mut each: impl FnMut(Field<'static>) -> mlua::Result<()> + 'static,
) -> mlua::Result<()> {
    let failed = Rc::new(RefCell::new(None));
    let kept = failed.clone();
    let each: super::plan::Each = Rc::new(RefCell::new(move |row: crate::record::Row<'_>| {
        each(present(row.fields())).map_err(|error| {
            let told = anyhow::anyhow!("{error}");
            *kept.borrow_mut() = Some(error);
            told
        })
    }));
    let outcome = stream.each(each);
    if let Some(error) = failed.take() {
        return Err(error);
    }
    outcome.map_err(|error| match crate::schema::invalid(&error) {
        Some(invalid) => mlua::Error::external(Invalid(invalid.0.clone())),
        None => mlua::Error::runtime(format!("{error:#}")),
    })
}

/// Calls `each` with the rows that `incoming()` gives for `rows`, a stream's as they come.
fn each_present(rows: Value, mut each: impl FnMut(Field<'static>) -> mlua::Result<()> + 'static) -> mlua::Result<()> {
    if let Value::UserData(data) = &rows {
        if let Some(stream) = super::remote::taken(data) {
            return present_each(&stream?, each);
        }
        if data.is::<Stream>() {
            let stream = data.borrow::<Stream>()?.clone();
            return present_each(&stream, each);
        }
    }
    incoming(rows)?.into_iter().try_for_each(&mut each)
}

/// The rows of `rows`, a stream or a list of rows, each as an object. A stream is run
/// now, and its null fields are left out, so that defaults fill them in.
pub(super) fn incoming(rows: Value) -> mlua::Result<Vec<Field<'static>>> {
    if let Value::UserData(data) = &rows {
        if let Some(stream) = super::remote::taken(data) {
            return present_rows(&stream?);
        }
    }
    match rows {
        Value::UserData(data) if data.is::<Stream>() => present_rows(&*data.borrow::<Stream>()?),
        Value::Table(rows) => rows
            .sequence_values::<Value>()
            .map(|row| from_lua(row?, 0).map_err(|error| mlua::Error::runtime(error.to_string())))
            .collect(),
        other => Err(mlua::Error::runtime(format!(
            "expected a stream or a list of rows, got {}",
            other.type_name()
        ))),
    }
}

impl UserData for LuaTable {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `t:insert(row)`: adds the row, which fails if its key is there, and gives it
        // as stored, with its defaults and generated fields.
        // `t:insert(stream)` or `t:insert { row, ... }` adds each row, in one
        // transaction, and gives how many.
        methods.add_method("insert", |lua, this, row: Value| {
            let result = match many(&row) {
                true => this.put_all(row, Put::Insert).map(|count| Value::Integer(count as i64)),
                false => this.row(row, None).and_then(|row| this.put(lua, row, Put::Insert)),
            };
            dispatched(&this.store, result)
        });
        // `t:upsert(row)`: adds the row, or replaces the one with its key.
        methods.add_method("upsert", |lua, this, row: Value| {
            let result = match many(&row) {
                true => this.put_all(row, Put::Upsert).map(|count| Value::Integer(count as i64)),
                false => this.row(row, None).and_then(|row| this.put(lua, row, Put::Upsert)),
            };
            dispatched(&this.store, result)
        });
        // `t:merge(rows, { key, matched, unmatched })` updates the rows whose keys the
        // new rows have, and adds the rest, in one transaction. Gives how many rows it
        // wrote.
        methods.add_method("merge", |lua, this, (rows, options): (Value, Option<Table>)| {
            dispatched(&this.store, this.merge(lua, rows, options))
        });
        // `t:update(row)`: changes the fields that `row` gives of the row with its key,
        // and fails if there is none.
        // `t:update(filter, changes)` changes the rows that pass `filter`, as `where`
        // takes it, in one transaction, and gives how many. `changes` is a table of
        // fields, whose functions are called with the row, or a function that changes
        // a copy of the row or returns the fields to change.
        methods.add_method("update", |lua, this, (row, changes): (Value, Option<Value>)| {
            dispatched(&this.store, this.update(lua, row, changes))
        });
        // `t:delete(key)`: removes the row with `key`, and gives whether there was one.
        // `t:delete(function)` removes the rows the function passes, as `where` takes
        // it, in one transaction, and gives how many.
        methods.add_method("delete", |lua, this, key: Value| {
            let result = match key {
                Value::Function(_) => this.delete_where(lua, key).map(|count| Value::Integer(count as i64)),
                key => this.key(key).and_then(|key| {
                    let deleted = this.store.delete(&this.table, key).map_err(failed(&this.table.name))?;
                    Ok(Value::Boolean(deleted))
                }),
            };
            dispatched(&this.store, result)
        });
        // `t:at(lsn)` or `t:at("2026-12-01T09:00:00Z")`: the rows as they were after
        // every commit up to that LSN, or up to that time, as a stream; see
        // `Store::at()`. The rows are read when the stream runs.
        methods.add_method("at", |_, this, place: Value| {
            let position = position(place).map_err(failed("at"))?;
            let (store, table) = (this.store.clone(), this.table.clone());
            let fields = table.schema.fields.iter().map(|(name, _)| name.clone()).collect();
            let rows: super::plan::Generator =
                Rc::new(move |give| store.at(&table, position, give).map_err(|error| error.context("at")));
            Ok(Stream::generated(&this.session, fields, rows))
        });
        // `v1:upgrade()`: moves the rows of this version, the lowest declared, into the
        // next and drops it, and gives how many rows moved; see `Store::upgrade()`.
        methods.add_method("upgrade", |_, this, ()| {
            if this.session.confined {
                return Err(mlua::Error::runtime("upgrade: a query cannot use upgrade()"));
            }
            let moved = this.store.upgrade(&this.table).map_err(failed(&this.table.name));
            dispatched(&this.store, moved)
        });
        // `t:get(key)`: the row with `key`, or nil.
        methods.add_method("get", |lua, this, key: Value| {
            let key = this.key(key)?;
            match this.store.get(&this.table, &key).map_err(failed(&this.table.name))? {
                Some(row) => this.object(lua, &row),
                None => Ok(Value::Nil),
            }
        });
        // `t:rows()`: a stream of the rows in key order, as the table is when the
        // stream runs. `t:rows { index = "customer" }` finds them by that index, and
        // `{ index = false }` reads every row.
        methods.add_method("rows", |_, this, options: Option<Table>| {
            let mut choice = Choice::Auto;
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                match pair? {
                    (name, Value::String(index)) if name == "index" => {
                        choice = Choice::Index(index.to_str()?.to_string())
                    }
                    (name, Value::Boolean(false)) if name == "index" => choice = Choice::Scan,
                    (name, _) if name == "index" => {
                        return Err(mlua::Error::runtime(
                            "rows: index is the name of an index, e.g. \"customer\", or false",
                        ))
                    }
                    (name, _) => return Err(mlua::Error::runtime(format!("rows: no option is called \"{name}\""))),
                }
            }
            if !matches!(choice, Choice::Auto) && this.store.versioned(&this.table).map_err(failed(&this.table.name))? {
                return Err(mlua::Error::runtime(
                    "rows: a table with other versions declared reads every version's rows, by no index",
                ));
            }
            this.stream(choice)
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("table {}", this.table.name))
        });
    }
}

/// What `t:update(filter, changes)` does to each row, prepared once for all of them.
enum Changes {
    /// A table of changes: the values given, converted, and the functions that compute
    /// one, each with the position of its field, whether it is scoped, and what it
    /// works out where hawk can work that out itself; see `native.rs`. `layout` names
    /// the fields of a stored row for those.
    Fields {
        values: Vec<(usize, Field<'static>)>,
        functions: Vec<(usize, Function, bool, Option<crate::native::Expr>)>,
        scope: Option<Scope>,
        layout: crate::record::Layout,
    },
    /// A function that changes a copy of the row or gives the changes.
    Function { function: Function, scope: Option<Scope> },
}

/// The table a lambda without parameters sees, whose fields are those of the row it
/// is called for and whose other names are the program's. It is made once and
/// refilled for each row.
struct Scope {
    table: Table,
    /// The names of the schema's fields, in its order.
    names: Vec<mlua::LuaString>,
}

impl Scope {
    fn new(lua: &Lua, this: &LuaTable) -> mlua::Result<Scope> {
        let table = lua.create_table()?;
        let meta = lua.create_table()?;
        meta.set("__index", this.session.env().clone())?;
        table.set_metatable(Some(meta))?;
        let names = this
            .table
            .schema
            .fields
            .iter()
            .map(|(name, _)| lua.create_string(name))
            .collect::<mlua::Result<_>>()?;
        Ok(Scope { table, names })
    }

    fn fill(&self, lua: &Lua, row: &Row) -> mlua::Result<&Table> {
        for (name, value) in self.names.iter().zip(row.iter()) {
            self.table.raw_set(name, to_lua(lua, value.clone())?)?;
        }
        Ok(&self.table)
    }
}

impl Changes {
    fn new(lua: &Lua, this: &LuaTable, changes: Value) -> mlua::Result<Changes> {
        let schema = &this.table.schema;
        let fail = |error: anyhow::Error| mlua::Error::runtime(format!("{}: {error}", this.table.name));
        match changes {
            Value::Function(function) => {
                let scope = match super::row::scoped(lua, &function)? {
                    true => Some(Scope::new(lua, this)?),
                    false => None,
                };
                Ok(Changes::Function { function, scope })
            }
            Value::Table(changes) => {
                let (mut values, mut functions, mut problems) = (Vec::new(), Vec::new(), Vec::new());
                for pair in changes.pairs::<String, Value>() {
                    let (name, value) = pair?;
                    let Some(at) = schema.fields.iter().position(|(known, _)| *known == name) else {
                        problems.push(crate::schema::Problem {
                            row: None,
                            field: name,
                            message: "is not in the schema".to_string(),
                        });
                        continue;
                    };
                    if schema.fields[at].1.generated.is_some() {
                        continue;
                    }
                    match value {
                        Value::Function(function) => {
                            let scoped = super::row::scoped(lua, &function)?;
                            // NOTE: a function with a parameter is given a copy of the row,
                            // where a null is `null` and not nil, so only a scoped one can be
                            // native.
                            let native = match scoped {
                                true => super::row::RowFunction::new(lua, function.clone())?.native(),
                                false => None,
                            };
                            functions.push((at, function, scoped, native));
                        }
                        value => values.push((at, from_lua(value, 1).map_err(fail)?)),
                    }
                }
                if !problems.is_empty() {
                    return Err(mlua::Error::external(Invalid(problems)));
                }
                let scope = match functions.iter().any(|(_, _, scoped, _)| *scoped) {
                    true => Some(Scope::new(lua, this)?),
                    false => None,
                };
                let layout = crate::record::Layout::named(schema.fields.iter().map(|(name, _)| name.clone()));
                Ok(Changes::Fields {
                    values,
                    functions,
                    scope,
                    layout,
                })
            }
            other => Err(mlua::Error::runtime(format!(
                "update: expected a table of changes or a function, got {}",
                other.type_name()
            ))),
        }
    }

    /// `stored` with the changes made, converted as a write converts a row.
    fn apply(&self, lua: &Lua, this: &LuaTable, stored: &Row) -> mlua::Result<Row> {
        let schema = &this.table.schema;
        let fail = |error: anyhow::Error| mlua::Error::runtime(format!("{}: {error}", this.table.name));
        let copy = || -> mlua::Result<Table> {
            match this.object(lua, stored)? {
                Value::Table(copy) => Ok(copy),
                _ => unreachable!("a row is an object"),
            }
        };
        match self {
            Changes::Fields {
                values,
                functions,
                scope,
                layout,
            } => {
                let mut given: Vec<Option<Field<'static>>> = schema
                    .fields
                    .iter()
                    .zip(stored.iter())
                    .map(|((_, kind), value)| kind.generated.is_none().then(|| value.clone()))
                    .collect();
                for (at, value) in values {
                    given[*at] = Some(value.clone());
                }
                let row = crate::record::Row { layout, record: stored };
                let mut scope = scope.as_ref().map(|scope| (scope, false));
                let mut fields = None;
                for (at, function, scoped, native) in functions {
                    if let Some(value) = native.as_ref().and_then(|native| crate::native::value(native, row)) {
                        given[*at] = Some(value);
                        continue;
                    }
                    // The scope is filled once, for the first function Lua runs.
                    let scope = match &mut scope {
                        Some((scope, filled)) => {
                            if !*filled {
                                scope.fill(lua, stored)?;
                                *filled = true;
                            }
                            Some(&scope.table)
                        }
                        None => None,
                    };
                    let value: Value = match (scoped, scope) {
                        (true, Some(scope)) => function.call(scope)?,
                        _ => {
                            if fields.is_none() {
                                fields = Some(copy()?);
                            }
                            function.call(fields.as_ref())?
                        }
                    };
                    given[*at] = Some(from_lua(value, 1).map_err(fail)?);
                }
                schema
                    .values(given)
                    .map(Row::from)
                    .map_err(|problems| mlua::Error::external(Invalid(problems)))
            }
            Changes::Function { function, scope } => {
                let fields = copy()?;
                let returned = match scope {
                    Some(scope) => function.call(scope.fill(lua, stored)?)?,
                    None => function.call(&fields)?,
                };
                match returned {
                    Value::Nil => this.lua_row_from(&fields, Some(stored), true),
                    Value::Table(changes) => this.lua_row_from(&changes, Some(stored), true),
                    other => Err(mlua::Error::runtime(format!(
                        "update: expected the function to return a table or nothing, got {}",
                        other.type_name()
                    ))),
                }
            }
        }
    }
}

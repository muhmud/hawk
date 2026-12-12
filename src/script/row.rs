use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;

use anyhow::{bail, Result};
use mlua::{AnyUserData, Function, Lua, MetaMethod, Table, UserData, UserDataMethods};

use crate::record::Row;
use crate::stage::Acted;
use crate::value::Value;

/// A Lua function that is called once per row, with the row it reads from.
///
/// The row is passed to Lua as a single userdata, `handle`, that is reused for every
/// call. It reads from whichever row is in `slot` at the time.
#[derive(Clone)]
pub struct RowFunction {
    function: Function,
    handle: AnyUserData,
    slot: Rc<RowSlot>,
    /// False for a function compiled by `expression()`, which reads the row through its
    /// environment and takes no argument.
    takes_row: bool,
}

impl RowFunction {
    pub fn new(lua: &Lua, function: Function) -> mlua::Result<Self> {
        let slot = Rc::new(RowSlot::default());
        let handle = lua.create_userdata(RowHandle(slot.clone()))?;
        Ok(RowFunction {
            function,
            handle,
            slot,
            takes_row: true,
        })
    }

    /// Compiles `text` as a Lua expression over a row. A name in it is a field of the
    /// row if the row has one that is not nil, and otherwise a name in `globals`. The
    /// row itself is `r`, e.g. `r[3] > 1`.
    pub fn expression(lua: &Lua, text: &str, globals: Table) -> mlua::Result<Self> {
        let mut function = RowFunction::new(lua, lua.create_function(|_, ()| Ok(()))?)?;
        let slot = function.slot.clone();
        let index = lua.create_function(
            move |lua, (_, key): (Table, mlua::Value)| match slot.field(lua, &key)? {
                mlua::Value::Nil => globals.get::<mlua::Value>(key),
                value => Ok(value),
            },
        )?;
        let meta = lua.create_table()?;
        meta.set("__index", index)?;
        let env = lua.create_table()?;
        env.raw_set("r", &function.handle)?;
        env.set_metatable(Some(meta))?;
        function.function = lua
            .load(format!("return {text}"))
            .set_name(format!("={text}"))
            .set_environment(env)
            .into_function()?;
        function.takes_row = false;
        Ok(function)
    }

    pub fn call(&self, row: Row<'_>) -> mlua::Result<mlua::Value> {
        self.slot.with(row, || match self.takes_row {
            true => self.function.call(&self.handle),
            false => self.function.call(()),
        })
    }

    /// Calls the function and reads its result as Lua does in a condition: everything
    /// but `nil` and `false` is true.
    pub fn test(&self, row: Row<'_>) -> Result<bool> {
        Ok(!matches!(
            self.call(row)?,
            mlua::Value::Nil | mlua::Value::Boolean(false)
        ))
    }

    /// Calls the function as the action of a `match` rule. It returns a table to pass on
    /// in place of the row, the row itself to pass it on unchanged, or nil to drop it.
    pub fn act(&self, row: Row<'_>) -> Result<Acted> {
        Ok(match self.call(row)? {
            mlua::Value::Nil => Acted::Drop,
            mlua::Value::UserData(data) if data.is::<RowHandle>() => Acted::Same,
            mlua::Value::Table(table) => Acted::Row(from_table(table, 0)?),
            other => bail!(
                "match: expected the action to return a table, the row or nil, got {}",
                other.type_name()
            ),
        })
    }

    pub fn compute(&self, row: Row<'_>) -> Result<Value<'static>> {
        from_lua(self.call(row)?, 0)
    }
}

/// Holds the row that a `RowHandle` reads from, for the duration of one call into Lua.
#[derive(Default)]
struct RowSlot {
    current: Cell<Option<Row<'static>>>,
}

impl RowSlot {
    /// Makes `row` readable through the slot while `f` runs.
    fn with<R>(&self, row: Row<'_>, f: impl FnOnce() -> R) -> R {
        struct Clear<'a>(&'a RowSlot);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.current.set(None);
            }
        }
        // SAFETY: the extended lifetime never leaves this type. `read()` only lends the
        // row to a closure, and `Clear` empties the slot before `row` can expire.
        let row = unsafe { std::mem::transmute::<Row<'_>, Row<'static>>(row) };
        self.current.set(Some(row));
        let _clear = Clear(self);
        f()
    }

    fn read<R>(&self, f: impl FnOnce(Row<'_>) -> R) -> mlua::Result<R> {
        match self.current.get() {
            Some(row) => Ok(f(row)),
            None => Err(mlua::Error::runtime(
                "a row can only be used during the call that received it",
            )),
        }
    }

    /// The field for a Lua key: a string is a column name and an integer is a 1-based
    /// position. 0 is the whole line, for a row that is an unchanged line of a text
    /// source. Any other key gives nil.
    fn field(&self, lua: &Lua, key: &mlua::Value) -> mlua::Result<mlua::Value> {
        self.read(|row| match key {
            mlua::Value::String(name) => to_lua(lua, row.named(&name.to_str()?)),
            mlua::Value::Integer(position) if *position >= 1 => to_lua(lua, row.at(*position as usize - 1)),
            mlua::Value::Integer(0) => match row.record.line() {
                Some(line) => Ok(mlua::Value::String(lua.create_string(line)?)),
                None => Ok(mlua::Value::Nil),
            },
            _ => Ok(mlua::Value::Nil),
        })?
    }
}

struct RowHandle(Rc<RowSlot>);

impl UserData for RowHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: mlua::Value| this.0.field(lua, &key));
    }
}

/// NOTE: a null inside an array or object is `nil` in Lua, so the table has no entry
/// for it.
fn to_lua(lua: &Lua, value: Value<'_>) -> mlua::Result<mlua::Value> {
    Ok(match value.infer() {
        Value::Null => mlua::Value::Nil,
        Value::Bool(value) => mlua::Value::Boolean(value),
        Value::Int(value) => mlua::Value::Integer(value),
        Value::Float(value) => mlua::Value::Number(value),
        Value::Str(value) | Value::Text(value) => mlua::Value::String(lua.create_string(&*value)?),
        Value::Array(items) => {
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (index, item) in items.iter().enumerate() {
                table.raw_set(index + 1, to_lua(lua, item.borrowed())?)?;
            }
            mlua::Value::Table(table)
        }
        Value::Object(fields) => {
            let table = lua.create_table_with_capacity(0, fields.len())?;
            for (name, value) in fields.iter() {
                table.raw_set(name.as_str(), to_lua(lua, value.borrowed())?)?;
            }
            mlua::Value::Table(table)
        }
    })
}

/// The deepest nesting of tables that `from_lua()` follows, which stops a table that
/// contains itself.
const MAX_DEPTH: usize = 64;

fn from_lua(value: mlua::Value, depth: usize) -> Result<Value<'static>> {
    Ok(match value {
        mlua::Value::Nil => Value::Null,
        mlua::Value::Boolean(value) => Value::Bool(value),
        mlua::Value::Integer(value) => Value::Int(value),
        mlua::Value::Number(value) => Value::Float(value),
        mlua::Value::String(value) => Value::Str(Cow::Owned(value.to_str()?.to_string())),
        mlua::Value::Table(_) if depth == MAX_DEPTH => bail!("a column holds tables nested more than {MAX_DEPTH} deep"),
        mlua::Value::Table(table) => from_table(table, depth)?,
        other => bail!("a column cannot hold a value of type {}", other.type_name()),
    })
}

/// A table whose keys are exactly `1..n` is an array. Any other table, including an
/// empty one, is an object with its keys in alphabetical order, as Lua does not keep
/// their order.
fn from_table(table: Table, depth: usize) -> Result<Value<'static>> {
    let length = table.raw_len();
    let mut fields = Vec::new();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        let name = match key {
            mlua::Value::String(name) => name.to_str()?.to_string(),
            mlua::Value::Integer(index) => index.to_string(),
            other => bail!("a table in a column cannot have a key of type {}", other.type_name()),
        };
        fields.push((name, from_lua(value, depth + 1)?));
    }
    if length > 0 && fields.len() == length {
        let mut items = Vec::with_capacity(length);
        for index in 1..=length {
            items.push(from_lua(table.raw_get(index)?, depth + 1)?);
        }
        return Ok(Value::Array(Cow::Owned(items)));
    }
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Value::Object(Cow::Owned(fields)))
}

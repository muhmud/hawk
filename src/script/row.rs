use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;

use anyhow::{bail, Result};
use mlua::{AnyUserData, Function, Lua, MetaMethod, Table, UserData, UserDataMethods};

use crate::record::Row;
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

    pub fn compute(&self, row: Row<'_>) -> Result<Value<'static>> {
        from_lua(self.call(row)?)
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
    /// position. Any other key gives nil.
    fn field(&self, lua: &Lua, key: &mlua::Value) -> mlua::Result<mlua::Value> {
        self.read(|row| match key {
            mlua::Value::String(name) => to_lua(lua, row.named(&name.to_str()?)),
            mlua::Value::Integer(position) if *position >= 1 => to_lua(lua, row.at(*position as usize - 1)),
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

fn to_lua(lua: &Lua, value: Value<'_>) -> mlua::Result<mlua::Value> {
    Ok(match value.infer() {
        Value::Null => mlua::Value::Nil,
        Value::Bool(value) => mlua::Value::Boolean(value),
        Value::Int(value) => mlua::Value::Integer(value),
        Value::Float(value) => mlua::Value::Number(value),
        Value::Str(value) | Value::Text(value) => mlua::Value::String(lua.create_string(&*value)?),
    })
}

fn from_lua(value: mlua::Value) -> Result<Value<'static>> {
    Ok(match value {
        mlua::Value::Nil => Value::Null,
        mlua::Value::Boolean(value) => Value::Bool(value),
        mlua::Value::Integer(value) => Value::Int(value),
        mlua::Value::Number(value) => Value::Float(value),
        mlua::Value::String(value) => Value::Str(Cow::Owned(value.to_str()?.to_string())),
        other => bail!("a column cannot hold a value of type {}", other.type_name()),
    })
}

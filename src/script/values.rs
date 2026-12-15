//! The functions a program has for nested values: `json`, and those of `values.lua`.

use mlua::{Error, Lua, Table, Value};

use super::row::{from_lua, to_lua};
use crate::path::{self, Step};

const PRELUDE: &str = include_str!("values.lua");

/// Defines `json.encode()`, `json.decode()` and the functions of `values.lua` in `env`.
///
/// NOTE: `array` has to be in `env` already, as `values.lua` uses it.
pub fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    let json = lua.create_table()?;
    json.set(
        "encode",
        lua.create_function(|_, (value, pretty): (Value, Option<bool>)| {
            let value = from_lua(value, 0).map_err(|error| Error::runtime(format!("json.encode: {error}")))?;
            let text = match pretty {
                Some(true) => serde_json::to_string_pretty(&value),
                _ => serde_json::to_string(&value),
            };
            text.map_err(|error| Error::runtime(format!("json.encode: {error}")))
        })?,
    )?;
    json.set(
        "decode",
        lua.create_function(|lua, text: mlua::LuaString| {
            let value: crate::value::Value = serde_json::from_slice(&text.as_bytes())
                .map_err(|error| Error::runtime(format!("json.decode: {error}")))?;
            to_lua(lua, value)
        })?,
    )?;
    env.set("json", json)?;
    let steps = lua.create_function(|lua, text: String| {
        let steps = path::parse(&text).map_err(|error| Error::runtime(format!("bad path \"{text}\": {error}")))?;
        let list = lua.create_table()?;
        for step in steps {
            list.raw_push(match step {
                Step::Key(key) => Value::String(lua.create_string(key)?),
                Step::Index(index) if index >= 0 => Value::Integer(index + 1),
                Step::Index(index) => Value::Integer(index),
            })?;
        }
        Ok(list)
    })?;
    // `values.lua` reads `getmetatable` and `setmetatable` from a table of its own,
    // which a query's sandbox lacks. The functions it defines go to `env`.
    let scope = lua.create_table()?;
    for name in ["getmetatable", "setmetatable"] {
        scope.raw_set(name, lua.globals().get::<Value>(name)?)?;
    }
    let meta = lua.create_table()?;
    meta.set("__index", env)?;
    meta.set("__newindex", env)?;
    scope.set_metatable(Some(meta))?;
    lua.load(PRELUDE)
        .set_name("=values")
        .set_environment(scope)
        .call::<()>(steps)
}

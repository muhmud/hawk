//! Runs a Lua program that describes streams, then executes the streams it wrote.
//!
//! Glossary:
//!   stream   a lazy sequence of rows, e.g. `input:where("qty > 1")`
//!   node     one step of a stream: a source, a `where`, a `select`, a `match` or an
//!            `expect`
//!   rule     one condition of a `match` with its columns, e.g. `"qty > 1" { "id" }`
//!   session  the state shared by the streams of one program, including its outputs
//!   output   a stream registered with `write()`, and where it is written

mod plan;
mod row;
mod stream;

use std::rc::Rc;

use anyhow::{bail, Result};
use mlua::{ffi, Function, Lua, MultiValue, Table, Value};

use self::plan::Session;
use self::stream::Stream;
use crate::format::{Format, Source};

pub struct Program {
    /// The Lua chunk name: `@path` for a file, or `=name` for text given directly.
    pub name: String,
    pub text: String,
}

/// Runs `program` with `input` as its predefined stream. `header` says whether a
/// source opened by the program has a header row when the program does not say, and
/// may leave that to the source's format. `output` is the format of standard output, if one was chosen.
pub fn run(program: &Program, input: Source, header: Option<bool>, output: Option<Format>) -> Result<()> {
    let lua = Lua::new();
    forgive_nil(&lua)?;
    let env = lua.create_table()?;
    let session = Rc::new(Session::new(env.clone(), header, output));
    let input = Stream::source(&session, input);
    define(&lua, &env, &session, &input)?;
    match compile(&lua, program, &env)?.call::<Value>(())? {
        Value::Nil => {}
        Value::Table(columns) => input.select(&lua, columns)?.print(),
        Value::UserData(stream) if stream.is::<Stream>() => stream.borrow::<Stream>()?.print(),
        other => bail!(
            "expected the program to return a stream or a table of columns, got {}",
            other.type_name()
        ),
    }
    if !session.has_outputs() && session.derived.get() {
        eprintln!("hawk: warning: the program built a stream but did not return it or call write()");
    }
    session.execute()
}

/// Makes `nil` stand for a missing value: indexing it gives `nil`, and `<`, `<=`, `>` and
/// `>=` with it are false. A row that lacks `customer` then fails
/// `customer.country == "UK"` and `qty > 1` without raising an error.
///
/// NOTE: this applies to the whole Lua state, so a misspelt name in a comparison is
/// false and is not reported.
fn forgive_nil(lua: &Lua) -> mlua::Result<()> {
    let meta = lua.create_table()?;
    meta.set("__index", lua.create_function(|_, _: MultiValue| Ok(Value::Nil))?)?;
    let never = lua.create_function(|_, _: MultiValue| Ok(false))?;
    meta.set("__lt", &never)?;
    meta.set("__le", never)?;
    // SAFETY: the closure only moves values on the stack and sets a metatable, none of
    // which can raise a Lua error or unwind.
    unsafe {
        lua.exec_raw::<()>(meta, |state| {
            ffi::lua_pushnil(state);
            ffi::lua_insert(state, -2);
            ffi::lua_setmetatable(state, -2);
            ffi::lua_pop(state, 1);
        })
    }
}

/// Fills the program's environment. NOTE: `select` is defined here and not as a
/// global, as replacing Lua's own `select()` would break libraries the program loads.
fn define(lua: &Lua, env: &Table, session: &Rc<Session>, input: &Stream) -> mlua::Result<()> {
    let opened = session.clone();
    env.set(
        "source",
        lua.create_function(move |_, (path, options): (String, Option<Table>)| Stream::open(&opened, path, options))?,
    )?;
    env.set("input", input.clone())?;
    let stream = input.clone();
    env.set(
        "where",
        lua.create_function(move |lua, condition: Value| stream.filter(lua, condition))?,
    )?;
    let stream = input.clone();
    env.set(
        "expect",
        lua.create_function(move |_, names: Table| stream.expect(names))?,
    )?;
    let stream = input.clone();
    env.set(
        "match",
        lua.create_function(move |lua, condition: Value| stream.matched(lua, condition))?,
    )?;
    let stream = input.clone();
    env.set(
        "select",
        lua.create_function(move |lua, columns: Table| stream.select(lua, columns))?,
    )?;
    let stream = input.clone();
    env.set(
        "write",
        lua.create_function(move |_, (path, options): (Option<String>, Option<Table>)| stream.write(path, options))?,
    )?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))
}

/// Compiles the program as an expression if it is one, e.g. `{ "customer" }`, and
/// otherwise as a sequence of statements.
fn compile(lua: &Lua, program: &Program, env: &Table) -> mlua::Result<Function> {
    let load = |text: &str| {
        lua.load(text)
            .set_name(program.name.as_str())
            .set_environment(env.clone())
            .into_function()
    };
    load(&format!("return {}", program.text)).or_else(|_| load(&program.text))
}

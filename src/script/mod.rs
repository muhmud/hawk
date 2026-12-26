//! Runs a Lua program that describes streams, then executes the streams it wrote.
//!
//! Glossary:
//!   stream   a lazy sequence of rows, e.g. `input:where("qty > 1")`
//!   node     one step of a stream, e.g. a source, a `where` or a `select`
//!   rule     one condition of a `match` with its columns, e.g. `"qty > 1" { "id" }`
//!   session  the state shared by the streams of one program, including its outputs
//!   output   a stream registered with `write()`, and where it is written
//!   state    what the function given to `begin` returned, which the functions of later
//!            steps of that stream are passed after the row
//!   emit     the function that `map`, `finish` and `match` actions are passed after
//!            the state, which adds a row to the stream, e.g. `emit { total = 7 }`
//!   aggregate  what `sum("qty")` and the like return. A `select` with one among its
//!            columns gives a row for each group of rows, not for each row
//!   windowed   an aggregate that `:window()` was called on, or a function such as
//!            `lag("qty")`. A `select` with one gives a row for each row
//!   at       the global that describes the row being processed, e.g. `at.row`

mod client;
pub mod code;
mod crud;
mod database;
mod files;
mod fingerprint;
mod followed;
pub mod mcp;
mod merge;
mod mirror;
mod model;
pub mod parts;
mod peer;
pub mod plan;
mod reading;
mod remote;
pub mod repl;
mod row;
mod schema;
pub(super) mod serve;
mod sql;
mod star;
mod store;
mod stream;
mod text;
mod transactions;
mod typed;
mod values;
mod xmla;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{bail, Context, Result};
use mlua::{ffi, Error, Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value, Variadic};

use self::plan::Session;
use self::stream::{Aggregate, Descending, Pattern, Stream};
use crate::format::{Cursor, Format, Source};
use crate::group::Kind;
use crate::window::Function as WindowFunction;

/// The name under which the Lua registry holds the environment a program runs in.
const ENVIRONMENT: &str = "hawk.environment";

pub struct Program {
    /// The Lua chunk name: `@path` for a file, or `=name` for text given directly.
    pub name: String,
    pub text: String,
}

/// Runs `program` with `input` as its predefined stream. `header` says whether a
/// source opened by the program has a header row when the program does not say, and
/// may leave that to the source's format. `output` is the format of standard output, if one was chosen.
pub fn run(
    program: &Program,
    input: Source,
    header: Option<bool>,
    output: Option<Format>,
    vars: &[(String, String)],
    back: Option<(PathBuf, Option<Format>)>,
) -> Result<()> {
    run_then(program, input, header, output, vars, back, || Ok(None))
}

/// `run()`, which calls `up` once the program has run to its end, before it answers events.
/// `up` gives what `serve::run()` takes.
fn run_then(
    program: &Program,
    input: Source,
    header: Option<bool>,
    output: Option<Format>,
    vars: &[(String, String)],
    back: Option<(PathBuf, Option<Format>)>,
    up: impl FnOnce() -> Result<Option<crate::server::Left>>,
) -> Result<()> {
    let lua = Lua::new();
    // NOTE: Lua does not see the memory a userdata holds outside it, such as the
    // digits of a decimal, and its incremental collector lets millions of dead ones
    // pile up. The generational one collects them young.
    lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
    forgive_nil(&lua)?;
    let env = lua.create_table()?;
    let session = Rc::new(Session::new(env.clone(), header, output));
    if let Some((path, format)) = back.clone() {
        session.write_back(path, format);
    }
    let input = Stream::source(&session, input);
    define(&lua, &env, &session, &input)?;
    assign(&lua, &env, vars)?;
    beside(&lua, program)?;
    show(&lua, &input, compile(&lua, program, &env)?.call::<MultiValue>(())?)?;
    if !session.has_outputs() && session.derived.get() && !session.ran.get() {
        eprintln!("hawk: warning: the program built a stream but did not return it or call write()");
    }
    if session.written_back() > 1 {
        bail!(
            "-u writes one stream back into the file, and the program gave {}",
            session.written_back()
        );
    }
    session.execute()?;
    // A program that gives no stream leaves the file empty, as `sed -i -n` does.
    if let (Some((path, _)), 0) = (back, session.written_back()) {
        std::fs::write(&path, "").with_context(|| format!("cannot empty {}", path.display()))?;
    }
    session.forget();
    if crate::store::shared::are_several() {
        // The readers have yet to be given what the program did.
        crate::readers::synced()?;
    }
    serve::run(&lua, &session, up()?)?;
    Ok(())
}

/// Has `require()` give a Lua file the names that the program `env` is of sees, such as
/// `schema`, in place of Lua's own alone.
const REQUIRE: &str = r#"
local package, env = ...
local searchpath, loadfile, error = package.searchpath, loadfile, error
package.searchers[2] = function(name)
  local path, missing = searchpath(name, package.path)
  if not path then return missing end
  local run, wrong = loadfile(path, "t", env)
  if not run then error("cannot load " .. path .. ": " .. wrong, 0) end
  return run, path
end
"#;

/// Has `require()` look for a file beside `program`, if that is a file, before anywhere else.
fn beside(lua: &Lua, program: &Program) -> mlua::Result<()> {
    let directory = program.name.strip_prefix('@').and_then(|path| Path::new(path).parent());
    let directory = directory
        .map(|directory| directory.display().to_string())
        .unwrap_or_default();
    // Lua gives `?` and `;` a meaning in its path.
    if directory.is_empty() || directory.contains(['?', ';']) {
        return Ok(());
    }
    let package: Table = lua.globals().get("package")?;
    let path: String = package.get("path")?;
    package.set("path", format!("{directory}/?.lua;{directory}/?/init.lua;{path}"))
}

/// Shows what a program or a REPL entry returned. A stream is written to standard
/// output, a table selects those columns of `input`, and aggregates are selected from
/// `input` together, so `return sum("qty"), count()` gives one row. Other values are
/// printed as `print()` prints them, tab-separated, and count as a row for
/// `--exit-status`: a lone `false` gives status 1. A server is not shown, so that
/// `serve(address):model(...)` can be a whole program. A function, such as a lambda,
/// is a condition, so `|qty > 5|` is `match |qty > 5|`.
pub(super) fn show(lua: &Lua, input: &Stream, values: MultiValue) -> Result<()> {
    let values = values
        .into_iter()
        .map(|value| remote::local(lua, value))
        .collect::<mlua::Result<MultiValue>>()?;
    let stream = |value: &Value| {
        matches!(value, Value::Table(_)) || matches!(value, Value::UserData(data) if data.is::<Stream>())
    };
    let aggregate = |value: &Value| matches!(value, Value::UserData(data) if data.is::<Aggregate>());
    match values.len() {
        0 => {}
        1 if values[0].is_nil() || serve::is_server(&values[0]) => {}
        1 if matches!(values[0], Value::Function(_)) => {
            let condition = values.into_iter().next().unwrap_or(Value::Nil);
            input.matched(lua, condition, false)?.print();
        }
        1 if stream(&values[0]) => match values.into_iter().next() {
            Some(Value::Table(columns)) => input.select(lua, columns)?.print(),
            Some(Value::UserData(stream)) => stream.borrow::<Stream>()?.print(),
            _ => unreachable!(),
        },
        _ if values.iter().all(aggregate) => {
            let columns = lua.create_sequence_from(values)?;
            input.select(lua, columns)?.print();
        }
        _ if values.iter().any(|value| stream(value) || aggregate(value)) => {
            bail!("a program returns one stream, one table of columns, or aggregates, alone")
        }
        _ => {
            let empty = values.len() == 1 && values[0] == Value::Boolean(false);
            let mut line = Vec::new();
            for (position, value) in values.into_iter().enumerate() {
                if position > 0 {
                    line.push(b'\t');
                }
                line.extend_from_slice(&value.to_string()?.into_bytes());
            }
            line.push(b'\n');
            crate::io::returned(&line, empty)?;
        }
    }
    Ok(())
}

/// Gives the program each of `vars`, the names set with `-v`, as a global. The value
/// is read as a field of text input is, so `5` is a number and `007` is text.
fn assign(lua: &Lua, env: &Table, vars: &[(String, String)]) -> mlua::Result<()> {
    for (name, value) in vars {
        env.set(
            name.as_str(),
            row::to_lua(lua, crate::value::Value::Text(value.as_str().into()))?,
        )?;
    }
    Ok(())
}

/// The Lua object `env`, which reads environment variables: `env.HOME`. A variable
/// that is not set is nil, and a value is read as `-v` reads one.
struct Environment;

impl UserData for Environment {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, _, name: String| match std::env::var(&name) {
            Ok(value) => row::to_lua(lua, crate::value::Value::Text(value.into())),
            Err(_) => Ok(Value::Nil),
        });
    }
}

/// The registry key of the names that hawk's Lua reads as functions before a `|`; see
/// `functions()`.
///
/// NOTE: `HAWK_FUNCTIONS` in `lparser.c` of `vendor/lua-src` has to be the same.
const FUNCTIONS: &str = "hawk.functions";

/// The names a program starts with that hold functions: those of `env`, and Lua's own,
/// and `matching`, a `Pattern` that can be called. After one of them a `|` opens a
/// lambda, as in `where |qty > 1|`, and after any other name it is a bitwise or. Lua
/// adds the functions that the program defines.
fn functions(lua: &Lua, env: &Table) -> mlua::Result<Table> {
    let names = lua.create_table()?;
    for table in [env.clone(), lua.globals()] {
        for pair in table.pairs::<Value, Value>() {
            match pair? {
                (Value::String(name), Value::Function(_)) => names.raw_set(name, true)?,
                (Value::String(name), Value::UserData(data)) if data.is::<Pattern>() => names.raw_set(name, true)?,
                _ => {}
            }
        }
    }
    Ok(names)
}

/// Makes `nil` stand for a missing value: indexing it gives `nil`, and `<`, `<=`, `>` and
/// `>=` with it are false. A row that lacks `customer` then fails
/// `customer.country == "UK"` and `qty > 1` without raising an error. Ordering a string
/// against a value of another type is false in the same way, so `qty > 1` skips a row
/// whose `qty` is `n/a`.
///
/// NOTE: this applies to the whole Lua state, so a misspelt name in a comparison is
/// false and is not reported.
pub(super) fn forgive_nil(lua: &Lua) -> mlua::Result<()> {
    let meta = lua.create_table()?;
    meta.set("__index", lua.create_function(|_, _: MultiValue| Ok(Value::Nil))?)?;
    let never = lua.create_function(|_, _: MultiValue| Ok(false))?;
    meta.set("__lt", &never)?;
    meta.set("__le", never)?;
    // Lua orders two strings itself, so these are only called for a string and a
    // value of another type, such as the text `n/a` and a number. A typed value on
    // the other side is asked, as Lua would have asked it had the string not answered
    // first.
    let strings: Table = lua.load("return getmetatable('')").eval()?;
    for name in ["__lt", "__le"] {
        let order = lua.create_function(move |_, (a, b): (Value, Value)| {
            let typed = match (&a, &b) {
                (Value::UserData(typed), _) | (_, Value::UserData(typed)) => {
                    typed.metatable()?.get::<Option<Function>>(name)?
                }
                _ => None,
            };
            match typed {
                Some(order) => order.call::<bool>((a, b)),
                None => Ok(false),
            }
        })?;
        strings.set(name, order)?;
    }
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

/// Sets the global `$name` of `$env` to `$function`, in which `$stream` is a copy of
/// `$input`, as the stream functions that work on `input` are.
macro_rules! forward {
    ($env:expr, $lua:expr, $input:expr, $stream:ident, $name:literal, $function:expr) => {{
        let $stream = $input.clone();
        $env.set($name, $lua.create_function($function)?)?;
    }};
}

/// Fails for the arguments of a call of `function`, which takes `takes`, that are
/// `rest`, past those it takes, as in `sum("a", "b")`.
fn no_more(function: &str, takes: usize, rest: &Variadic<Value>) -> mlua::Result<()> {
    match (rest.is_empty(), takes) {
        (true, _) => Ok(()),
        (false, 0) => Err(mlua::Error::runtime(format!("{function}: takes no arguments"))),
        (false, 1) => Err(mlua::Error::runtime(format!(
            "{function}: takes one argument, not {}",
            rest.len() + 1
        ))),
        (false, takes) => Err(mlua::Error::runtime(format!(
            "{function}: takes at most {takes} arguments, not {}",
            rest.len() + takes
        ))),
    }
}

/// Gives `env` hawk's functions that have no effect but their result, such as the
/// aggregates, `desc()`, `like()` and `json`. A query sent to a model sees only these;
/// see `model`.
///
/// NOTE: a function added here can be called by any client of a model, so it must not
/// read or write files, the network, the process or the program's globals.
pub(super) fn pure(lua: &Lua, env: &Table) -> mlua::Result<()> {
    for kind in [
        Kind::Count,
        Kind::Sum,
        Kind::Avg,
        Kind::Min,
        Kind::Max,
        Kind::First,
        Kind::Last,
        Kind::CountDistinct,
        Kind::Stddev,
        Kind::Variance,
        Kind::Collect,
        Kind::All,
        Kind::Any,
    ] {
        env.set(
            kind.name(),
            lua.create_function(move |lua, (column, rest): (Value, Variadic<Value>)| {
                no_more(kind.name(), 1, &rest)?;
                Aggregate::new(lua, kind.clone(), column)
            })?,
        )?;
    }
    env.set(
        "median",
        lua.create_function(|lua, (column, rest): (Value, Variadic<Value>)| {
            no_more("median", 1, &rest)?;
            Aggregate::new(lua, Kind::Percentile(0.5), column)
        })?,
    )?;
    env.set(
        "percentile",
        lua.create_function(|lua, (column, fraction, rest): (Value, f64, Variadic<Value>)| {
            no_more("percentile", 2, &rest)?;
            match (0.0..=1.0).contains(&fraction) {
                true => Aggregate::new(lua, Kind::Percentile(fraction), column),
                false => Err(mlua::Error::runtime(
                    "percentile: the fraction is from 0 to 1, e.g. 0.95",
                )),
            }
        })?,
    )?;
    env.set(
        "string_agg",
        lua.create_function(
            |lua, (column, between, rest): (Value, Option<String>, Variadic<Value>)| {
                no_more("string_agg", 2, &rest)?;
                let between = between.as_deref().unwrap_or(",").into();
                Aggregate::new(lua, Kind::StringAgg(between), column)
            },
        )?,
    )?;
    env.set(
        "lag",
        lua.create_function(
            |lua, (column, rows, default, rest): (Value, Option<usize>, Value, Variadic<Value>)| {
                no_more("lag", 3, &rest)?;
                Aggregate::neighbour(lua, WindowFunction::Lag, column, rows, default)
            },
        )?,
    )?;
    env.set(
        "lead",
        lua.create_function(
            |lua, (column, rows, default, rest): (Value, Option<usize>, Value, Variadic<Value>)| {
                no_more("lead", 3, &rest)?;
                Aggregate::neighbour(lua, WindowFunction::Lead, column, rows, default)
            },
        )?,
    )?;
    for function in [WindowFunction::Nth(1), WindowFunction::LastValue] {
        env.set(
            function.name(),
            lua.create_function(move |lua, (column, rest): (Value, Variadic<Value>)| {
                no_more(function.name(), 1, &rest)?;
                Aggregate::end(lua, function.clone(), column)
            })?,
        )?;
    }
    env.set(
        "nth_value",
        lua.create_function(|lua, (column, nth, rest): (Value, i64, Variadic<Value>)| {
            no_more("nth_value", 2, &rest)?;
            Aggregate::nth(lua, column, nth)
        })?,
    )?;
    env.set(
        "ntile",
        lua.create_function(|_, (buckets, rest): (usize, Variadic<Value>)| {
            no_more("ntile", 1, &rest)?;
            match buckets {
                0 => Err(mlua::Error::runtime("ntile: needs at least 1 bucket")),
                buckets => Ok(Aggregate::place(WindowFunction::Ntile(buckets))),
            }
        })?,
    )?;
    for function in [
        WindowFunction::RowNumber,
        WindowFunction::Rank,
        WindowFunction::DenseRank,
        WindowFunction::PercentRank,
        WindowFunction::CumeDist,
    ] {
        env.set(
            function.name(),
            lua.create_function(move |_, rest: Variadic<Value>| {
                no_more(function.name(), 0, &rest)?;
                Ok(Aggregate::place(function.clone()))
            })?,
        )?;
    }
    env.set("unbounded", f64::INFINITY)?;
    env.set("null", Value::NULL)?;
    env.set(
        "has",
        lua.create_function(|_, (row, key): (Value, Value)| row::has(row, key))?,
    )?;
    env.set(
        "array",
        lua.create_function(|lua, items: Option<Table>| {
            let items = match items {
                Some(items) => items,
                None => lua.create_table()?,
            };
            items.set_metatable(Some(row::array_meta(lua)?))?;
            Ok(items)
        })?,
    )?;
    env.set(
        "nulls_first",
        lua.create_function(|lua, column: Value| {
            Descending::new(lua, "nulls_first", column, |direction| direction.nulls_first = true)
        })?,
    )?;
    text::define(lua, env)?;
    typed::define(lua, env)?;
    schema::define(lua, env)?;
    env.set("matching", Pattern::new(Value::Nil)?)?;
    env.set(
        "desc",
        lua.create_function(|lua, column: Value| {
            Descending::new(lua, "desc", column, |direction| direction.descending = true)
        })?,
    )?;
    values::define(lua, env)
}

/// The Lua of a thread that runs queries alone; see `reading`.
fn reader() -> Lua {
    let lua = Lua::new();
    lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
    forgive_nil(&lua).expect("a new Lua has its metatables");
    lua
}

/// Gives the env of `session`, a query's, the names a query sees besides the model's
/// streams: `from()` and `at` of its own, `pure()`, and Lua's functions that have no
/// effect. All but the first two are made once, and the env takes each when it is first
/// read. A library is taken as a copy, so a query that changes one changes only its own.
///
/// NOTE: a name added here can be used by any client of a model. Lua's `load`,
/// `require`, `pcall`, `getmetatable`, `rawset`, `io`, `os.execute` and the like stay
/// out, as they would let a query reach the program's names or outlive its limits.
pub(super) fn sandbox(lua: &Lua, session: &Rc<Session>) -> mlua::Result<()> {
    let env = session.env();
    let from = session.clone();
    env.set(
        "from",
        lua.create_function(move |_, rows: Table| Stream::from(&from, rows))?,
    )?;
    env.set("at", At(session.cursor.clone()))?;
    let meta = match lua.named_registry_value::<Option<Table>>(SANDBOX)? {
        Some(meta) => meta,
        None => {
            let names = lua.create_table()?;
            pure(lua, &names)?;
            library(lua, &names)?;
            let meta = lua.load(TAKE).set_name("=sandbox").call::<Table>(names)?;
            lua.set_named_registry_value(SANDBOX, &meta)?;
            meta
        }
    };
    env.set_metatable(Some(meta))
}

/// The registry key of the metatable that every sandbox's env has.
const SANDBOX: &str = "hawk.sandbox";

/// Gives that metatable for a table of the names.
const TAKE: &str = r#"
local names = ...
local pairs, rawset, type = pairs, rawset, type
local function copy(value)
  if type(value) ~= "table" then return value end
  local copied = {}
  for key, inner in pairs(value) do copied[key] = copy(inner) end
  return copied
end
return {
  __index = function(env, name)
    local value = copy(names[name])
    if value ~= nil then rawset(env, name, value) end
    return value
  end,
}
"#;

/// Sets in `env` Lua's functions that have no effect but their result, each library a
/// copy, as `sandbox()` describes.
pub(super) fn library(lua: &Lua, env: &Table) -> mlua::Result<()> {
    let globals = lua.globals();
    for name in [
        "assert", "error", "ipairs", "next", "pairs", "rawequal", "rawlen", "select", "tonumber", "tostring", "type",
    ] {
        env.set(name, globals.get::<Value>(name)?)?;
    }
    let libraries: [(&str, &[&str]); 5] = [
        ("math", &["randomseed"]),
        ("string", &["dump"]),
        ("table", &[]),
        ("utf8", &[]),
        ("os", &[]),
    ];
    for (name, left_out) in libraries {
        let library: Table = globals.get(name)?;
        let copy = lua.create_table()?;
        for pair in library.pairs::<String, Value>() {
            let (key, value) = pair?;
            let kept = match name {
                "os" => matches!(key.as_str(), "clock" | "date" | "difftime" | "time"),
                _ => !left_out.contains(&key.as_str()),
            };
            if kept {
                copy.set(key, value)?;
            }
        }
        env.set(name, copy)?;
    }
    Ok(())
}

/// Fills the program's environment. NOTE: `select` is defined here and not as a
/// global, as replacing Lua's own `select()` would break libraries the program loads.
///
/// NOTE: `hawk mcp` runs programs with these names less `files::DENIED`, so a name
/// added here that reaches stores, servers, the process or its environment has to be
/// added there.
pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>, input: &Stream) -> mlua::Result<()> {
    let opened = session.clone();
    env.set(
        "source",
        lua.create_function(move |_, (path, options): (String, Option<Table>)| Stream::open(&opened, path, options))?,
    )?;
    let session_of_from = session.clone();
    env.set(
        "from",
        lua.create_function(move |_, rows: Table| Stream::from(&session_of_from, rows))?,
    )?;
    env.set("input", input.clone())?;
    pure(lua, env)?;
    lua.set_named_registry_value(ENVIRONMENT, env)?;
    lua.set_named_registry_value(row::GLOBALS, env)?;
    let tostring: Function = lua.globals().get("tostring")?;
    let print = lua.create_function(move |_, values: MultiValue| {
        let mut line = Vec::new();
        for (position, value) in values.into_iter().enumerate() {
            if position > 0 {
                line.push(b'\t');
            }
            line.extend_from_slice(&tostring.call::<mlua::LuaString>(value)?.as_bytes());
        }
        line.push(b'\n');
        Ok(crate::io::print(&line)?)
    })?;
    env.set("print", print)?;
    let exit = lua.create_function(|_, status: Value| -> mlua::Result<()> {
        crate::io::exit(match status {
            Value::Nil | Value::Boolean(true) => 0,
            Value::Boolean(false) => 1,
            Value::Integer(status) => status as i32,
            other => {
                return Err(Error::runtime(format!(
                    "exit: expected a status, got {}",
                    other.type_name()
                )))
            }
        });
        Err(Error::runtime("exit"))
    })?;
    env.set("exit", &exit)?;
    // NOTE: these replace the functions of Lua's own `io` and `os` tables, which would
    // write around hawk's output and end the process without finishing the streams.
    let write = lua.create_function(|_, values: Variadic<mlua::LuaString>| {
        for value in values {
            crate::io::print(&value.as_bytes())?;
        }
        Ok(())
    })?;
    lua.globals().get::<Table>("io")?.set("write", write)?;
    lua.globals().get::<Table>("os")?.set("exit", exit)?;
    env.set("at", At(session.cursor.clone()))?;
    env.set("env", Environment)?;
    // The stream functions as globals, which work on `input`, e.g. `where |qty > 1|`
    // for `input:where(|qty > 1|)`. NOTE: each is a method of `Stream` too, which the
    // test `every_global_stream_function_is_a_method` checks.
    forward!(env, lua, input, stream, "where", move |lua,
                                                     (condition, helpers): (
        Value,
        Option<Table>
    )| stream
        .filter(lua, condition, helpers));
    forward!(env, lua, input, stream, "filter", move |lua,
                                                      (condition, helpers): (
        Value,
        Option<Table>
    )| stream
        .filter(lua, condition, helpers));
    forward!(env, lua, input, stream, "between", move |lua,
                                                       (start, stop): (
        Value,
        Value
    )| stream
        .between(lua, start, stop));
    forward!(env, lua, input, stream, "expect", move |_lua, names: Table| stream
        .expect(names));
    forward!(env, lua, input, stream, "match", move |lua, condition: Value| stream
        .matched(lua, condition, false));
    forward!(env, lua, input, stream, "match_all", move |lua, condition: Value| {
        stream.matched(lua, condition, true)
    });
    forward!(env, lua, input, stream, "begin", move |lua, function: Function| stream
        .begin(lua, function));
    forward!(env, lua, input, stream, "map", move |lua, change: Value| stream
        .map(lua, change));
    forward!(env, lua, input, stream, "update", move |lua, change: Value| stream
        .update(lua, change));
    forward!(env, lua, input, stream, "insert", move |lua, rows: Value| stream
        .insert(lua, rows));
    forward!(env, lua, input, stream, "merge", move |lua,
                                                     (other, options): (
        remote::Given,
        Table
    )| {
        stream.merge(lua, &other.0, options)
    });
    forward!(env, lua, input, stream, "drop", move |_lua, columns: Table| stream
        .drop(columns));
    forward!(env, lua, input, stream, "finish", move |lua, function: Function| stream
        .finish(lua, function));
    forward!(env, lua, input, stream, "stop", move |lua, condition: Value| stream
        .stop(lua, condition));
    forward!(
        env,
        lua,
        input,
        stream,
        "distinct",
        move |lua, columns: Option<Table>| stream.distinct(lua, columns)
    );
    forward!(env, lua, input, stream, "sort", move |lua, columns: Table| stream
        .sort(lua, columns));
    forward!(env, lua, input, stream, "summarize", move |_lua,
                                                         statistics: Option<
        Table,
    >| {
        stream.summarize(statistics)
    });
    forward!(env, lua, input, stream, "reduce", move |lua,
                                                      (start, function): (
        Value,
        Function
    )| {
        stream.reduce(lua, start, function)
    });
    forward!(env, lua, input, stream, "head", move |_lua, count: u64| Ok(
        stream.head(count)
    ));
    forward!(env, lua, input, stream, "live", move |_lua, options: Option<Table>| {
        stream.live(options)
    });
    forward!(env, lua, input, stream, "threads", move |_lua, count: i64| stream
        .threads(count));
    forward!(env, lua, input, stream, "skip", move |_lua, count: u64| Ok(
        stream.skip(count)
    ));
    forward!(env, lua, input, stream, "tail", move |_lua, count: usize| Ok(
        stream.tail(count)
    ));
    forward!(env, lua, input, stream, "sample", move |_lua,
                                                      (amount, seed): (
        Value,
        Option<u64>
    )| {
        stream.sample(amount, seed)
    });
    forward!(env, lua, input, stream, "snapshot", move |_lua, (): ()| Ok(
        stream.snapshot()
    ));
    forward!(env, lua, input, stream, "pivot", move |lua, options: Table| stream
        .pivot(lua, options));
    forward!(env, lua, input, stream, "unpivot", move |_lua, options: Table| stream
        .unpivot(options));
    forward!(env, lua, input, stream, "unnest", move |_lua,
                                                      (column, options): (
        String,
        Option<Table>
    )| {
        stream.unnest(column, options)
    });
    for (name, kind) in stream::JOINS {
        let stream = input.clone();
        env.set(
            name,
            lua.create_function(
                move |lua, (other, keys, renames): (remote::Given, Value, Option<Table>)| {
                    stream.join(lua, name, kind, &other.0, keys, renames)
                },
            )?,
        )?;
    }
    forward!(env, lua, input, stream, "select", move |lua, columns: Table| stream
        .select(lua, columns));
    forward!(env, lua, input, stream, "write", move |lua,
                                                     (path, options): (
        Value,
        Option<Table>
    )| {
        stream.write(lua, path, options)
    });
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))?;
    lua.load(REQUIRE)
        .set_name("=require")
        .call::<()>((lua.globals().get::<Table>("package")?, env))?;
    serve::define(lua, env)?;
    parts::define(lua, env)?;
    store::define(lua, env, session)?;
    star::define(lua, env)?;
    peer::define(lua, env, session)?;
    mirror::define(lua, env, session)?;
    transactions::define(lua, env)?;
    lua.set_named_registry_value(FUNCTIONS, functions(lua, env)?)
}

/// The Lua object `at`, which describes the row being processed. After the last row of
/// a source it keeps describing that row, so `at.row` in a `finish` is the row count.
struct At(Rc<Cursor>);

impl UserData for At {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: String| match key.as_str() {
            "row" => Ok(Value::Integer(this.0.row() as i64)),
            "input_row" => Ok(Value::Integer(this.0.input_row() as i64)),
            "input" => match this.0.input() {
                Some(input) => Ok(Value::String(lua.create_string(input)?)),
                None => Ok(Value::Nil),
            },
            _ => Err(mlua::Error::runtime(format!(
                "at has no \"{key}\"; it has row, input_row and input"
            ))),
        });
    }
}

/// Compiles the program as an expression if it is one, e.g. `{ "customer" }`, and
/// otherwise as a sequence of statements. A program that starts with a lambda is a
/// `match`, so `|qty > 5| { "id" } |qty < 2| { "id" }` chains as `match` does, and one
/// that starts with a table is a `select`, so `{ "id" }:sort { "id" }` chains too. No
/// Lua statement can start with either.
pub(super) fn compile(lua: &Lua, program: &Program, env: &Table) -> mlua::Result<Function> {
    let load = |text: &str| {
        lua.load(text)
            .set_name(program.name.as_str())
            .set_environment(env.clone())
            .into_function()
    };
    let text = match program.text.trim_start().chars().next() {
        Some('|') => format!("match {}", program.text),
        Some('{') => format!("select {}", program.text),
        _ => program.text.clone(),
    };
    load(&format!("return {text}")).or_else(|_| load(&text))
}

/// An error as a person sees it, without Lua's stack traceback.
pub fn message(error: &anyhow::Error) -> String {
    // Lua adds to the message, e.g. `runtime error: cancelled`.
    let cancelled = |cause: String| {
        let first = cause.lines().next().unwrap_or_default();
        first.rsplit(": ").next() == Some(crate::io::CANCELLED)
    };
    if error.chain().any(|cause| cancelled(cause.to_string())) {
        return crate::io::CANCELLED.to_string();
    }
    let error = format!("{error:#}");
    error.split("\nstack traceback:").next().unwrap_or(&error).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A global made by `forward!` must be a method of `Stream` too, so that
    /// `where |qty > 1|` and `input:where(|qty > 1|)` both work.
    #[test]
    fn every_global_stream_function_is_a_method() {
        const CALL: &str = "forward!(env, lua, input, stream, \"";
        let source = include_str!("mod.rs");
        let names: Vec<&str> = source
            .match_indices(CALL)
            .filter_map(|(at, _)| source[at + CALL.len()..].split('"').next())
            .filter(|name| !name.is_empty() && name.chars().all(|letter| letter.is_ascii_lowercase() || letter == '_'))
            .collect();
        assert!(names.len() > 20, "{names:?}");
        let lua = Lua::new();
        let env = lua.create_table().unwrap();
        let session = Rc::new(Session::new(env.clone(), None, None));
        let input = Stream::source(&session, Source::default());
        define(&lua, &env, &session, &input).unwrap();
        for name in names {
            let global: Value = env.raw_get(name).unwrap();
            assert!(matches!(global, Value::Function(_)), "{name} is not a global function");
            let method: Value = lua
                .load(format!("return input.{name}"))
                .set_environment(env.clone())
                .eval()
                .unwrap();
            assert!(
                matches!(method, Value::Function(_)),
                "{name} is not a method of a stream"
            );
        }
    }
}

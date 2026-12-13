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
//!   emit     the function that `update`, `finish` and `match` actions are passed after
//!            the state, which adds a row to the stream, e.g. `emit { total = 7 }`
//!   aggregate  what `sum("qty")` and the like return. A `select` with one among its
//!            columns gives a row for each group of rows, not for each row
//!   windowed   an aggregate that `:window()` was called on, or a function such as
//!            `lag("qty")`. A `select` with one gives a row for each row
//!   at       the global that describes the row being processed, e.g. `at.row`

mod plan;
pub mod repl;
mod row;
mod stream;
mod text;
mod typed;
mod values;

use std::rc::Rc;

use anyhow::{bail, Result};
use mlua::{ffi, Error, Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value, Variadic};

use self::plan::Session;
use self::stream::{Aggregate, Descending, Stream};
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
) -> Result<()> {
    let lua = Lua::new();
    // NOTE: Lua does not see the memory a userdata holds outside it, such as the
    // digits of a decimal, and its incremental collector lets millions of dead ones
    // pile up. The generational one collects them young.
    lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
    forgive_nil(&lua)?;
    let env = lua.create_table()?;
    let session = Rc::new(Session::new(env.clone(), header, output));
    let input = Stream::source(&session, input);
    define(&lua, &env, &session, &input)?;
    assign(&lua, &env, vars)?;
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

/// The names a program starts with that hold functions: those of `env`, and Lua's own.
/// After one of them a `|` opens a lambda, as in `where |qty > 1|`, and after any
/// other name it is a bitwise or. Lua adds the functions that the program defines.
fn functions(lua: &Lua, env: &Table) -> mlua::Result<Table> {
    let names = lua.create_table()?;
    for table in [env.clone(), lua.globals()] {
        for pair in table.pairs::<Value, Value>() {
            if let (Value::String(name), Value::Function(_)) = pair? {
                names.raw_set(name, true)?;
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
fn forgive_nil(lua: &Lua) -> mlua::Result<()> {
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
        "between",
        lua.create_function(move |lua, (start, stop): (Value, Value)| stream.between(lua, start, stop))?,
    )?;
    let stream = input.clone();
    env.set(
        "expect",
        lua.create_function(move |_, names: Table| stream.expect(names))?,
    )?;
    let stream = input.clone();
    env.set(
        "match",
        lua.create_function(move |lua, condition: Value| stream.matched(lua, condition, false))?,
    )?;
    let stream = input.clone();
    env.set(
        "match_all",
        lua.create_function(move |lua, condition: Value| stream.matched(lua, condition, true))?,
    )?;
    let stream = input.clone();
    env.set(
        "begin",
        lua.create_function(move |lua, function: Function| stream.begin(lua, function))?,
    )?;
    let stream = input.clone();
    env.set(
        "update",
        lua.create_function(move |lua, change: Value| stream.updated(lua, change))?,
    )?;
    let stream = input.clone();
    env.set(
        "drop",
        lua.create_function(move |_, columns: Table| stream.drop(columns))?,
    )?;
    let stream = input.clone();
    env.set(
        "finish",
        lua.create_function(move |lua, function: Function| stream.finish(lua, function))?,
    )?;
    let stream = input.clone();
    env.set(
        "stop",
        lua.create_function(move |lua, condition: Value| stream.stop(lua, condition))?,
    )?;
    let stream = input.clone();
    env.set(
        "distinct",
        lua.create_function(move |lua, columns: Option<Table>| stream.distinct(lua, columns))?,
    )?;
    let stream = input.clone();
    env.set(
        "sort",
        lua.create_function(move |lua, columns: Table| stream.sort(lua, columns))?,
    )?;
    let stream = input.clone();
    env.set(
        "reduce",
        lua.create_function(move |lua, (start, function): (Value, Function)| stream.reduce(lua, start, function))?,
    )?;
    let stream = input.clone();
    env.set(
        "head",
        lua.create_function(move |_, count: u64| Ok(stream.head(count)))?,
    )?;
    let stream = input.clone();
    env.set(
        "threads",
        lua.create_function(move |_, count: i64| stream.threads(count))?,
    )?;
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
            lua.create_function(move |lua, column: Value| Aggregate::new(lua, kind, column))?,
        )?;
    }
    env.set(
        "median",
        lua.create_function(|lua, column: Value| Aggregate::new(lua, Kind::Percentile(0.5), column))?,
    )?;
    env.set(
        "percentile",
        lua.create_function(
            |lua, (column, fraction): (Value, f64)| match (0.0..=1.0).contains(&fraction) {
                true => Aggregate::new(lua, Kind::Percentile(fraction), column),
                false => Err(mlua::Error::runtime(
                    "percentile: the fraction is from 0 to 1, e.g. 0.95",
                )),
            },
        )?,
    )?;
    env.set(
        "string_agg",
        lua.create_function(|lua, (column, between): (Value, Option<String>)| {
            // Leaked so that `Kind` stays `Copy`. A program makes a handful of these.
            let between: &'static str = Box::leak(between.unwrap_or_else(|| ",".to_string()).into_boxed_str());
            Aggregate::new(lua, Kind::StringAgg(between), column)
        })?,
    )?;
    env.set(
        "lag",
        lua.create_function(|lua, (column, rows, default): (Value, Option<usize>, Value)| {
            Aggregate::neighbour(lua, WindowFunction::Lag, column, rows, default)
        })?,
    )?;
    env.set(
        "lead",
        lua.create_function(|lua, (column, rows, default): (Value, Option<usize>, Value)| {
            Aggregate::neighbour(lua, WindowFunction::Lead, column, rows, default)
        })?,
    )?;
    lua.set_named_registry_value(ENVIRONMENT, env)?;
    for function in [WindowFunction::Nth(1), WindowFunction::LastValue] {
        env.set(
            function.name(),
            lua.create_function(move |lua, column: Value| Aggregate::end(lua, function, column))?,
        )?;
    }
    env.set(
        "nth_value",
        lua.create_function(|lua, (column, nth): (Value, i64)| Aggregate::nth(lua, column, nth))?,
    )?;
    env.set(
        "ntile",
        lua.create_function(|_, buckets: usize| match buckets {
            0 => Err(mlua::Error::runtime("ntile: needs at least 1 bucket")),
            buckets => Ok(Aggregate::place(WindowFunction::Ntile(buckets))),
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
            lua.create_function(move |_, ()| Ok(Aggregate::place(function)))?,
        )?;
    }
    env.set("unbounded", f64::INFINITY)?;
    lua.set_named_registry_value(row::GLOBALS, env)?;
    env.set("null", Value::NULL)?;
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
    let stream = input.clone();
    env.set(
        "skip",
        lua.create_function(move |_, count: u64| Ok(stream.skip(count)))?,
    )?;
    let stream = input.clone();
    env.set(
        "tail",
        lua.create_function(move |_, count: usize| Ok(stream.tail(count)))?,
    )?;
    let stream = input.clone();
    env.set(
        "sample",
        lua.create_function(move |_, (amount, seed): (Value, Option<u64>)| stream.sample(amount, seed))?,
    )?;
    text::define(lua, env)?;
    let stream = input.clone();
    env.set("snapshot", lua.create_function(move |_, ()| Ok(stream.snapshot()))?)?;
    let stream = input.clone();
    env.set(
        "pivot",
        lua.create_function(move |lua, options: Table| stream.pivot(lua, options))?,
    )?;
    let stream = input.clone();
    env.set(
        "unpivot",
        lua.create_function(move |_, options: Table| stream.unpivot(options))?,
    )?;
    let stream = input.clone();
    env.set(
        "unnest",
        lua.create_function(move |_, (column, options): (String, Option<Table>)| stream.unnest(column, options))?,
    )?;
    let stream = input.clone();
    env.set(
        "join",
        lua.create_function(move |lua, (other, options): (mlua::UserDataRef<Stream>, Value)| {
            stream.join(lua, &other, options)
        })?,
    )?;
    typed::define(lua, env)?;
    env.set(
        "desc",
        lua.create_function(|lua, column: Value| {
            Descending::new(lua, "desc", column, |direction| direction.descending = true)
        })?,
    )?;
    env.set("at", At(session.cursor.clone()))?;
    env.set("env", Environment)?;
    let stream = input.clone();
    env.set(
        "select",
        lua.create_function(move |lua, columns: Table| stream.select(lua, columns))?,
    )?;
    let stream = input.clone();
    env.set(
        "write",
        lua.create_function(move |lua, (path, options): (Value, Option<Table>)| stream.write(lua, path, options))?,
    )?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))?;
    values::define(lua, env)?;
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

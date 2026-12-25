//! The streams of a remote table: `connect(url):table("orders"):rows()` takes the steps
//! that a stream does, and the server runs them when the rows are needed.
//!
//! Glossary:
//!   source  the steps as the Lua that made them, e.g.
//!           `_1:rows():where(|qty > 5|):head(_2)`, in pieces
//!   held    a value that the source names, such as `_1`, and that is sent beside it, so
//!           that the text of a program stays the same as its values change
//!
//! NOTE: a step is written again from the values it was given, so each kind of value that
//! a stream's methods take needs a case in `Source::value()`.

use mlua::{
    AnyUserData, FromLua, Function, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods, UserDataRef, Value,
};

use super::code::Code;
use super::peer::{Connection, RemoteTable};
use super::plan::SelectExpr;
use super::row::{self, from_lua};
use super::stream::{Aggregate, Descending, Pattern, Stream};
use crate::group::Kind;
use crate::matching::{Matcher, Test};
use crate::window::{Exclude, Function as WindowFunction, Unit, RANGE_SCALE};
use crate::wire::{Param, Program, Request};

/// The methods of `Stream` that the server runs.
/// NOTE: a method added to `Stream` has to be added here or to `HERE`.
const STEPS: [&str; 40] = [
    "where",
    "filter",
    "between",
    "select",
    "match",
    "match_all",
    "begin",
    "map",
    "update",
    "insert",
    "merge",
    "drop",
    "format",
    "finish",
    "distinct",
    "sort",
    "summarize",
    "join",
    "left_join",
    "right_join",
    "full_join",
    "semi_join",
    "anti_join",
    "cross_join",
    "concat",
    "union",
    "intersect",
    "except",
    "pivot",
    "unpivot",
    "unnest",
    "skip",
    "tail",
    "sample",
    "rollup",
    "cube",
    "grouping_sets",
    "head",
    "stop",
    "expect",
];

/// Those that this hawk runs, over the rows that the server gives.
const HERE: [&str; 5] = ["write", "each", "reduce", "threads", "schema"];

/// The rows of a remote table after the steps of `source`. Each use runs them again.
pub(super) struct RemoteStream {
    connection: Connection,
    source: Source,
}

impl RemoteStream {
    /// `remote:rows([options])`.
    pub fn new(lua: &Lua, connection: &Connection, table: &str, options: Option<Table>) -> mlua::Result<RemoteStream> {
        let mut source = Source::default();
        source.hold(Param::Table(table.to_string()));
        source.text(":rows");
        source.arguments(lua, connection, options.into_iter().map(Value::Table).collect())?;
        Ok(RemoteStream {
            connection: connection.clone(),
            source,
        })
    }

    /// The stream after one more step: the method called `name`, or with none, a call of
    /// the stream itself.
    fn step(&self, lua: &Lua, name: Option<&str>, arguments: MultiValue) -> mlua::Result<RemoteStream> {
        let mut source = self.source.clone();
        if let Some(name) = name {
            source.text(":");
            source.text(name);
        }
        source
            .arguments(lua, &self.connection, arguments)
            .map_err(|error| mlua::Error::runtime(format!("{}: {}", name.unwrap_or("a call"), plain(&error))))?;
        Ok(RemoteStream {
            connection: self.connection.clone(),
            source,
        })
    }

    /// The rows, held here.
    pub fn stream(&self) -> mlua::Result<Stream> {
        self.connection.stream("rows", &self.source.request(""))
    }
}

impl UserData for RemoteStream {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for name in STEPS {
            methods.add_method(name, move |lua, this, arguments: MultiValue| {
                this.step(lua, Some(name), arguments)
            });
        }
        for name in HERE {
            methods.add_method(name, move |lua, this, arguments: MultiValue| {
                let stream = lua.create_userdata(this.stream()?)?;
                stream.call_method::<MultiValue>(name, arguments)
            });
        }
        // `remote:snapshot()`: the rows as a stream of this program, or for a pipelined
        // remote, a `Pending` that gives it.
        methods.add_method("snapshot", |lua, this, ()| {
            this.connection.send(lua, "snapshot", &this.source.request(""))
        });
        methods.add_method("explain", |lua, this, ()| {
            this.connection.send(lua, "explain", &this.source.request(":explain()"))
        });
        methods.add_meta_method(mlua::MetaMethod::Call, |lua, this, arguments: MultiValue| {
            this.step(lua, None, arguments)
        });
    }
}

#[derive(Clone)]
enum Piece {
    Text(String),
    Held(Param),
}

#[derive(Clone, Default)]
struct Source(Vec<Piece>);

impl Source {
    fn text(&mut self, text: &str) {
        match self.0.last_mut() {
            Some(Piece::Text(last)) => last.push_str(text),
            _ => self.0.push(Piece::Text(text.to_string())),
        }
    }

    fn hold(&mut self, param: Param) {
        self.0.push(Piece::Held(param));
    }

    /// The program that gives the stream, with `last` after its steps.
    fn request(&self, last: &str) -> Request {
        let mut text = "function() return ".to_string();
        let mut held = Vec::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(piece) => text.push_str(piece),
                Piece::Held(param) => {
                    let name = format!("_{}", held.len() + 1);
                    text.push_str(&name);
                    held.push((name, param.clone()));
                }
            }
        }
        text.push_str(last);
        text.push_str(" end");
        Request::Run {
            program: Program::Function(text.into(), held),
            params: Vec::new(),
            prepare: None,
            writes: false,
        }
    }

    fn arguments(&mut self, lua: &Lua, connection: &Connection, arguments: MultiValue) -> mlua::Result<()> {
        self.text("(");
        for (at, argument) in arguments.into_iter().enumerate() {
            if at > 0 {
                self.text(", ");
            }
            match argument {
                // It may differ from one run to the next, as a limit does.
                Value::Integer(number) => self.hold(Param::Value(crate::value::Value::Int(number))),
                argument => self.value(lua, connection, argument)?,
            }
        }
        self.text(")");
        Ok(())
    }

    fn value(&mut self, lua: &Lua, connection: &Connection, value: Value) -> mlua::Result<()> {
        match value {
            Value::Nil => self.text("nil"),
            Value::Boolean(value) => self.text(if value { "true" } else { "false" }),
            Value::Integer(number) => self.text(&number.to_string()),
            Value::String(text) => self.text(&quoted(&text.as_bytes())),
            Value::Function(function) => self.function(lua, connection, &function)?,
            Value::Table(table) => {
                let listed = table.raw_len();
                self.text("{ ");
                for pair in table.pairs::<Value, Value>() {
                    let (key, value) = pair?;
                    if !matches!(key, Value::Integer(key) if key >= 1 && key as usize <= listed) {
                        self.text("[");
                        self.value(lua, connection, key)?;
                        self.text("] = ");
                    }
                    self.value(lua, connection, value)?;
                    self.text(", ");
                }
                self.text("}");
            }
            Value::UserData(data) if data.is::<Aggregate>() => {
                self.expression(lua, connection, &data.borrow::<Aggregate>()?.0)?
            }
            Value::UserData(data) if data.is::<Descending>() => {
                let ordered = data.borrow::<Descending>()?;
                let Descending(column, direction) = &*ordered;
                self.key(lua, connection, column, direction.descending, direction.nulls_first)?;
            }
            Value::UserData(data) if data.is::<Pattern>() => self.pattern(&data.borrow::<Pattern>()?.0)?,
            Value::UserData(data) if data.is::<RemoteStream>() => {
                let other = data.borrow::<RemoteStream>()?;
                if !other.connection.same(connection) {
                    return Err(mlua::Error::runtime(
                        "the other stream is of another server; take one of them here with snapshot()",
                    ));
                }
                self.0.extend(other.source.0.iter().cloned());
            }
            Value::UserData(data) if data.is::<Stream>() => {
                return Err(mlua::Error::runtime(
                    "the other stream is of this program; take the server's here with snapshot()",
                ))
            }
            Value::UserData(data) if data.is::<RemoteTable>() => {
                self.hold(connection.param("an argument", Value::UserData(data))?)
            }
            value => {
                let kind = kind(&value);
                let value = from_lua(value, 0).map_err(|_| {
                    mlua::Error::runtime(format!("{kind} cannot be sent; write the step in a function for run()"))
                })?;
                self.hold(Param::Value(value));
            }
        }
        Ok(())
    }

    /// `function` as it was written, where the locals it reads are locals again.
    fn function(&mut self, lua: &Lua, connection: &Connection, function: &Function) -> mlua::Result<()> {
        let portable = row::portable_lambda(lua, function)?;
        if portable.captured.is_empty() {
            self.text(&portable.text);
            return Ok(());
        }
        let captured = connection.captured(portable.captured)?;
        let (names, params): (Vec<String>, Vec<Param>) = captured.into_iter().unzip();
        self.text(&format!("(function() local {} = ", names.join(", ")));
        for (at, param) in params.into_iter().enumerate() {
            if at > 0 {
                self.text(", ");
            }
            self.hold(param);
        }
        self.text(&format!(" return {} end)()", portable.text));
        Ok(())
    }

    fn code(&mut self, lua: &Lua, connection: &Connection, code: &Code) -> mlua::Result<()> {
        match code {
            Code::Lua(function) => match function.text() {
                Some(text) => self.text(&quoted(text.as_bytes())),
                None => self.function(lua, connection, function.function())?,
            },
            Code::Rust(_) | Code::Native(_) => unreachable!("a program in Lua has Lua functions"),
        }
        Ok(())
    }

    /// A column to order by, with `desc()` and `nulls_first()` around it.
    fn key(
        &mut self,
        lua: &Lua,
        connection: &Connection,
        column: &SelectExpr,
        descending: bool,
        nulls_first: bool,
    ) -> mlua::Result<()> {
        for (asked, name) in [(nulls_first, "nulls_first("), (descending, "desc(")] {
            if asked {
                self.text(name);
            }
        }
        self.expression(lua, connection, column)?;
        self.text(match usize::from(descending) + usize::from(nulls_first) {
            0 => "",
            1 => ")",
            _ => "))",
        });
        Ok(())
    }

    fn pattern(&mut self, matcher: &Matcher) -> mlua::Result<()> {
        let Test::Regex(regex) = &*matcher.test else {
            return Err(mlua::Error::runtime(
                "matching() with a function cannot be sent; write the step in a function for run()",
            ));
        };
        self.text(&format!("matching({})", quoted(regex.as_str().as_bytes())));
        if let Some(template) = &matcher.template {
            self.text(&format!(":as({})", quoted(template.as_bytes())));
        }
        Ok(())
    }

    fn expression(&mut self, lua: &Lua, connection: &Connection, column: &SelectExpr) -> mlua::Result<()> {
        match column {
            SelectExpr::Name(name) => self.text(&quoted(name.as_bytes())),
            SelectExpr::Position(position) => self.text(&(position + 1).to_string()),
            SelectExpr::FromEnd(position) => self.text(&format!("-{position}")),
            SelectExpr::Whole => self.text("0"),
            SelectExpr::Compute(code) => self.code(lua, connection, code)?,
            SelectExpr::Matching(matcher) => self.pattern(matcher)?,
            SelectExpr::Filtered(..) => unreachable!("only an aggregate is filtered"),
            SelectExpr::Aggregate(function, of, frame) => {
                let (test, of) = match of.as_deref() {
                    Some(SelectExpr::Filtered(test, of)) => (Some(test), of.as_deref()),
                    of => (None, of),
                };
                // `first_value()` is `nth_value()` of 1, and takes no number.
                self.text(function.name());
                self.text("(");
                if let Some(of) = of {
                    self.expression(lua, connection, of)?;
                }
                match function {
                    WindowFunction::Aggregate(Kind::Percentile(fraction)) if function.name() == "percentile" => {
                        self.text(", ");
                        self.hold(Param::Value(crate::value::Value::Float(*fraction)));
                    }
                    WindowFunction::Aggregate(Kind::StringAgg(between)) => {
                        self.text(&format!(", {}", quoted(between.as_bytes())))
                    }
                    WindowFunction::Lag(rows) | WindowFunction::Lead(rows) => {
                        self.text(&format!(", {rows}, "));
                        let default = frame.as_ref().map(|frame| frame.default.clone());
                        self.hold(Param::Value(default.unwrap_or(crate::value::Value::Null)));
                    }
                    WindowFunction::Ntile(buckets) => self.text(&buckets.to_string()),
                    WindowFunction::Nth(nth) if *nth != 1 => self.text(&format!(", {nth}")),
                    WindowFunction::NthLast(nth) => self.text(&format!(", -{nth}")),
                    _ => {}
                }
                self.text(")");
                if let Some(test) = test {
                    self.text(":where(");
                    self.code(lua, connection, test)?;
                    self.text(")");
                }
                if let Some(frame) = frame {
                    self.frame(lua, connection, function, frame)?;
                }
            }
        }
        Ok(())
    }

    /// `frame` as the options of `window()`.
    fn frame(
        &mut self,
        lua: &Lua,
        connection: &Connection,
        function: &WindowFunction,
        frame: &super::plan::Frame,
    ) -> mlua::Result<()> {
        self.text(":window({ by = { ");
        for column in &frame.by {
            self.expression(lua, connection, column)?;
            self.text(", ");
        }
        self.text("}, order = { ");
        for (column, direction) in &frame.order {
            self.key(lua, connection, column, direction.descending, direction.nulls_first)?;
            self.text(", ");
        }
        self.text("}, ");
        if function.framed() {
            let distance = |distance: Option<i64>| match (distance, frame.unit) {
                (None, _) => "unbounded".to_string(),
                (Some(distance), Unit::Range) => (distance as f64 / RANGE_SCALE).to_string(),
                (Some(distance), _) => distance.to_string(),
            };
            let before = frame.start.map(|start| -start);
            self.text(&match (frame.start, frame.end) {
                (_, Some(end)) if end < 0 => {
                    format!("preceding = {{ {}, {} }}, ", distance(before), distance(Some(-end)))
                }
                (Some(start), end) if start > 0 => {
                    format!("following = {{ {}, {} }}, ", distance(Some(start)), distance(end))
                }
                (_, end) => format!("preceding = {}, following = {}, ", distance(before), distance(end)),
            });
            self.text(match frame.unit {
                Unit::Rows => "unit = \"rows\", ",
                Unit::Groups => "unit = \"groups\", ",
                Unit::Range => "unit = \"range\", ",
            });
            self.text(match frame.exclude {
                Exclude::Nothing => "",
                Exclude::Current => "exclude = \"current\", ",
                Exclude::Group => "exclude = \"group\", ",
                Exclude::Ties => "exclude = \"ties\", ",
            });
        }
        if frame.ignore_nulls {
            self.text("ignore_nulls = true, ");
        }
        self.text("})");
        Ok(())
    }
}

/// `text` as a Lua string.
fn quoted(text: &[u8]) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for part in text.utf8_chunks() {
        for letter in part.valid().chars() {
            match letter {
                '"' | '\\' => out.extend(['\\', letter]),
                '\0'..='\x1f' | '\x7f' => out.push_str(&format!("\\{:03}", letter as u32)),
                letter => out.push(letter),
            }
        }
        for byte in part.invalid() {
            out.push_str(&format!("\\{byte:03}"));
        }
    }
    out.push('"');
    out
}

fn kind(value: &Value) -> String {
    match value {
        Value::UserData(data) => match data.type_name() {
            Ok(name) => format!("a {}", name.to_string_lossy()),
            _ => "such a value".to_string(),
        },
        value => format!("a {}", value.type_name()),
    }
}

/// The message of `error`, without what `Error::runtime()` puts before it.
pub(super) fn plain(error: &mlua::Error) -> String {
    let text = error.to_string();
    text.strip_prefix("runtime error: ").unwrap_or(&text).to_string()
}

/// The rows of `data` if it is a remote stream.
pub(super) fn taken(data: &AnyUserData) -> Option<mlua::Result<Stream>> {
    data.borrow::<RemoteStream>().ok().map(|remote| remote.stream())
}

/// `value`, or if it is a remote stream, a stream of its rows.
pub(super) fn local(lua: &Lua, value: Value) -> mlua::Result<Value> {
    match &value {
        Value::UserData(data) => match taken(data) {
            Some(stream) => lua.create_userdata(stream?).map(Value::UserData),
            None => Ok(value),
        },
        _ => Ok(value),
    }
}

/// A stream given to a method of another, which may be a remote one.
pub(super) struct Given(pub Stream);

impl FromLua for Given {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Given> {
        let stream = UserDataRef::<Stream>::from_lua(local(lua, value)?, lua)?;
        Ok(Given(stream.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quoted_string_reads_back_as_it_was() {
        let lua = Lua::new();
        for text in [&b"a \"b\" \\n"[..], b"line\nnext\x001", "é ü".as_bytes(), b"\xff\xfe1"] {
            let read: mlua::LuaString = lua.load(quoted(text)).eval().unwrap();
            assert_eq!(&*read.as_bytes(), text);
        }
    }
}

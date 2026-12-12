use std::path::PathBuf;
use std::rc::Rc;

use mlua::{Error, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};

use super::plan::{MatchOutput, MatchRule, Node, SelectColumn, SelectExpr, Session};
use super::row::RowFunction;
use crate::format::{Format, Source};
use crate::io::{Input, Output};

/// The Lua object for a stream. Its methods read no data: each returns a new stream
/// that adds a step, and `write()` registers the stream as an output of the session.
#[derive(Clone)]
pub struct Stream {
    node: Rc<Node>,
    session: Rc<Session>,
    /// Set while the stream is a `match` that can still be given rules.
    matching: Option<Matching>,
}

/// A `match` that is being written, e.g. after `match "qty > 1" { "id" }`.
#[derive(Clone)]
struct Matching {
    /// The stream whose rows are matched.
    parent: Rc<Node>,
    rules: Vec<MatchRule>,
    /// Whether the last rule is a condition that has not been given its columns or
    /// action.
    pending: bool,
}

impl Stream {
    pub fn source(session: &Rc<Session>, source: Source) -> Self {
        Stream {
            node: Rc::new(Node::Source(source)),
            session: session.clone(),
            matching: None,
        }
    }

    /// `source(path [, options])`. A path of `-` is standard input. The options are
    /// `format`, `header` and `columns` for CSV and text, `separator` for text, and `rows`
    /// for JSON.
    pub fn open(session: &Rc<Session>, path: String, options: Option<Table>) -> mlua::Result<Self> {
        let input = match path.as_str() {
            "-" => Input::Stdin,
            _ => Input::File(PathBuf::from(path)),
        };
        let mut source = Source {
            inputs: vec![input],
            format: None,
            header: session.header,
            columns: None,
            separator: None,
            rows: None,
        };
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("format", Value::String(name)) => source.format = Some(format("source", &name.to_str()?)?),
                ("header", Value::Boolean(header)) => source.header = Some(header),
                ("columns", Value::Table(names)) => {
                    source.columns = Some(names.sequence_values::<String>().collect::<mlua::Result<_>>()?)
                }
                ("rows", Value::String(rows)) => source.rows = Some(rows.to_str()?.to_string()),
                ("separator", Value::String(separator)) => source.separator = Some(separator.to_str()?.to_string()),
                ("format" | "header" | "columns" | "separator" | "rows", value) => {
                    return Err(Error::runtime(format!(
                        "source: bad value for {key}: {}",
                        value.type_name()
                    )))
                }
                _ => return Err(Error::runtime(format!("source: unknown option \"{key}\""))),
            }
        }
        Ok(Stream::source(session, source))
    }

    fn derive(&self, node: Node) -> Self {
        self.session.derived.set(true);
        Stream {
            node: Rc::new(node),
            session: self.session.clone(),
            matching: None,
        }
    }

    /// The Lua function for a condition: a function of the row, or an expression in a
    /// string. `function` is the name of the hawk function it was given to.
    fn condition(&self, lua: &Lua, function: &str, condition: Value) -> mlua::Result<RowFunction> {
        match condition {
            Value::Function(test) => RowFunction::new(lua, test),
            Value::String(text) => RowFunction::expression(lua, &text.to_str()?, self.session.env.clone()),
            other => Err(Error::runtime(format!(
                "{function}: expected a function or a string, got {}",
                other.type_name()
            ))),
        }
    }

    /// `match(condition)`, which starts a `match` on this stream. Calling the result adds
    /// to it; see `call()`.
    pub fn matched(&self, lua: &Lua, condition: Value) -> mlua::Result<Self> {
        let matching = Matching {
            parent: self.node.clone(),
            rules: Vec::new(),
            pending: false,
        };
        self.extend(matching, lua, condition)
    }

    /// The stream for `matching` with one more call applied to it. A condition starts a
    /// rule and a table gives the columns of the rule before it, e.g.
    /// `match "qty > 10" { "id" } "qty > 1"`. A table that does not follow a condition is
    /// the rule for the rows no other rule took, and ends the `match`.
    ///
    /// NOTE: a function after a condition is that rule's action, so a function condition
    /// can only follow a table, an action or nothing.
    fn extend(&self, mut matching: Matching, lua: &Lua, argument: Value) -> mlua::Result<Self> {
        let open = match argument {
            Value::Table(table) => {
                let output = MatchOutput::Columns(columns(lua, table)?);
                let open = matching.pending;
                match matching.rules.last_mut().filter(|_| open) {
                    Some(rule) => rule.output = output,
                    None => matching.rules.push(MatchRule { test: None, output }),
                }
                matching.pending = false;
                open
            }
            Value::Function(action) if matching.pending => {
                if let Some(rule) = matching.rules.last_mut() {
                    rule.output = MatchOutput::Action(RowFunction::new(lua, action)?);
                }
                matching.pending = false;
                true
            }
            condition => {
                let test = Some(self.condition(lua, "match", condition)?);
                let output = MatchOutput::Same;
                matching.rules.push(MatchRule { test, output });
                matching.pending = true;
                true
            }
        };
        let mut stream = self.derive(Node::Match {
            parent: matching.parent.clone(),
            rules: matching.rules.clone(),
        });
        stream.matching = open.then_some(matching);
        Ok(stream)
    }

    /// Calling a stream. On a `match` that can still be given rules this adds to it, and
    /// on any other stream a table is a `select`.
    pub fn call(&self, lua: &Lua, argument: Value) -> mlua::Result<Self> {
        match (&self.matching, argument) {
            (Some(matching), argument) => self.extend(matching.clone(), lua, argument),
            (None, Value::Table(table)) => self.select(lua, table),
            (None, other) => Err(Error::runtime(format!(
                "expected a table of columns, got {}",
                other.type_name()
            ))),
        }
    }

    /// `where(function)` or `where("expression")`.
    pub fn filter(&self, lua: &Lua, condition: Value) -> mlua::Result<Self> {
        let test = self.condition(lua, "where", condition)?;
        Ok(self.derive(Node::Where {
            parent: self.node.clone(),
            test,
        }))
    }

    /// `select { ... }`. See `columns()` for the table.
    pub fn select(&self, lua: &Lua, table: Table) -> mlua::Result<Self> {
        Ok(self.derive(Node::Select {
            parent: self.node.clone(),
            columns: columns(lua, table)?,
        }))
    }

    /// `expect { names }`, which fails on a row that does not have exactly those columns.
    pub fn expect(&self, names: Table) -> mlua::Result<Self> {
        let invalid = || Error::runtime("expect: expected a list of column names, each given once");
        let listed = names.raw_len();
        let mut columns: Vec<String> = Vec::with_capacity(listed);
        for pair in names.pairs::<Value, Value>() {
            match pair? {
                (Value::Integer(index), Value::String(name)) if index >= 1 && index as usize <= listed => {
                    columns.push(name.to_str()?.to_string())
                }
                _ => return Err(invalid()),
            }
        }
        let names: Vec<String> = names.sequence_values::<String>().collect::<mlua::Result<_>>()?;
        columns.sort();
        columns.dedup();
        if names.is_empty() || columns.len() != names.len() {
            return Err(invalid());
        }
        Ok(self.derive(Node::Expect {
            parent: self.node.clone(),
            names,
        }))
    }

    /// `write([path [, { format = name }]])`. Without a path the stream is written to
    /// standard output.
    pub fn write(&self, path: Option<String>, options: Option<Table>) -> mlua::Result<()> {
        let output = path.map_or(Output::Stdout, |path| Output::File(PathBuf::from(path)));
        let mut chosen = None;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("format", Value::String(name)) => chosen = Some(format("write", &name.to_str()?)?),
                ("format", value) => {
                    return Err(Error::runtime(format!(
                        "write: bad value for format: {}",
                        value.type_name()
                    )))
                }
                _ => return Err(Error::runtime(format!("write: unknown option \"{key}\""))),
            }
        }
        self.session.write(self.node.clone(), output, chosen);
        Ok(())
    }

    /// Registers the stream as written to standard output.
    pub fn print(&self) {
        self.session.write(self.node.clone(), Output::Stdout, None);
    }
}

/// The columns that a table given to `select` or `match` describes: the list entries in
/// the order written, then the named keys in alphabetical order, as Lua does not keep
/// their order.
fn columns(lua: &Lua, table: Table) -> mlua::Result<Vec<SelectColumn>> {
    let mut columns = Vec::new();
    let listed = table.raw_len();
    for index in 1..=listed {
        match table.raw_get::<Value>(index)? {
            // A one-entry table, `{ name = value }`, is a named column with a place
            // in the order.
            Value::Table(entry) => {
                for pair in entry.pairs::<Value, Value>() {
                    let (key, value) = pair?;
                    columns.push(named_column(lua, key, value)?);
                }
            }
            value => columns.push(SelectColumn {
                name: None,
                expr: reference(value)?,
            }),
        }
    }
    let mut named = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        if !matches!(key, Value::Integer(index) if index >= 1 && index as usize <= listed) {
            named.push(named_column(lua, key, value)?);
        }
    }
    named.sort_by(|a, b| a.name.cmp(&b.name));
    columns.extend(named);
    if columns.is_empty() {
        return Err(Error::runtime("select: no columns given"));
    }
    Ok(columns)
}

/// The format called `name`, for an option of the function called `function`.
fn format(function: &str, name: &str) -> mlua::Result<Format> {
    Format::named(name).ok_or_else(|| Error::runtime(format!("{function}: unknown format \"{name}\"")))
}

/// A reference to an input column: a name, or a 1-based position. Position 0 is the
/// whole line of a row of a text source.
fn reference(value: Value) -> mlua::Result<SelectExpr> {
    match value {
        Value::String(name) => Ok(SelectExpr::Name(name.to_str()?.to_string())),
        Value::Integer(position) if position >= 1 => Ok(SelectExpr::Position(position as usize - 1)),
        Value::Integer(0) => Ok(SelectExpr::Line),
        Value::Integer(position) => Err(Error::runtime(format!(
            "select: column positions start at 1, got {position}"
        ))),
        other => Err(Error::runtime(format!(
            "select: expected a column name or position, got {}",
            other.type_name()
        ))),
    }
}

fn named_column(lua: &Lua, key: Value, value: Value) -> mlua::Result<SelectColumn> {
    let Value::String(name) = key else {
        return Err(Error::runtime(format!(
            "select: a column name must be a string, got {}",
            key.type_name()
        )));
    };
    let expr = match value {
        Value::Function(function) => SelectExpr::Compute(RowFunction::new(lua, function)?),
        value => reference(value)?,
    };
    Ok(SelectColumn {
        name: Some(name.to_str()?.to_string()),
        expr,
    })
}

impl UserData for Stream {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("where", |lua, this, condition: Value| this.filter(lua, condition));
        methods.add_method("select", |lua, this, columns: Table| this.select(lua, columns));
        methods.add_method("write", |_, this, (path, options): (Option<String>, Option<Table>)| {
            this.write(path, options)
        });
        methods.add_method("match", |lua, this, condition: Value| this.matched(lua, condition));
        methods.add_method("expect", |_, this, names: Table| this.expect(names));
        methods.add_meta_method(MetaMethod::Call, |lua, this, argument: Value| this.call(lua, argument));
    }
}

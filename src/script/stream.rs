use std::path::PathBuf;
use std::rc::Rc;

use mlua::{Error, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};

use super::plan::{Node, SelectColumn, SelectExpr, Session};
use super::row::RowFunction;
use crate::format::{Format, Source};
use crate::io::{Input, Output};

/// The Lua object for a stream. Its methods read no data: each returns a new stream
/// that adds a step, and `write()` registers the stream as an output of the session.
#[derive(Clone)]
pub struct Stream {
    node: Rc<Node>,
    session: Rc<Session>,
}

impl Stream {
    pub fn source(session: &Rc<Session>, source: Source) -> Self {
        Stream {
            node: Rc::new(Node::Source(source)),
            session: session.clone(),
        }
    }

    /// `source(path [, options])`. A path of `-` is standard input. The options are
    /// `format`, `header` and `columns` for CSV, and `rows` for JSON.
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
            rows: None,
        };
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("format", Value::String(name)) => source.format = Some(format("source", &name.to_str()?)?),
                ("header", Value::Boolean(header)) => source.header = header,
                ("columns", Value::Table(names)) => {
                    source.columns = Some(names.sequence_values::<String>().collect::<mlua::Result<_>>()?)
                }
                ("rows", Value::String(rows)) => source.rows = Some(rows.to_str()?.to_string()),
                ("format" | "header" | "columns" | "rows", value) => {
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
        }
    }

    /// `where(function)` or `where("expression")`.
    pub fn filter(&self, lua: &Lua, condition: Value) -> mlua::Result<Self> {
        let test = match condition {
            Value::Function(function) => RowFunction::new(lua, function)?,
            Value::String(text) => RowFunction::expression(lua, &text.to_str()?, self.session.env.clone())?,
            other => {
                return Err(Error::runtime(format!(
                    "where: expected a function or a string, got {}",
                    other.type_name()
                )))
            }
        };
        Ok(self.derive(Node::Where {
            parent: self.node.clone(),
            test,
        }))
    }

    /// `select { ... }`. The output columns are the list entries in the order written,
    /// then the named keys in alphabetical order, as Lua does not keep their order.
    pub fn select(&self, lua: &Lua, table: Table) -> mlua::Result<Self> {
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
        Ok(self.derive(Node::Select {
            parent: self.node.clone(),
            columns,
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

/// The format called `name`, for an option of the function called `function`.
fn format(function: &str, name: &str) -> mlua::Result<Format> {
    Format::named(name).ok_or_else(|| Error::runtime(format!("{function}: unknown format \"{name}\"")))
}

/// A reference to an input column: a name, or a 1-based position.
fn reference(value: Value) -> mlua::Result<SelectExpr> {
    match value {
        Value::String(name) => Ok(SelectExpr::Name(name.to_str()?.to_string())),
        Value::Integer(position) if position >= 1 => Ok(SelectExpr::Position(position as usize - 1)),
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
        methods.add_meta_method(MetaMethod::Call, |lua, this, columns: Table| this.select(lua, columns));
    }
}

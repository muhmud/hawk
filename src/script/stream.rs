use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{Error, Function, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};

use super::code::Code;
use super::merge::{policy, Policy};
use super::plan::{Frame, Held, MatchOutput, MatchRule, Node, PathPart, SelectColumn, SelectExpr, Session, Unpivoted};
use super::remote::Given;
use super::row::{self, RowFunction, State, Template};
use crate::blocks::Blocks;
use crate::format::{Format, Look, Ragged, Source};
use crate::grid::{self, Style};
use crate::group::{Kind, Sets};
use crate::io::{Input, Output};
use crate::matching::{Matcher, Test};
use crate::native;
use crate::pair::{JoinKind, SetOp};
use crate::record::{Layout, Row};
use crate::scalar::Scalar;
use crate::sort::{Direction, KeptRows};
use crate::window::{Exclude, Function as WindowFunction, Unit, RANGE_SCALE};

/// The Lua object for a stream. Its methods read no data: each returns a new stream
/// that adds a step, and `write()` registers the stream as an output of the session.
#[derive(Clone)]
pub struct Stream {
    node: Rc<Node>,
    session: Rc<Session>,
    /// Set while the stream is a `match` that can still be given rules.
    matching: Option<Matching>,
    /// The state that the last `begin` before this step set up, which the functions of
    /// later steps are passed.
    state: Option<Rc<State>>,
}

/// A `match` that is being written, e.g. after `match "qty > 1" { "id" }`.
#[derive(Clone)]
struct Matching {
    /// The stream whose rows are matched.
    parent: Rc<Node>,
    rules: Vec<MatchRule>,
    /// Whether this is a `match_all`.
    all: bool,
    /// Whether the last rule is a condition that has not been given its columns or
    /// action.
    pending: bool,
}

impl Stream {
    /// The names of the stream's columns, as far as they are known without reading it;
    /// see `plan::columns()`.
    pub fn columns_known(&self) -> Option<Vec<String>> {
        super::plan::columns(&self.node)
    }

    pub fn source(session: &Rc<Session>, source: Source) -> Self {
        Stream {
            node: Rc::new(Node::Source(source)),
            session: session.clone(),
            matching: None,
            state: None,
        }
    }

    /// Whether the stream is a source with files to read, as the input of `hawk --repl`
    /// without files is not.
    pub fn has_inputs(&self) -> bool {
        !matches!(&*self.node, Node::Source(source) if source.inputs.is_empty())
    }

    /// The rows that `rows` makes when the stream runs, with the fields `fields`; see
    /// `Node::Generated`.
    pub fn generated(session: &Rc<Session>, fields: Vec<String>, rows: super::plan::Generator) -> Self {
        let parent = Source {
            format: Some(Format::Json),
            ..Default::default()
        };
        Stream {
            node: Rc::new(Node::Generated {
                parent: Rc::new(Node::Source(parent)),
                fields,
                rows,
            }),
            session: session.clone(),
            matching: None,
            state: None,
        }
    }

    /// The rows of the column table `table`, as it is when the stream runs.
    pub fn appended(session: &Rc<Session>, table: Arc<crate::store::columns::Appended>) -> Self {
        let parent = Source {
            format: Some(Format::Json),
            ..Default::default()
        };
        Stream {
            node: Rc::new(Node::Appended {
                parent: Rc::new(Node::Source(parent)),
                table,
            }),
            session: session.clone(),
            matching: None,
            state: None,
        }
    }

    /// The rows of `table`, as it is when the stream runs, found as `choice` asks.
    pub fn stored(session: &Rc<Session>, table: Arc<crate::store::Table>, choice: crate::store::plan::Choice) -> Self {
        let parent = Source {
            format: Some(Format::Json),
            ..Default::default()
        };
        Stream {
            node: Rc::new(Node::Stored {
                parent: Rc::new(Node::Source(parent)),
                table,
                choice,
            }),
            session: session.clone(),
            matching: None,
            state: None,
        }
    }

    /// `source(path [, options])`. A path of `-` is standard input. The options are
    /// `format`, `header`, `columns`, `separator` and `comment` for CSV and text, `ragged`
    /// for CSV, and `rows` for JSON.
    pub fn open(session: &Rc<Session>, path: String, options: Option<Table>) -> mlua::Result<Self> {
        Stream::read(session, Input::named(&path), options, None)
    }

    /// The rows of `input`, read with the options that `open()` takes. `read_as` is the
    /// format of the input when the options do not give one.
    pub fn read(
        session: &Rc<Session>,
        input: Input,
        options: Option<Table>,
        read_as: Option<Format>,
    ) -> mlua::Result<Self> {
        crate::io::admit(&input).map_err(|error| Error::runtime(format!("source: {error:#}")))?;
        let mut source = Source {
            inputs: vec![input],
            header: session.header,
            format: read_as,
            ..Default::default()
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
                ("key", Value::String(key)) => source.key = Some(key.to_str()?.to_string()),
                ("separator", Value::String(separator)) => source.separator = Some(separator.to_str()?.to_string()),
                ("comment", Value::String(comment)) => source.comment = Some(comment.to_str()?.to_string()),
                ("ragged", Value::String(ragged)) => {
                    let ragged = ragged.to_str()?;
                    source.ragged = Some(Ragged::named(&ragged).ok_or_else(|| {
                        Error::runtime(format!("source: \"ragged\" is warn, ignore or error, not \"{ragged}\""))
                    })?)
                }
                ("record", Value::String(record)) => source.record = Some(record.to_str()?.to_string()),
                ("widths", Value::Table(widths)) => {
                    source.widths = Some(widths.sequence_values::<usize>().collect::<mlua::Result<_>>()?)
                }
                ("query", Value::String(query)) => source.query = Some(query.to_str()?.to_string()),
                ("table", Value::String(table)) => source.table = Some(table.to_str()?.to_string()),
                ("connections", Value::Integer(count)) if count > 0 => source.connections = Some(count as u64),
                (
                    "format" | "header" | "columns" | "separator" | "comment" | "ragged" | "record" | "widths" | "rows"
                    | "query" | "table" | "connections",
                    value,
                ) => {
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

    /// `from(rows)`: the rows of a Lua table, each a table of named columns, e.g.
    /// `from { { id = 1, name = "a" }, { id = 2, name = "b" } }`; see `row::from_rows()`.
    /// It is a filled snapshot, which `execute()` replays as a source. Its unread parent
    /// says that output is JSON unless chosen.
    pub fn from(session: &Rc<Session>, rows: Table) -> mlua::Result<Self> {
        let (names, rows) = row::from_rows(rows).map_err(|error| Error::runtime(error.to_string()))?;
        let mut held = Blocks::default();
        let failed = |error: anyhow::Error| Error::runtime(format!("from: {error:#}"));
        for row in &rows {
            held.push(row).map_err(failed)?;
        }
        held.finish().map_err(failed)?;
        Ok(Stream::held(session, Layout::named(names), held))
    }

    /// The rows of `rows`, whose names `layout` gives.
    pub fn held(session: &Rc<Session>, layout: Layout, rows: Blocks) -> Self {
        let parent = Source {
            format: Some(Format::Json),
            ..Default::default()
        };
        Stream {
            node: Rc::new(Node::Snapshot {
                parent: Rc::new(Node::Source(parent)),
                held: Rc::new(RefCell::new(Some(Held::new(layout, rows)))),
            }),
            session: session.clone(),
            matching: None,
            state: None,
        }
    }

    /// The same rows as a stream of `session`, so that the steps a query adds to a
    /// model's stream belong to the query.
    pub fn rebound(&self, session: &Rc<Session>) -> Self {
        Stream {
            node: self.node.clone(),
            session: session.clone(),
            matching: None,
            state: self.state.clone(),
        }
    }

    /// The rows converted to `schema`, which fail once one does not fit it; see
    /// `crate::schema::Conform`.
    pub fn conform(&self, schema: Arc<crate::schema::Schema>) -> Self {
        self.derive(Node::Conform {
            parent: self.node.clone(),
            schema,
        })
    }

    /// Fails if the stream belongs to a query, which cannot use `method`.
    fn unconfined(&self, method: &str) -> mlua::Result<()> {
        match self.session.confined {
            true => Err(Error::runtime(format!("{method}: a query cannot use {method}()"))),
            false => Ok(()),
        }
    }

    fn derive(&self, node: Node) -> Self {
        self.session.derived.set(true);
        Stream {
            node: Rc::new(node),
            session: self.session.clone(),
            matching: None,
            state: self.state.clone(),
        }
    }

    /// A function that is called for each row of this stream.
    fn function(&self, lua: &Lua, function: Function) -> mlua::Result<RowFunction> {
        Ok(RowFunction::new(lua, function)?.with_state(self.state.clone()))
    }

    /// The Lua function for a condition: a function of the row, or an expression in a
    /// string. `function` is the name of the hawk function it was given to.
    fn condition(&self, lua: &Lua, function: &str, condition: Value) -> mlua::Result<RowFunction> {
        match condition {
            Value::Function(test) => self.function(lua, test),
            Value::String(text) => RowFunction::expression(lua, &text.to_str()?, self.session.env().clone()),
            other => Err(Error::runtime(format!(
                "{function}: expected a function or a string, got {}",
                other.type_name()
            ))),
        }
    }

    /// `match(condition)` or, with `all`, `match_all(condition)`, which starts a `match`
    /// on this stream. Calling the result adds to it; see `call()`.
    pub fn matched(&self, lua: &Lua, condition: Value, all: bool) -> mlua::Result<Self> {
        let matching = Matching {
            parent: self.node.clone(),
            rules: Vec::new(),
            all,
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
                let output = MatchOutput::Columns(self.columns(lua, table)?);
                if let MatchOutput::Columns(columns) = &output {
                    if columns
                        .iter()
                        .any(|column| matches!(column.expr, SelectExpr::Aggregate(..)))
                    {
                        return Err(Error::runtime("match: a rule cannot have an aggregate"));
                    }
                }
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
                    rule.output = MatchOutput::Action(self.function(lua, action)?.with_emit()?.into());
                }
                matching.pending = false;
                true
            }
            condition => {
                let test = Some(self.condition(lua, "match", condition)?);
                let output = MatchOutput::Same;
                matching.rules.push(MatchRule {
                    test: test.map(Code::from),
                    output,
                });
                matching.pending = true;
                true
            }
        };
        let mut stream = self.derive(Node::Match {
            parent: matching.parent.clone(),
            rules: matching.rules.clone(),
            all: matching.all,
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

    /// `explain()`: how the stream finds the rows of the store's table it reads, as
    /// the `where`s it starts with let it, e.g.
    /// `orders by the index on customer: customer == "ann", about 1 of its 40 pages`.
    /// NOTE: a stream that several others read at once is read with no tests, so it
    /// reads every row whatever this gives.
    pub fn explain(&self) -> mlua::Result<String> {
        let mut chain = vec![&self.node];
        while let Some(parent) = chain.last().and_then(|node| node.parent()) {
            chain.push(parent);
        }
        chain.reverse();
        let (table, choice) = match &***chain.first().expect("a stream has a source") {
            Node::Stored { table, choice, .. } => (table, choice),
            Node::Appended { table, .. } => {
                return Ok(format!("{}, every row, as a column table has no index", table.name));
            }
            _ => return Ok("the stream reads no store's table".to_string()),
        };
        let tests: Vec<crate::native::Expr> = chain[1..]
            .iter()
            .map_while(|node| match &***node {
                Node::Where { test, .. } => test.native(),
                _ => None,
            })
            .collect();
        let plan = table
            .plan(&tests, choice)
            .map_err(|error| Error::runtime(format!("explain: {error:#}")))?;
        Ok(table.explain(&plan))
    }

    /// The rows that `test` passes. With `expr`, `test` gives what `expr` gives; see
    /// `Closure::Exact`.
    pub(super) fn tested(
        &self,
        test: impl Fn(crate::record::Row<'_>) -> anyhow::Result<bool> + 'static,
        expr: Option<crate::native::Expr>,
    ) -> Self {
        use super::code::{Closure, Code};
        let closure = match expr {
            Some(expr) => Closure::Exact(Box::new(test), expr),
            None => Closure::Test(Box::new(test)),
        };
        self.derive(Node::Where {
            parent: self.node.clone(),
            test: Code::Rust(Rc::new(closure)),
        })
    }

    /// `where(function)` or `where("expression")`. `helpers` is a table of columns, as
    /// `update` takes, that only the condition sees, e.g.
    /// `where(|pay > mean|, { mean = avg("pay"):over("dept") })`.
    pub fn filter(&self, lua: &Lua, condition: Value, helpers: Option<Table>) -> mlua::Result<Self> {
        let test = self.condition(lua, "where", condition)?;
        let passing = |rows: &Self| {
            rows.derive(Node::Where {
                parent: rows.node.clone(),
                test: test.into(),
            })
        };
        let Some(helpers) = helpers else {
            return Ok(passing(self));
        };
        let columns = self.added(lua, "where", helpers)?;
        let names = columns.iter().filter_map(|column| column.name.clone());
        let names = names.map(SelectExpr::Name).collect();
        let passed = passing(&self.derive(Node::Extend {
            parent: self.node.clone(),
            columns,
            fresh: true,
        }));
        Ok(passed.derive(Node::Drop {
            parent: passed.node.clone(),
            columns: names,
        }))
    }

    /// `between(start, stop)`; see `Node::Between`. Each is a condition as `where` takes.
    pub fn between(&self, lua: &Lua, start: Value, stop: Value) -> mlua::Result<Self> {
        Ok(self.derive(Node::Between {
            parent: self.node.clone(),
            start: self.condition(lua, "between", start)?.into(),
            stop: self.condition(lua, "between", stop)?.into(),
        }))
    }

    /// `select { ... }`. See `columns()` for the table.
    pub fn select(&self, lua: &Lua, table: Table) -> mlua::Result<Self> {
        // `select {}` keeps every column.
        if table.pairs::<Value, Value>().next().is_none() {
            return Ok(self.clone());
        }
        let parent = self.node.clone();
        let columns = self.columns(lua, table)?;
        let any = |windowed: bool| {
            columns
                .iter()
                .any(|column| matches!(&column.expr, SelectExpr::Aggregate(_, _, frame) if frame.is_some() == windowed))
        };
        ordered(&columns, "select")?;
        Ok(self.derive(match (any(false), any(true)) {
            (true, true) => {
                return Err(Error::runtime(
                    "select: aggregates with and without window() cannot be mixed in one select",
                ))
            }
            (true, false) => Node::Group {
                parent,
                columns,
                sets: Sets::All,
            },
            (false, true) => Node::Window { parent, columns },
            (false, false) => Node::Select { parent, columns },
        }))
    }

    /// `rollup()`, `cube()` and `grouping_sets { ... }` after a `select` with aggregates,
    /// which give that select's groups subtotals; see `group::Sets`.
    pub fn subtotals(&self, function: &str, sets: Sets) -> mlua::Result<Self> {
        match &*self.node {
            Node::Group {
                parent,
                columns,
                sets: Sets::All,
            } => Ok(self.derive(Node::Group {
                parent: parent.clone(),
                columns: columns.clone(),
                sets,
            })),
            _ => Err(Error::runtime(format!(
                "{function}: follows a select with aggregates, e.g. select {{ \"region\", total = sum(\"amount\") }}:{function}()"
            ))),
        }
    }

    /// `distinct()` or `distinct { columns }`; see `group::Distinct`.
    pub fn distinct(&self, lua: &Lua, columns: Option<Table>) -> mlua::Result<Self> {
        let mut keys = Vec::new();
        for column in columns.iter().flat_map(|columns| columns.sequence_values::<Value>()) {
            keys.push(self.key(lua, "distinct", column?)?);
        }
        Ok(self.derive(Node::Distinct {
            parent: self.node.clone(),
            columns: keys,
        }))
    }

    /// `summarize()` or `summarize { statistics }`; see `summarize::Summarize`.
    pub fn summarize(&self, statistics: Option<Table>) -> mlua::Result<Self> {
        let names = statistics
            .map(|statistics| statistics.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>())
            .transpose()?;
        let statistics = crate::summarize::statistics(names).map_err(|error| Error::runtime(error.to_string()))?;
        Ok(self.derive(Node::Summarize {
            parent: self.node.clone(),
            statistics,
        }))
    }

    /// `sort { columns }`, where `desc(column)` orders by a column from high to low.
    pub fn sort(&self, lua: &Lua, columns: Table) -> mlua::Result<Self> {
        let mut keys = order_keys(lua, "sort", columns)?;
        for (key, _) in &mut keys {
            self.stated(key);
        }
        if keys.is_empty() {
            return Err(Error::runtime("sort: no columns given"));
        }
        Ok(self.derive(Node::Sort {
            parent: self.node.clone(),
            keys,
        }))
    }

    /// `reduce(start, function)`. The function is called with a value and each row, and
    /// returns the value for the next row, starting from `start`. The stream is one row
    /// made from the last value.
    pub fn reduce(&self, lua: &Lua, start: Value, function: Function) -> mlua::Result<Self> {
        Ok(self.derive(Node::Reduce {
            parent: self.node.clone(),
            function: RowFunction::new(lua, function)?.into(),
            value: Rc::new(RefCell::new(start)),
        }))
    }

    /// `threads(count)`: how many threads read every source of this stream, which
    /// parse the chunks of a CSV file or decode the row groups of a Parquet file; see
    /// `Source::threads`.
    pub fn threads(&self, count: i64) -> mlua::Result<Self> {
        let count = usize::try_from(count)
            .ok()
            .filter(|count| *count > 0)
            .ok_or_else(|| Error::runtime(format!("threads: expected a count of at least 1, got {count}")))?;
        let mut pending = vec![&self.node];
        while let Some(node) = pending.pop() {
            if let Node::Source(source) = &**node {
                source.threads.set(Some(count));
            }
            pending.extend(node.parent());
            pending.extend(node.other());
        }
        Ok(Stream {
            node: self.node.clone(),
            session: self.session.clone(),
            matching: None,
            state: self.state.clone(),
        })
    }

    /// `head(count)`, which passes on the first `count` rows.
    pub fn head(&self, count: u64) -> Self {
        self.derive(Node::Head {
            parent: self.node.clone(),
            count,
        })
    }

    /// `live { from = "start" | "end" }`: the stream kept up to date as rows arrive; see
    /// `crate::live`.
    pub fn live(&self, options: Option<Table>) -> mlua::Result<Self> {
        self.unconfined("live")?;
        let mut from_end = false;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (name, value) = pair?;
            match (name.as_str(), &value) {
                ("from", Value::String(from)) if from == "start" => from_end = false,
                ("from", Value::String(from)) if from == "end" => from_end = true,
                ("from", _) => return Err(Error::runtime("live: \"from\" is \"start\" or \"end\"")),
                _ => return Err(Error::runtime(format!("live: unknown option \"{name}\""))),
            }
        }
        Ok(self.derive(Node::Live {
            parent: self.node.clone(),
            from_end,
        }))
    }

    /// `pivot { keys..., on = column, value = aggregate [, columns = names] }`; see
    /// `group::Pivot`.
    pub fn pivot(&self, lua: &Lua, options: Table) -> mlua::Result<Self> {
        let (mut on, mut value, mut names) = (None, None, None);
        let mut keys = Vec::new();
        for pair in options.pairs::<Value, Value>() {
            match pair? {
                (Value::Integer(_), column) => keys.push(SelectColumn {
                    name: None,
                    expr: self.key(lua, "pivot", column)?,
                }),
                (Value::String(option), given) => match &*option.to_str()? {
                    "on" => on = Some(self.key(lua, "pivot", given)?),
                    "columns" => names = Some(lua.unpack::<Vec<String>>(given)?),
                    "value" => {
                        value = match &given {
                            Value::UserData(data) => {
                                match data.borrow::<Aggregate>().map(|aggregate| aggregate.0.clone()) {
                                    Ok(SelectExpr::Aggregate(WindowFunction::Aggregate(kind), of, None)) => {
                                        Some((kind, of.map(|of| *of)))
                                    }
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if value.is_none() {
                            return Err(Error::runtime("pivot: value is an aggregate, e.g. sum(\"amount\")"));
                        }
                    }
                    other => return Err(Error::runtime(format!("pivot: unknown option \"{other}\""))),
                },
                _ => return Err(Error::runtime("pivot: expected key columns and options")),
            }
        }
        let (Some(on), Some((kind, of))) = (on, value) else {
            return Err(Error::runtime(
                "pivot: needs on and value, e.g. pivot { \"region\", on = \"quarter\", value = sum(\"amount\") }",
            ));
        };
        Ok(self.derive(Node::Pivot {
            parent: self.node.clone(),
            keys,
            on: Box::new(on),
            kind,
            of: of.map(Box::new),
            columns: names,
        }))
    }

    /// `unpivot { columns..., [name = "name"], [value = "value"] }`; see `Node::Unpivot`.
    pub fn unpivot(&self, options: Table) -> mlua::Result<Self> {
        let mut columns = Vec::new();
        for column in options.sequence_values::<Value>() {
            columns.push(match column? {
                Value::String(name) => Unpivoted::Name(name.to_str()?.to_string()),
                Value::UserData(data) if data.is::<Pattern>() => {
                    Unpivoted::Matching(data.borrow::<Pattern>()?.0.clone())
                }
                other => {
                    return Err(Error::runtime(format!(
                        "unpivot: expected a column name or matching(), got {}",
                        other.type_name()
                    )))
                }
            });
        }
        if columns.is_empty() {
            return Err(Error::runtime("unpivot: no columns given"));
        }
        Ok(self.derive(Node::Unpivot {
            parent: self.node.clone(),
            columns,
            name: options
                .get::<Option<String>>("name")?
                .unwrap_or_else(|| "name".to_string()),
            value: options
                .get::<Option<String>>("value")?
                .unwrap_or_else(|| "value".to_string()),
        }))
    }

    /// `unnest(column [, { keep_empty = true }])`; see `Node::Unnest`.
    pub fn unnest(&self, column: String, options: Option<Table>) -> mlua::Result<Self> {
        let keep_empty = match options {
            Some(options) => options.get::<Option<bool>>("keep_empty")?.unwrap_or(false),
            None => false,
        };
        Ok(self.derive(Node::Unnest {
            parent: self.node.clone(),
            column,
            keep_empty,
        }))
    }

    /// `snapshot()`; see `Node::Snapshot`.
    pub fn snapshot(&self) -> Self {
        self.derive(Node::Snapshot {
            parent: self.node.clone(),
            held: Default::default(),
        })
    }

    /// `skip(count)`, which drops the first rows.
    pub fn skip(&self, count: u64) -> Self {
        self.derive(Node::Skip {
            parent: self.node.clone(),
            count,
        })
    }

    /// `tail(count)`, which keeps the last rows.
    pub fn tail(&self, count: usize) -> Self {
        self.derive(Node::Keep {
            parent: self.node.clone(),
            rows: KeptRows::Tail(count),
            seed: None,
        })
    }

    /// `sample(amount [, seed])`: a whole number of rows, or a fraction of them from 0
    /// to 1 as a number with a decimal point, e.g. `sample(0.1)`.
    pub fn sample(&self, amount: Value, seed: Option<u64>) -> mlua::Result<Self> {
        let parent = self.node.clone();
        match amount {
            Value::Integer(count) if count >= 0 => Ok(self.derive(Node::Keep {
                parent,
                rows: KeptRows::Sample(count as usize),
                seed,
            })),
            Value::Number(fraction) if (0.0..=1.0).contains(&fraction) => {
                Ok(self.derive(Node::Sample { parent, fraction, seed }))
            }
            _ => Err(Error::runtime(
                "sample: expected a number of rows, or a fraction from 0.0 to 1.0",
            )),
        }
    }

    /// A column that the function called `function` tells rows apart by: a column
    /// reference, or a function of the row.
    fn key(&self, lua: &Lua, function: &str, column: Value) -> mlua::Result<SelectExpr> {
        match computed(lua, column)? {
            SelectExpr::Aggregate(..) => Err(Error::runtime(format!("{function}: an aggregate is not a column"))),
            mut key => {
                self.stated(&mut key);
                Ok(key)
            }
        }
    }

    /// Passes the state of this stream to every function that `expr` calls, including
    /// those of an aggregate's `where()` and of the `by` and `order` of its window.
    fn stated(&self, expr: &mut SelectExpr) {
        let stated = |function: &mut Code| *function = function.clone().with_state(self.state.clone());
        match expr {
            SelectExpr::Compute(function) => stated(function),
            SelectExpr::Filtered(test, of) => {
                stated(test);
                if let Some(of) = of {
                    self.stated(of);
                }
            }
            SelectExpr::Aggregate(_, of, frame) => {
                if let Some(of) = of {
                    self.stated(of);
                }
                if let Some(frame) = frame {
                    frame.by.iter_mut().for_each(|key| self.stated(key));
                    frame.order.iter_mut().for_each(|(key, _)| self.stated(key));
                }
            }
            SelectExpr::Name(_)
            | SelectExpr::Position(_)
            | SelectExpr::FromEnd(_)
            | SelectExpr::Whole
            | SelectExpr::Matching(_) => {}
        }
    }

    /// The columns that a table given to `select` or `match` describes; see `columns()`.
    fn columns(&self, lua: &Lua, table: Table) -> mlua::Result<Vec<SelectColumn>> {
        let mut columns = columns(lua, table)?;
        for column in &mut columns {
            self.stated(&mut column.expr);
        }
        Ok(columns)
    }

    /// `begin(function)`. The function is called with the column names, if they are
    /// known, before the first row. What it returns is the state that the functions of
    /// later steps are passed.
    pub fn begin(&self, lua: &Lua, function: Function) -> mlua::Result<Self> {
        let state = Rc::new(RefCell::new(Value::Nil));
        let mut stream = self.derive(Node::Begin {
            parent: self.node.clone(),
            function: row::rowless(lua, function)?,
            state: state.clone(),
        });
        stream.state = Some(state);
        Ok(stream)
    }

    /// `join(other, keys, renames)`, and the joins of the other kinds that `name` names,
    /// e.g. `left_join`; see `pair::Join`. `keys` is a column that both streams have, or
    /// a table in which a listed entry is one that both have and `name = column` pairs a
    /// column of this stream with one of `other`, e.g. `{ "region", cust = "id" }`, or a
    /// function of the two rows that a pair must pass, whose keys are the fields it
    /// compares; see `native::paired_columns()`. `renames` gives columns of `other` new names, or `false` to drop them, e.g.
    /// `{ name = "customer_name", qty = false }`.
    pub fn join(
        &self,
        lua: &Lua,
        name: &'static str,
        kind: JoinKind,
        other: &Stream,
        keys: Value,
        renames: Option<Table>,
    ) -> mlua::Result<Self> {
        // `cross_join(other, renames)` takes no keys.
        let (keys, renames) = match (kind, keys, renames) {
            (JoinKind::Cross, Value::Table(renames), None) => (Value::Nil, Some(renames)),
            (_, keys, renames) => (keys, renames),
        };
        // Each key as the column of this stream and of `other`, the same for a listed one.
        let mut pairs = Vec::new();
        let mut test = None;
        match keys {
            Value::Nil => {}
            Value::Function(function) => {
                let function = row::PairFunction::new(lua, function)?;
                let [mine, theirs] = <[String; 2]>::try_from(function.parameters(lua)?).map_err(|_| {
                    Error::runtime(format!(
                        "{name}: a condition takes the two rows, as |o, c => o.id == c.id|, and a key of one row is listed, as {{ |r => r.email:lower()| }}"
                    ))
                })?;
                if let Some(body) = function.body(lua)? {
                    for (a, b) in native::paired_columns(&body, &mine, &theirs) {
                        pairs.push((
                            Value::String(lua.create_string(a)?),
                            Value::String(lua.create_string(b)?),
                        ));
                    }
                }
                let function = Rc::new(function);
                test = Some(
                    Rc::new(move |left: Row<'_>, right: Row<'_>| Ok(function.test(left, right)?)) as crate::pair::Test,
                );
            }
            Value::Table(keys) => {
                for pair in keys.pairs::<Value, Value>() {
                    pairs.push(match pair? {
                        (Value::Integer(_), column) => (column.clone(), column),
                        (Value::String(column), paired) => (Value::String(column), paired),
                        (key, _) => {
                            return Err(Error::runtime(format!(
                                "{name}: expected key columns, got a key of type {}",
                                key.type_name()
                            )))
                        }
                    });
                }
            }
            column => pairs.push((column.clone(), column)),
        }
        let (mut left, mut right, mut shared) = (Vec::new(), Vec::new(), Vec::new());
        for (mine, theirs) in pairs {
            if let (Some(a), Some(b)) = (mine.as_string(), theirs.as_string()) {
                shared.push((a.to_str()?.to_string(), b.to_str()?.to_string()));
            }
            left.push(self.key(lua, name, mine)?);
            right.push(other.key(lua, name, theirs)?);
        }
        match (kind, left.is_empty() && test.is_none()) {
            (JoinKind::Cross, _) if !left.is_empty() || test.is_some() => {
                return Err(Error::runtime(format!("{name}: takes no key columns")))
            }
            (JoinKind::Cross, _) | (_, false) => {}
            (_, true) => {
                return Err(Error::runtime(format!(
                    "{name}: needs key columns, e.g. {name}(other, \"id\") or {name}(other, {{ customer = \"id\" }})"
                )))
            }
        }
        let mut renamed = Vec::new();
        for pair in renames.iter().flat_map(|renames| renames.pairs::<Value, Value>()) {
            renamed.push(match pair? {
                (Value::String(old), Value::String(new)) => {
                    (old.to_str()?.to_string(), Some(new.to_str()?.to_string()))
                }
                (Value::String(old), Value::Boolean(false)) => (old.to_str()?.to_string(), None),
                (old, new) => {
                    return Err(Error::runtime(format!(
                        "{name}: a rename is old = \"new\", or old = false to drop it, not {} = {}",
                        old.type_name(),
                        new.type_name()
                    )))
                }
            });
        }
        Ok(self.derive(Node::Join {
            by_column: false,
            parent: self.node.clone(),
            other: other.node.clone(),
            kind,
            left,
            right,
            shared,
            function: name,
            renames: Some(renamed),
            rest: None,
            test,
        }))
    }

    /// `merge(other, { key = ..., matched = ..., unmatched = ... })`; see
    /// `merge::Merge`. `matched` and `unmatched` are true unless given.
    pub fn merge(&self, lua: &Lua, other: &Stream, options: Table) -> mlua::Result<Self> {
        let mut key = None;
        let mut policies = [Policy::Take, Policy::Take];
        for pair in options.pairs::<String, Value>() {
            let (name, value) = pair?;
            let place = match name.as_str() {
                "key" => {
                    key = Some(value);
                    continue;
                }
                "matched" => 0,
                "unmatched" => 1,
                _ => return Err(Error::runtime(format!("merge: unknown option \"{name}\""))),
            };
            policies[place] = policy(lua, &name, value)?;
        }
        let Some(key) = key else {
            return Err(Error::runtime(
                "merge: needs the key columns, e.g. merge(other, { key = \"id\" })",
            ));
        };
        let mut columns = Vec::new();
        for column in listed(lua, key)?.sequence_values::<Value>() {
            columns.push(self.key(lua, "merge", column?)?);
        }
        if columns.is_empty() {
            return Err(Error::runtime(
                "merge: needs the key columns, e.g. merge(other, { key = \"id\" })",
            ));
        }
        let [matched, unmatched] = policies;
        Ok(self.derive(Node::Merge {
            parent: self.node.clone(),
            other: other.node.clone(),
            key: columns,
            matched,
            unmatched,
        }))
    }

    /// Runs the stream now, and calls `each` with each of its rows.
    pub fn each(&self, each: super::plan::Each) -> anyhow::Result<()> {
        self.session.ran.set(true);
        let run = Rc::new(Session::new(self.session.env().clone(), self.session.header, None));
        let node = Rc::new(Node::Each {
            parent: self.node.clone(),
            each,
        });
        let nowhere = crate::io::Shared(std::sync::Arc::new(std::sync::Mutex::new(std::io::sink())));
        run.write(node, Output::Writer(nowhere), Some(Format::Json), Look::default());
        run.execute()
    }

    /// `concat(other)`, `union(other)`, `intersect(other)` and `except(other)`; see
    /// `pair::SetOp`.
    pub fn combine(&self, other: &Stream, op: SetOp) -> Self {
        self.derive(Node::Combine {
            parent: self.node.clone(),
            other: other.node.clone(),
            op,
        })
    }

    /// `map(function)`, which may change, drop or add rows; see `RowFunction::map()`.
    pub fn map(&self, lua: &Lua, change: Value) -> mlua::Result<Self> {
        let Value::Function(function) = change else {
            return Err(Error::runtime(format!(
                "map: expected a function, got {}; update {{ ... }} changes columns",
                change.type_name()
            )));
        };
        Ok(self.derive(Node::Map {
            parent: self.node.clone(),
            function: self.function(lua, function)?.with_emit()?.into(),
            dropping: true,
        }))
    }

    /// `insert(rows)`, `insert(stream)` or `insert(function)`: the rows of this stream,
    /// and then the rows given, or those the function adds for each row.
    pub fn insert(&self, lua: &Lua, rows: Value) -> mlua::Result<Self> {
        let rows = super::remote::local(lua, rows)?;
        match rows {
            Value::Function(function) => Ok(self.derive(Node::Insert {
                parent: self.node.clone(),
                function: self.function(lua, function)?.with_emit()?.into(),
            })),
            Value::Table(rows) => Ok(self.combine(&Stream::from(&self.session, rows)?, SetOp::Concat)),
            Value::UserData(data) if data.is::<Stream>() => Ok(self.combine(&*data.borrow::<Stream>()?, SetOp::Concat)),
            other => Err(Error::runtime(format!(
                "insert: expected a list of rows, a stream or a function, got {}",
                other.type_name()
            ))),
        }
    }

    /// `update(function)` or `update { ... }`, which change each row and pass on one
    /// row for each. The table gives columns as the named entries of a `select` do, and
    /// every row keeps the columns it has. A column in the table replaces one of the
    /// same name in place, and is otherwise added after the last, e.g.
    /// `update { total = |qty * price| }`.
    pub fn update(&self, lua: &Lua, change: Value) -> mlua::Result<Self> {
        let table = match change {
            Value::Function(function) => {
                return Ok(self.derive(Node::Map {
                    parent: self.node.clone(),
                    function: self.function(lua, function)?.into(),
                    dropping: false,
                }))
            }
            Value::Table(table) => table,
            other => {
                return Err(Error::runtime(format!(
                    "update: expected a function or a table of columns, got {}",
                    other.type_name()
                )))
            }
        };
        Ok(self.derive(Node::Extend {
            parent: self.node.clone(),
            columns: self.added(lua, "update", table)?,
            fresh: false,
        }))
    }

    /// The columns of `table` that `function` adds to each row.
    fn added(&self, lua: &Lua, function: &str, table: Table) -> mlua::Result<Vec<SelectColumn>> {
        let caller = function;
        let columns = self.columns(lua, table)?;
        for column in &columns {
            match (&column.name, &column.expr) {
                (None, _) => {
                    return Err(Error::runtime(format!(
                        "{caller}: every column needs a name, e.g. {{ total = |qty * price| }}"
                    )))
                }
                (Some(name), SelectExpr::Aggregate(function, _, None)) => {
                    return Err(Error::runtime(format!(
                    "{caller}: {function} for \"{name}\" needs over() or window(); select is the step that groups rows",
                    function = function.name()
                )))
                }
                _ => {}
            }
        }
        ordered(&columns, caller)?;
        Ok(columns)
    }

    /// `format()` or `format(template, columns...)`: each row as one value of text. The
    /// template is one for Lua's `string.format()`, and each column a name, a position
    /// or a function of the row, e.g. `format("%s bought %d", "customer", "qty")`.
    /// Without a template the text is the row as text output writes it. A stream that
    /// ends with it is written as text unless a format is chosen.
    pub fn format(&self, lua: &Lua, mut arguments: mlua::MultiValue) -> mlua::Result<Self> {
        let named = match arguments.front() {
            Some(Value::String(template)) if arguments.len() == 1 => interpolated(&template.to_str()?),
            _ => None,
        };
        if let Some(named) = named {
            let mut template = String::new();
            arguments.clear();
            for part in named {
                match part {
                    Ok(text) => template.push_str(&text.replace('%', "%%")),
                    Err(name) => {
                        template.push_str("%s");
                        arguments.push_back(match name.parse::<i64>() {
                            Ok(position) if position >= 1 => Value::Integer(position),
                            _ => Value::String(lua.create_string(name)?),
                        });
                    }
                }
            }
            arguments.push_front(Value::String(lua.create_string(template)?));
        }
        let template = match arguments.pop_front() {
            None | Some(Value::Nil) => None,
            Some(Value::String(template)) => Some(Template::new(lua, template)?),
            Some(other) => {
                return Err(Error::runtime(format!(
                    "format: expected a template such as \"%s: %d\", got {}",
                    other.type_name()
                )))
            }
        };
        let mut columns = Vec::new();
        for column in arguments {
            columns.push(self.key(lua, "format", column)?);
        }
        Ok(self.derive(Node::Format {
            parent: self.node.clone(),
            template,
            columns,
        }))
    }

    /// `drop { ... }`: every column but the ones listed, by name or 1-based position.
    pub fn drop(&self, columns: Table) -> mlua::Result<Self> {
        let mut dropped = Vec::new();
        for column in columns.sequence_values::<Value>() {
            dropped.push(match reference(column?)? {
                column @ (SelectExpr::Name(_) | SelectExpr::Position(_) | SelectExpr::Matching(_)) => column,
                _ => {
                    return Err(Error::runtime(
                        "drop: expected a column name, a position from 1 or matching()",
                    ))
                }
            });
        }
        if dropped.is_empty() {
            return Err(Error::runtime("drop: no columns given"));
        }
        Ok(self.derive(Node::Drop {
            parent: self.node.clone(),
            columns: dropped,
        }))
    }

    /// `finish(function)`; see `RowFunction::end()`.
    pub fn finish(&self, lua: &Lua, function: Function) -> mlua::Result<Self> {
        Ok(self.derive(Node::Finish {
            parent: self.node.clone(),
            function: self.function(lua, row::rowless(lua, function)?)?.with_emit()?.into(),
        }))
    }

    /// `stop(condition)`, which drops the rest of an input from the first row that
    /// passes the condition.
    pub fn stop(&self, lua: &Lua, condition: Value) -> mlua::Result<Self> {
        let test = self.condition(lua, "stop", condition)?;
        Ok(self.derive(Node::Stop {
            parent: self.node.clone(),
            test: test.into(),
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

    /// `write([path] [, options])`. Without a path the stream is written to standard
    /// output. A path that names columns in braces, as in `"out/{customer}.csv"`, or
    /// that is a function of the row, sends each row to the file it gives; see
    /// `format::Split`. The options are `format`, `style` for a table, `separator` for text,
    /// CSV and TSV, `header` for those three, and `pretty` for JSON.
    pub fn write(&self, lua: &Lua, path: Value, options: Option<Table>) -> mlua::Result<()> {
        let mut parts = None;
        let (path, options) = match (path, options) {
            (Value::Function(function), options) => {
                let name = self.key(lua, "write", Value::Function(function))?;
                parts = Some(vec![PathPart::Value(name)]);
                (None, options)
            }
            (Value::String(path), options) if interpolated(&path.to_str()?).is_some() => {
                let named = interpolated(&path.to_str()?).expect("the path was just seen to name columns");
                let part = |part: std::result::Result<String, String>| match part {
                    Ok(text) => PathPart::Text(text),
                    Err(name) => match name.parse::<usize>() {
                        Ok(position) if position >= 1 => PathPart::Value(SelectExpr::Position(position - 1)),
                        _ => PathPart::Value(SelectExpr::Name(name)),
                    },
                };
                parts = Some(named.into_iter().map(part).collect());
                (None, options)
            }
            (Value::Table(options), None) => (None, Some(options)),
            (Value::Nil, options) => (None, options),
            (Value::String(path), options) => (Some(path.to_str()?.to_string()), options),
            (other, _) => {
                return Err(Error::runtime(format!(
                    "write: expected a path or a table of options, got {}",
                    other.type_name()
                )))
            }
        };
        let output = path.map_or(Output::Stdout, |path| Output::File(PathBuf::from(path)));
        let (mut chosen, mut look) = (None, Look::default());
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("format", Value::String(name)) => chosen = Some(format("write", &name.to_str()?)?),
                ("style", Value::String(name)) => {
                    let name = name.to_str()?;
                    look.style = Some(Style::named(&name).ok_or_else(|| {
                        Error::runtime(format!(
                            "write: unknown style \"{name}\"; the styles are {}",
                            grid::STYLE_NAMES.join(", ")
                        ))
                    })?);
                }
                ("separator", Value::String(separator)) => look.separator = Some(separator.to_str()?.to_string()),
                ("pretty", Value::Boolean(pretty)) => look.pretty = Some(pretty),
                ("header", Value::Boolean(header)) => look.header = Some(header),
                ("format" | "style" | "separator" | "pretty" | "header", value) => {
                    return Err(Error::runtime(format!(
                        "write: bad value for {key}: {}",
                        value.type_name()
                    )))
                }
                _ => return Err(Error::runtime(format!("write: unknown option \"{key}\""))),
            }
        }
        match parts {
            Some(parts) => self.session.write_split(self.node.clone(), parts, chosen, look),
            None => self.session.write(self.node.clone(), output, chosen, look),
        }
        Ok(())
    }

    /// Registers the stream as written to standard output.
    /// The last step of the stream.
    pub fn node(&self) -> Rc<Node> {
        self.node.clone()
    }

    pub fn print(&self) {
        self.session
            .write(self.node.clone(), Output::Stdout, None, Look::default());
    }
}

/// The parts of `text` if it names columns in braces, as `"out/{customer}.csv"` does:
/// each is text as it stands (`Ok`) or the name of a column (`Err`). A name that is a
/// whole number from 1 is read by its users as a position. `None` if no column is
/// named.
fn interpolated(text: &str) -> Option<Vec<std::result::Result<String, String>>> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(length) = rest[open..].find('}').filter(|length| *length > 1) else {
            break;
        };
        if open > 0 {
            parts.push(Ok(rest[..open].to_string()));
        }
        parts.push(Err(rest[open + 1..open + length].to_string()));
        rest = &rest[open + length + 1..];
    }
    if parts.is_empty() {
        return None;
    }
    if !rest.is_empty() {
        parts.push(Ok(rest.to_string()));
    }
    Some(parts)
}

/// Checks that each ranking function among the columns of the step called `step` has an
/// order to rank by.
fn ordered(columns: &[SelectColumn], step: &str) -> mlua::Result<()> {
    for column in columns {
        if let SelectExpr::Aggregate(function, _, Some(frame)) = &column.expr {
            if function.ranks() && frame.order.is_empty() {
                return Err(Error::runtime(format!(
                    "{step}: {name} needs an order, e.g. {name}():window {{ order = {{ \"total\" }} }}",
                    name = function.name()
                )));
            }
        }
    }
    Ok(())
}

/// The columns that a table given to `select` or `match` describes, in the order
/// written. NOTE: this relies on hawk's Lua, whose tables keep that order; see
/// `vendor/README.md`.
fn columns(lua: &Lua, table: Table) -> mlua::Result<Vec<SelectColumn>> {
    let mut columns = Vec::new();
    let listed = table.raw_len();
    for pair in table.pairs::<Value, Value>() {
        columns.push(match pair? {
            (Value::Integer(index), value) if index >= 1 && index as usize <= listed => SelectColumn {
                name: None,
                expr: reference(value)?,
            },
            (key, value) => named_column(lua, key, value)?,
        });
    }
    if columns.is_empty() {
        return Err(Error::runtime("select: no columns given"));
    }
    Ok(columns)
}

/// The format called `name`, for an option of the function called `function`.
fn format(function: &str, name: &str) -> mlua::Result<Format> {
    Format::named(name).ok_or_else(|| Error::runtime(format!("{function}: unknown format \"{name}\"")))
}

/// The Lua object for an aggregate, e.g. what `sum("qty")` returns.
#[derive(Clone)]
pub struct Aggregate(pub(super) SelectExpr);

impl UserData for Aggregate {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("window", |lua, this, options: Option<Table>| this.window(lua, options));
        methods.add_method("over", |lua, this, columns: mlua::Variadic<Value>| {
            this.over(lua, columns)
        });
        methods.add_method("where", |lua, this, condition: Value| this.filtered(lua, condition));
        methods.add_method("filter", |lua, this, condition: Value| this.filtered(lua, condition));
        methods.add_method("as", |_, this, template: String| match &this.0 {
            SelectExpr::Aggregate(function, Some(of), frame) => match &**of {
                SelectExpr::Matching(matcher) => Ok(Aggregate(SelectExpr::Aggregate(
                    function.clone(),
                    Some(Box::new(SelectExpr::Matching(Rc::new(matcher.with_template(template))))),
                    frame.clone(),
                ))),
                _ => Err(Error::runtime(
                    "as: only an aggregate of matching() takes a template; give the column a name instead",
                )),
            },
            _ => Err(Error::runtime(
                "as: only an aggregate of matching() takes a template; give the column a name instead",
            )),
        });
    }
}

impl Aggregate {
    /// `sum(column)` and the like. The column is a column reference or a function of the
    /// row, and only a count may leave it out.
    pub fn new(lua: &Lua, kind: Kind, column: Value) -> mlua::Result<Self> {
        let of = match (&kind, column) {
            (Kind::Count, Value::Nil) => None,
            (Kind::Collect, Value::Nil) => Some(Box::new(column_of(lua, kind.name(), Value::Integer(0))?)),
            (_, column) => Some(Box::new(column_of(lua, kind.name(), column)?)),
        };
        Ok(Aggregate(SelectExpr::Aggregate(
            WindowFunction::Aggregate(kind),
            of,
            None,
        )))
    }

    /// `lag(column [, rows])` and `lead(column [, rows])`, where `rows` is 1 if left out.
    /// `function` is called with `rows`.
    pub fn neighbour(
        lua: &Lua,
        function: fn(usize) -> WindowFunction,
        column: Value,
        rows: Option<usize>,
        default: Value,
    ) -> mlua::Result<Self> {
        let function = function(rows.unwrap_or(1));
        let of = Some(Box::new(column_of(lua, function.name(), column)?));
        let mut frame = whole_frame();
        frame.default = super::row::from_lua(default, 0).map_err(|error| Error::runtime(error.to_string()))?;
        Ok(Aggregate(SelectExpr::Aggregate(function, of, Some(Box::new(frame)))))
    }

    /// `nth_value(column, nth)`, where `nth` counts the rows of the frame from 1, or
    /// from -1 at its last row.
    pub fn nth(lua: &Lua, column: Value, nth: i64) -> mlua::Result<Self> {
        let function = match nth {
            0 => {
                return Err(Error::runtime(
                    "nth_value: rows are counted from 1, or from -1 at the end",
                ))
            }
            nth if nth > 0 => WindowFunction::Nth(nth as usize),
            nth => WindowFunction::NthLast(nth.unsigned_abs() as usize),
        };
        let of = Some(Box::new(column_of(lua, "nth_value", column)?));
        Ok(Aggregate(SelectExpr::Aggregate(
            function,
            of,
            Some(Box::new(whole_frame())),
        )))
    }

    /// `first_value(column)` and `last_value(column)`.
    pub fn end(lua: &Lua, function: WindowFunction, column: Value) -> mlua::Result<Self> {
        let of = Some(Box::new(column_of(lua, function.name(), column)?));
        Ok(Aggregate(SelectExpr::Aggregate(
            function,
            of,
            Some(Box::new(whole_frame())),
        )))
    }

    /// `row_number()`, `rank()` and the other functions that read no column.
    pub fn place(function: WindowFunction) -> Self {
        Aggregate(SelectExpr::Aggregate(function, None, Some(Box::new(whole_frame()))))
    }

    /// `:window([options])`, which makes the aggregate windowed. The options are `by`,
    /// `order`, `preceding`, `following`, `unit`, `exclude` and `ignore_nulls`; see
    /// `window::Over`. `preceding = 9` is a
    /// frame from 9 rows before the row to `following`, which is 0 if left out. A pair
    /// gives both ends on one side of the row, e.g. `preceding = { 3, 1 }` is from 3
    /// rows before it to 1 row before it.
    fn window(&self, lua: &Lua, options: Option<Table>) -> mlua::Result<Self> {
        let SelectExpr::Aggregate(function, of, given) = &self.0 else {
            unreachable!("an Aggregate always holds SelectExpr::Aggregate");
        };
        let mut frame = whole_frame();
        if let Some(given) = given {
            frame.default = given.default.clone();
        }
        let (mut preceding, mut following) = (None, None);
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            let (key, value) = pair?;
            match key.as_str() {
                "by" => {
                    frame.by = match order_keys(lua, "window", listed(lua, value)?) {
                        Ok(keys) if keys.iter().all(|(_, direction)| *direction == Direction::default()) => {
                            keys.into_iter().map(|(key, _)| key).collect()
                        }
                        Ok(_) => return Err(Error::runtime("window: desc() is for order, not by")),
                        Err(error) => return Err(error),
                    }
                }
                "order" => frame.order = order_keys(lua, "window", listed(lua, value)?)?,
                "preceding" | "following" if !function.framed() => {
                    return Err(Error::runtime(format!(
                        "{}: takes no preceding or following",
                        function.name()
                    )))
                }
                "preceding" => preceding = Some(value),
                "following" => following = Some(value),
                "unit" | "exclude" if !function.framed() => {
                    return Err(Error::runtime(format!("{}: takes no {key}", function.name())))
                }
                "unit" => {
                    frame.unit = match value.as_string().and_then(|unit| unit.to_str().ok()).as_deref() {
                        Some("rows") => Unit::Rows,
                        Some("groups") => Unit::Groups,
                        Some("range") => Unit::Range,
                        _ => return Err(Error::runtime("window: unit must be \"rows\", \"groups\" or \"range\"")),
                    }
                }
                "exclude" => {
                    frame.exclude = match value.as_string().and_then(|exclude| exclude.to_str().ok()).as_deref() {
                        Some("current") => Exclude::Current,
                        Some("group") => Exclude::Group,
                        Some("ties") => Exclude::Ties,
                        _ => {
                            return Err(Error::runtime(
                                "window: exclude must be \"current\", \"group\" or \"ties\"",
                            ))
                        }
                    }
                }
                "ignore_nulls" if !function.reads_a_row() => {
                    return Err(Error::runtime(format!(
                        "{}: takes no ignore_nulls; an aggregate always skips nulls",
                        function.name()
                    )))
                }
                "ignore_nulls" => frame.ignore_nulls = !matches!(value, Value::Nil | Value::Boolean(false)),
                _ => return Err(Error::runtime(format!("window: unknown option \"{key}\""))),
            }
        }
        (frame.start, frame.end) = match (preceding, following) {
            (Some(Value::Table(_)), Some(_)) | (Some(_), Some(Value::Table(_))) => {
                return Err(Error::runtime(
                    "window: a pair gives both ends of the frame, so the other option cannot be given",
                ))
            }
            (Some(Value::Table(pair)), None) => {
                let (far, near) = (
                    bound("preceding", pair.get(1)?, frame.unit)?,
                    bound("preceding", pair.get(2)?, frame.unit)?,
                );
                match (far, near) {
                    (far, Some(near)) if pair.raw_len() == 2 && far.is_none_or(|far| far >= near) => {
                        (far.map(|far| -far), Some(-near))
                    }
                    _ => {
                        return Err(Error::runtime(
                            "window: preceding = { a, b } needs a >= b, and b a number of rows",
                        ))
                    }
                }
            }
            (None, Some(Value::Table(pair))) => {
                let (near, far) = (
                    bound("following", pair.get(1)?, frame.unit)?,
                    bound("following", pair.get(2)?, frame.unit)?,
                );
                match (near, far) {
                    (Some(near), far) if pair.raw_len() == 2 && far.is_none_or(|far| far >= near) => (Some(near), far),
                    _ => {
                        return Err(Error::runtime(
                            "window: following = { a, b } needs a <= b, and a a number of rows",
                        ))
                    }
                }
            }
            (preceding, following) => (
                match preceding {
                    Some(rows) => bound("preceding", rows, frame.unit)?.map(|rows| -rows),
                    None => None,
                },
                match following {
                    Some(rows) => bound("following", rows, frame.unit)?,
                    None => Some(0),
                },
            ),
        };
        let measured = [frame.start, frame.end]
            .iter()
            .any(|end| !matches!(end, None | Some(0)));
        if frame.unit == Unit::Range && measured && frame.order.len() != 1 {
            return Err(Error::runtime(
                "window: a range frame with a distance needs exactly one order column",
            ));
        }
        Ok(Aggregate(SelectExpr::Aggregate(
            function.clone(),
            of.clone(),
            Some(Box::new(frame)),
        )))
    }

    /// `:over(columns...)`, which gives each row the aggregate of all the rows that are
    /// equal to it in the columns, or of every row if there are none.
    fn over(&self, lua: &Lua, columns: mlua::Variadic<Value>) -> mlua::Result<Self> {
        let SelectExpr::Aggregate(function, ..) = &self.0 else {
            unreachable!("an Aggregate always holds SelectExpr::Aggregate");
        };
        if !function.framed() {
            return Err(Error::runtime(format!(
                "{}: takes no over; use window()",
                function.name()
            )));
        }
        if columns.iter().any(Value::is_nil) {
            return Err(Error::runtime("over: expected a column, got nil"));
        }
        let options = lua.create_table()?;
        options.set("by", lua.create_sequence_from(columns)?)?;
        options.set("preceding", f64::INFINITY)?;
        options.set("following", f64::INFINITY)?;
        self.window(lua, Some(options))
    }

    /// `:where(condition)`, which makes the aggregate take in only the rows that pass the
    /// condition: a function of the row, or an expression in a string.
    fn filtered(&self, lua: &Lua, condition: Value) -> mlua::Result<Self> {
        let SelectExpr::Aggregate(function, of, frame) = &self.0 else {
            unreachable!("an Aggregate always holds SelectExpr::Aggregate");
        };
        if !matches!(function, WindowFunction::Aggregate(_)) {
            return Err(Error::runtime(format!("{}: takes no where", function.name())));
        }
        let test = match condition {
            Value::Function(test) => RowFunction::new(lua, test)?,
            Value::String(text) => {
                RowFunction::expression(lua, &text.to_str()?, lua.named_registry_value(super::ENVIRONMENT)?)?
            }
            other => {
                return Err(Error::runtime(format!(
                    "where: expected a function or a string, got {}",
                    other.type_name()
                )))
            }
        };
        let of = Some(Box::new(SelectExpr::Filtered(test.into(), of.clone())));
        Ok(Aggregate(SelectExpr::Aggregate(function.clone(), of, frame.clone())))
    }
}

/// The frame of a windowed column that was given no options: every row of the input so
/// far, in the order rows arrive.
fn whole_frame() -> Frame {
    Frame {
        by: Vec::new(),
        order: Vec::new(),
        unit: Unit::Rows,
        start: None,
        end: Some(0),
        exclude: Exclude::Nothing,
        ignore_nulls: false,
        default: crate::value::Value::Null,
    }
}

/// The column that the aggregate called `aggregate` reads.
fn column_of(lua: &Lua, aggregate: &str, column: Value) -> mlua::Result<SelectExpr> {
    match column {
        Value::Nil => Err(Error::runtime(format!("{aggregate}: expected a column"))),
        column => match computed(lua, column)? {
            SelectExpr::Aggregate(..) => Err(Error::runtime(format!(
                "{aggregate}: an aggregate cannot be given an aggregate"
            ))),
            of => Ok(of),
        },
    }
}

/// A distance from the current row that the window option called `option` gives, or
/// `None` for `unbounded`, which is `math.huge`. It is a number of rows or groups, or
/// for `Unit::Range` a number or a duration, in units of `1 / RANGE_SCALE`.
fn bound(option: &str, value: Value, unit: Unit) -> mlua::Result<Option<i64>> {
    let scaled = |distance: f64| match distance * RANGE_SCALE {
        distance if (0.0..9e18).contains(&distance) => Ok(Some(distance.round() as i64)),
        _ => Err(Error::runtime(format!("window: {option} is out of range"))),
    };
    let duration = match &value {
        Value::UserData(data) => match data.borrow::<super::typed::Typed>() {
            Ok(typed) => match &typed.0 {
                Scalar::Duration(duration) => Some(duration.as_secs_f64()),
                _ => None,
            },
            Err(_) => None,
        },
        _ => None,
    };
    match (unit, value, duration) {
        (_, Value::Number(rows), _) if rows == f64::INFINITY => Ok(None),
        (Unit::Range, _, Some(seconds)) => scaled(seconds),
        (Unit::Range, Value::Integer(distance), _) => scaled(distance as f64),
        (Unit::Range, Value::Number(distance), _) => scaled(distance),
        (Unit::Range, ..) => Err(Error::runtime(format!(
            "window: {option} must be a number or a duration, 0 or more, or unbounded"
        ))),
        (_, Value::Integer(rows), _) if rows >= 0 => Ok(Some(rows)),
        _ => Err(Error::runtime(format!(
            "window: {option} must be a number of rows, 0 or more, or unbounded"
        ))),
    }
}

/// `value` as a list: itself if it is a table, and otherwise a table holding it.
fn listed(lua: &Lua, value: Value) -> mlua::Result<Table> {
    match value {
        Value::Table(table) => Ok(table),
        value => lua.create_sequence_from([value]),
    }
}

/// The joins by their names, as functions and methods.
pub(super) const JOINS: [(&str, JoinKind); 7] = [
    ("join", JoinKind::Inner),
    ("left_join", JoinKind::Left),
    ("right_join", JoinKind::Right),
    ("full_join", JoinKind::Full),
    ("semi_join", JoinKind::Semi),
    ("anti_join", JoinKind::Anti),
    ("cross_join", JoinKind::Cross),
];

/// The columns to order by that a list given to the function called `function`
/// describes, each with whether it is descending, which `desc(column)` says.
fn order_keys(lua: &Lua, function: &str, columns: Table) -> mlua::Result<Vec<(SelectExpr, Direction)>> {
    let mut keys = Vec::new();
    for column in columns.sequence_values::<Value>() {
        keys.push(match column? {
            Value::UserData(data) if data.is::<Descending>() => {
                let ordered = data.borrow::<Descending>()?;
                (ordered.0.clone(), ordered.1)
            }
            column => match computed(lua, column)? {
                SelectExpr::Aggregate(..) => {
                    return Err(Error::runtime(format!("{function}: an aggregate is not a column")))
                }
                key => (key, Direction::default()),
            },
        });
    }
    Ok(keys)
}

/// The Lua object that `matching(pattern)` returns, which stands for the input columns
/// whose names the pattern matches; see `matching.rs`. The pattern is a regular
/// expression or a function of the name.
///
/// The global `matching` is the pattern that chooses every column, and calling it, as in
/// `matching "^q"`, gives another.
pub struct Pattern(pub Rc<Matcher>);

impl UserData for Pattern {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("as", |_, this, template: String| {
            Ok(Pattern(Rc::new(this.0.with_template(template))))
        });
        methods.add_meta_method(MetaMethod::Call, |_, _, pattern: Value| Pattern::new(pattern));
    }
}

impl Pattern {
    /// The pattern `matching(pattern)` gives: a regular expression, a function of the
    /// name, or nothing for every column.
    pub fn new(pattern: Value) -> mlua::Result<Self> {
        let test =
            match pattern {
                Value::Nil => Test::Regex(regex::Regex::new("").expect("an empty pattern is valid")),
                Value::String(pattern) => {
                    let pattern = pattern.to_str()?;
                    Test::Regex(regex::Regex::new(&pattern).map_err(|error| {
                        Error::runtime(format!("matching: \"{pattern}\" is not a pattern: {error}"))
                    })?)
                }
                Value::Function(function) => Test::Function(Box::new(move |name| match function.call::<Value>(name) {
                    Ok(passed) => Ok(!matches!(passed, Value::Nil | Value::Boolean(false))),
                    Err(error) => Err(anyhow::anyhow!("matching: {error}")),
                })),
                other => {
                    return Err(Error::runtime(format!(
                        "matching: expected a pattern or a function of the name, got {}",
                        other.type_name()
                    )))
                }
            };
        Ok(Pattern(Rc::new(Matcher {
            test: Rc::new(test),
            template: None,
        })))
    }
}

/// The Lua object that `desc(column)` and `nulls_first(column)` return, for `sort` and
/// the order of a window.
#[derive(Clone)]
pub struct Descending(pub(super) SelectExpr, pub(super) Direction);

impl UserData for Descending {}

impl Descending {
    /// `desc(column)` or `nulls_first(column)`, where the column may be what the other
    /// returned, e.g. `nulls_first(desc "total")`.
    pub fn new(lua: &Lua, function: &str, column: Value, change: fn(&mut Direction)) -> mlua::Result<Self> {
        let mut ordered = match column {
            Value::UserData(data) if data.is::<Descending>() => data.borrow::<Descending>()?.clone(),
            column => match computed(lua, column)? {
                SelectExpr::Aggregate(..) => {
                    return Err(Error::runtime(format!("{function}: an aggregate is not a column")))
                }
                column => Descending(column, Direction::default()),
            },
        };
        change(&mut ordered.1);
        Ok(ordered)
    }
}

/// What a column takes its value from: a function of the row, or anything `reference()`
/// takes.
fn computed(lua: &Lua, value: Value) -> mlua::Result<SelectExpr> {
    match value {
        Value::Function(function) => Ok(SelectExpr::Compute(RowFunction::new(lua, function)?.into())),
        value => reference(value),
    }
}

/// A reference to an input column: a name, or a 1-based position. A negative position
/// counts back from the last column, which is -1, and position 0 is the whole row. An
/// aggregate is taken too, e.g. `sum("qty")`.
fn reference(value: Value) -> mlua::Result<SelectExpr> {
    match value {
        Value::UserData(data) if data.is::<Aggregate>() => Ok(data.borrow::<Aggregate>()?.0.clone()),
        Value::UserData(data) if data.is::<Pattern>() => Ok(SelectExpr::Matching(data.borrow::<Pattern>()?.0.clone())),
        Value::String(name) => Ok(SelectExpr::Name(name.to_str()?.to_string())),
        Value::Integer(position) if position >= 1 => Ok(SelectExpr::Position(position as usize - 1)),
        Value::Integer(0) => Ok(SelectExpr::Whole),
        Value::Integer(position) => Ok(SelectExpr::FromEnd(position.unsigned_abs() as usize)),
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
    Ok(SelectColumn {
        name: Some(name.to_str()?.to_string()),
        expr: computed(lua, value)?,
    })
}

impl UserData for Stream {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("where", |lua, this, (condition, helpers): (Value, Option<Table>)| {
            this.filter(lua, condition, helpers)
        });
        methods.add_method("filter", |lua, this, (condition, helpers): (Value, Option<Table>)| {
            this.filter(lua, condition, helpers)
        });
        methods.add_method("between", |lua, this, (start, stop): (Value, Value)| {
            this.between(lua, start, stop)
        });
        methods.add_method("select", |lua, this, columns: Table| this.select(lua, columns));
        methods.add_method("write", |lua, this, (path, options): (Value, Option<Table>)| {
            this.unconfined("write")?;
            this.write(lua, path, options)
        });
        methods.add_method("match", |lua, this, condition: Value| {
            this.matched(lua, condition, false)
        });
        methods.add_method("match_all", |lua, this, condition: Value| {
            this.matched(lua, condition, true)
        });
        methods.add_method("begin", |lua, this, function: Function| this.begin(lua, function));
        methods.add_method("map", |lua, this, change: Value| this.map(lua, change));
        methods.add_method("update", |lua, this, change: Value| this.update(lua, change));
        methods.add_method("insert", |lua, this, rows: Value| this.insert(lua, rows));
        methods.add_method("merge", |lua, this, (other, options): (Given, Table)| {
            this.merge(lua, &other.0, options)
        });
        // `each(function)` runs the stream now, and calls the function with each row.
        methods.add_method("each", |lua, this, function: mlua::Function| {
            this.unconfined("each")?;
            let function = this.function(lua, function)?;
            let raised = Rc::new(RefCell::new(None));
            let kept = raised.clone();
            let each: super::plan::Each = Rc::new(RefCell::new(move |row: crate::record::Row<'_>| {
                function.call::<()>(row).map_err(|error| {
                    *kept.borrow_mut() = Some(error.clone());
                    anyhow::anyhow!("{error}")
                })
            }));
            let result = this.each(each);
            match (result, raised.take()) {
                (Ok(()), _) => Ok(()),
                (Err(_), Some(error)) => Err(error),
                (Err(error), None) => Err(Error::runtime(format!("each: {error:#}"))),
            }
        });
        methods.add_method("drop", |_, this, columns: Table| this.drop(columns));
        methods.add_method("format", |lua, this, arguments: mlua::MultiValue| {
            this.format(lua, arguments)
        });
        methods.add_method("finish", |lua, this, function: Function| this.finish(lua, function));
        methods.add_method("distinct", |lua, this, columns: Option<Table>| {
            this.distinct(lua, columns)
        });
        methods.add_method("sort", |lua, this, columns: Table| this.sort(lua, columns));
        methods.add_method("summarize", |_, this, statistics: Option<Table>| {
            this.summarize(statistics)
        });
        for (name, kind) in JOINS {
            methods.add_method(
                name,
                move |lua, this, (other, keys, renames): (Given, Value, Option<Table>)| {
                    this.join(lua, name, kind, &other.0, keys, renames)
                },
            );
        }
        for (name, op) in [
            ("concat", SetOp::Concat),
            ("union", SetOp::Union),
            ("intersect", SetOp::Intersect),
            ("except", SetOp::Except),
        ] {
            methods.add_method(name, move |_, this, other: Given| Ok(this.combine(&other.0, op)));
        }
        methods.add_method("pivot", |lua, this, options: Table| this.pivot(lua, options));
        methods.add_method("unpivot", |_, this, options: Table| this.unpivot(options));
        methods.add_method("unnest", |_, this, (column, options): (String, Option<Table>)| {
            this.unnest(column, options)
        });
        methods.add_method("skip", |_, this, count: u64| Ok(this.skip(count)));
        methods.add_method("snapshot", |_, this, ()| {
            this.unconfined("snapshot")?;
            Ok(this.snapshot())
        });
        methods.add_method("tail", |_, this, count: usize| Ok(this.tail(count)));
        methods.add_method("sample", |_, this, (amount, seed): (Value, Option<u64>)| {
            this.sample(amount, seed)
        });
        methods.add_method("rollup", |_, this, ()| this.subtotals("rollup", Sets::Rollup));
        methods.add_method("cube", |_, this, ()| this.subtotals("cube", Sets::Cube));
        methods.add_method("grouping_sets", |lua, this, sets: Vec<Value>| {
            let mut named = Vec::new();
            for set in sets {
                named.push(
                    listed(lua, set)?
                        .sequence_values::<String>()
                        .collect::<mlua::Result<_>>()?,
                );
            }
            this.subtotals("grouping_sets", Sets::Named(named))
        });
        methods.add_method("head", |_, this, count: u64| Ok(this.head(count)));
        methods.add_method("live", |_, this, options: Option<Table>| this.live(options));
        methods.add_method("explain", |_, this, ()| this.explain());
        methods.add_method("threads", |_, this, count: i64| {
            this.unconfined("threads")?;
            this.threads(count)
        });
        methods.add_method("reduce", |lua, this, (start, function): (Value, Function)| {
            this.reduce(lua, start, function)
        });
        methods.add_method("stop", |lua, this, condition: Value| this.stop(lua, condition));
        methods.add_method("expect", |_, this, names: Table| this.expect(names));
        methods.add_method(
            "schema",
            |_, this, schema: mlua::AnyUserData| match super::schema::schema_of(&schema) {
                Some(schema) => Ok(this.conform(schema)),
                None => Err(Error::runtime("schema: expected a schema, e.g. stream:schema(order)")),
            },
        );
        methods.add_meta_method(MetaMethod::Call, |lua, this, argument: Value| this.call(lua, argument));
    }
}

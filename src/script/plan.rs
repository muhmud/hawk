use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::{anyhow, bail, Result};
use mlua::{Function, Table};

use super::row::{self, RowFunction, State};
use crate::format::{Cursor, Format, Source};
use crate::group::{Distinct, Group, GroupColumn, GroupExpr};
use crate::io::Output;
use crate::record::{Layout, Row};
use crate::scalar::{self, Kind as ScalarKind};
use crate::sort::{Head, Sort, SortKey};
use crate::stage::{
    self, Act, Acted, Begin, Column, Expect, Expr, Fanout, Filter, Finish, Match, Rule, Select, Stage, Stop, Test,
};
use crate::value::Value;
use crate::window::{Exclude, Function as WindowFunction, Over, Unit, Window, WindowColumn, WindowExpr};

/// One step of a stream, as a program describes it. A stream is the chain of nodes from
/// a `Source` down to the node the program holds.
pub enum Node {
    Source(Source),
    Where {
        parent: Rc<Node>,
        test: RowFunction,
    },
    Select {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
    },
    Match {
        parent: Rc<Node>,
        rules: Vec<MatchRule>,
        /// Whether a row goes to every rule it passes, and not only the first.
        all: bool,
    },
    Expect {
        parent: Rc<Node>,
        names: Vec<String>,
    },
    /// Calls `function` with the column names before the first row, and keeps what it
    /// returns in `state`.
    Begin {
        parent: Rc<Node>,
        function: Function,
        state: Rc<State>,
    },
    /// See `RowFunction::update()`.
    Update {
        parent: Rc<Node>,
        function: RowFunction,
    },
    /// See `RowFunction::end()`.
    Finish {
        parent: Rc<Node>,
        function: RowFunction,
    },
    /// See `stage::Stop`.
    Stop {
        parent: Rc<Node>,
        test: RowFunction,
    },
    /// A `select` with an aggregate among its columns; see `group::Group`.
    Group {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
    },
    /// A `select` with a windowed column among its columns; see `window::Window`.
    Window {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
    },
    /// See `group::Distinct`.
    Distinct {
        parent: Rc<Node>,
        columns: Vec<SelectExpr>,
    },
    /// The columns to order by, each with whether it is descending; see `sort::Sort`.
    Sort {
        parent: Rc<Node>,
        keys: Vec<(SelectExpr, bool)>,
    },
    Head {
        parent: Rc<Node>,
        count: u64,
    },
    /// Converts the listed columns to scalars; see `scalar::convert()`.
    Cast {
        parent: Rc<Node>,
        columns: Vec<(CastColumn, ScalarKind)>,
    },
    /// Calls `function` with `value` and each row, and keeps what it returns in `value`.
    /// Its only output is one row, made from the last `value`.
    Reduce {
        parent: Rc<Node>,
        function: RowFunction,
        value: Rc<State>,
    },
}

impl Node {
    /// The node whose rows this one receives, which every node but a source has.
    fn parent(&self) -> Option<&Rc<Node>> {
        match self {
            Node::Source(_) => None,
            Node::Where { parent, .. }
            | Node::Select { parent, .. }
            | Node::Match { parent, .. }
            | Node::Expect { parent, .. }
            | Node::Begin { parent, .. }
            | Node::Update { parent, .. }
            | Node::Finish { parent, .. }
            | Node::Stop { parent, .. }
            | Node::Group { parent, .. }
            | Node::Window { parent, .. }
            | Node::Distinct { parent, .. }
            | Node::Sort { parent, .. }
            | Node::Head { parent, .. }
            | Node::Cast { parent, .. }
            | Node::Reduce { parent, .. } => Some(parent),
        }
    }
}

/// One rule of a `match`: a condition and what to do with the rows it takes. Without a
/// condition the rule takes every row.
#[derive(Clone)]
pub struct MatchRule {
    pub test: Option<RowFunction>,
    pub output: MatchOutput,
}

#[derive(Clone)]
pub enum MatchOutput {
    /// Passes the row on unchanged.
    Same,
    Columns(Vec<SelectColumn>),
    /// A function of the row that returns the row to pass on; see `RowFunction::act()`.
    Action(RowFunction),
}

#[derive(Clone)]
pub struct SelectColumn {
    pub name: Option<String>,
    pub expr: SelectExpr,
}

#[derive(Clone)]
pub enum SelectExpr {
    Name(String),
    /// A 0-based input position.
    Position(usize),
    /// A position counted from the end of the row, where 1 is the last field.
    FromEnd(usize),
    /// The whole row.
    Whole,
    /// The column of an aggregate that takes in only the rows that pass a test; see
    /// `Expr::Filtered`.
    Filtered(RowFunction, Option<Box<SelectExpr>>),
    /// An aggregate of a column, e.g. `sum("qty")`, or another function of several
    /// rows, e.g. `lag("qty")`. The column is left out where the function reads none.
    /// With a frame it is windowed, and without one it is an aggregate of a group.
    Aggregate(WindowFunction, Option<Box<SelectExpr>>, Option<Box<Frame>>),
    Compute(RowFunction),
}

/// The rows a windowed column works over; see `window::Over`.
#[derive(Clone)]
pub struct Frame {
    pub by: Vec<SelectExpr>,
    /// The columns to order by, each with whether it is descending.
    pub order: Vec<(SelectExpr, bool)>,
    pub unit: Unit,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub exclude: Exclude,
    pub ignore_nulls: bool,
}

/// What a running program shares between its streams.
pub struct Session {
    /// The environment the program runs in, which is where a `where` expression finds
    /// the program's own global names.
    pub env: Table,
    /// Whether a source has a header row when the program does not say. When `None`,
    /// the source's format decides.
    pub header: Option<bool>,
    /// Set once the program derives any stream, to tell a program that forgot to write
    /// its result from one that never built one.
    pub derived: Cell<bool>,
    /// Where the source being read has got to, which the program reads through `at`.
    pub cursor: Rc<Cursor>,
    /// The format of standard output when the program does not say.
    output: Option<Format>,
    outputs: RefCell<Vec<Written>>,
}

/// A stream registered with `write()`.
struct Written {
    node: Rc<Node>,
    output: Output,
    /// The format `write()` was given, if any.
    format: Option<Format>,
}

impl Session {
    pub fn new(env: Table, header: Option<bool>, output: Option<Format>) -> Self {
        Session {
            env,
            header,
            output,
            derived: Cell::new(false),
            cursor: Rc::new(Cursor::default()),
            outputs: RefCell::new(Vec::new()),
        }
    }

    pub fn write(&self, node: Rc<Node>, output: Output, format: Option<Format>) {
        self.outputs.borrow_mut().push(Written { node, output, format });
    }

    /// The format an output is written in: the one `write()` was given, or the one the
    /// file's extension stands for, or for standard output the one given on the command
    /// line. Failing those, it is the format of the source the stream reads.
    fn format(&self, node: &Rc<Node>, output: &Output, format: Option<Format>) -> Format {
        let implied = || match output {
            Output::Stdout => self.output,
            Output::File(path) => Format::of_path(path),
        };
        format.or_else(implied).unwrap_or_else(|| source(node).format())
    }

    pub fn has_outputs(&self) -> bool {
        !self.outputs.borrow().is_empty()
    }

    /// Runs every output registered with `write()`. Each source is read once, however
    /// many outputs it feeds.
    pub fn execute(&self) -> Result<()> {
        let mut consumers: HashMap<*const Node, Vec<Consumer>> = HashMap::new();
        let mut sources: Vec<Rc<Node>> = Vec::new();
        for Written { node, output, format } in self.outputs.borrow().iter() {
            let format = self.format(node, output, *format);
            consumers.entry(Rc::as_ptr(node)).or_default().push(Consumer::Sink(
                output.clone(),
                format,
                source(node).header == Some(true),
            ));
            let mut node = node.clone();
            loop {
                let Some(parent) = node.parent().cloned() else {
                    if !sources.iter().any(|source| Rc::ptr_eq(source, &node)) {
                        sources.push(node.clone());
                    }
                    break;
                };
                let siblings = consumers.entry(Rc::as_ptr(&parent)).or_default();
                if siblings
                    .iter()
                    .any(|consumer| matches!(consumer, Consumer::Node(other) if Rc::ptr_eq(other, &node)))
                {
                    break;
                }
                siblings.push(Consumer::Node(node));
                node = parent;
            }
        }
        for source in sources {
            let mut stage = stage_after(&source, &self.cursor, &mut consumers)?;
            if let Node::Source(source) = &*source {
                source.run(&self.cursor, &mut *stage)?;
            }
        }
        Ok(())
    }
}

/// The source that the stream ending at `node` reads.
fn source(node: &Rc<Node>) -> &Source {
    match (&**node, node.parent()) {
        (Node::Source(source), _) => source,
        (_, Some(parent)) => self::source(parent),
        (_, None) => unreachable!("only a source has no parent"),
    }
}

/// Something that receives the rows of a node.
enum Consumer {
    Node(Rc<Node>),
    /// An output, its format, and whether its source was said to have a header row.
    Sink(Output, Format, bool),
}

/// Builds the stage that receives the rows of `node`, which fans out if `node` has
/// more than one consumer.
fn stage_after(
    node: &Rc<Node>,
    cursor: &Rc<Cursor>,
    consumers: &mut HashMap<*const Node, Vec<Consumer>>,
) -> Result<Box<dyn Stage>> {
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    for consumer in consumers.remove(&Rc::as_ptr(node)).unwrap_or_default() {
        stages.push(match consumer {
            Consumer::Sink(output, format, header) => format.sink(&output, header)?,
            Consumer::Node(child) => {
                let next = stage_after(&child, cursor, consumers)?;
                match &*child {
                    Node::Source(_) => unreachable!("a source is never the consumer of another node"),
                    Node::Where { test, .. } => {
                        let test = test.clone();
                        Box::new(Filter::new(Box::new(move |row| test.test(row)), next))
                    }
                    Node::Select { columns, .. } => Box::new(Select::new(columns.iter().map(column).collect(), next)),
                    Node::Match { rules, all, .. } => {
                        Box::new(Match::new(rules.iter().map(rule).collect(), *all, next))
                    }
                    Node::Expect { names, .. } => Box::new(Expect::new(names.clone(), next)),
                    Node::Begin { function, state, .. } => {
                        let (function, state) = (function.clone(), state.clone());
                        let begin = move |layout: &Layout| {
                            *state.borrow_mut() = function.call(layout.columns().map(column_names))?;
                            Ok(())
                        };
                        Box::new(Begin::new(Box::new(begin), next))
                    }
                    Node::Update { function, .. } => {
                        let function = function.clone();
                        Box::new(Act::new(
                            Box::new(move |row, emitted| function.update(row, emitted)),
                            next,
                        ))
                    }
                    Node::Finish { function, .. } => {
                        let function = function.clone();
                        Box::new(Finish::new(Box::new(move |emitted| function.end(emitted)), next))
                    }
                    Node::Group { columns, .. } => {
                        Box::new(Group::new(columns.iter().map(group_column).collect(), next))
                    }
                    Node::Window { columns, .. } => {
                        Box::new(Window::new(columns.iter().map(window_column).collect(), next))
                    }
                    Node::Distinct { columns, .. } => Box::new(Distinct::new(columns.iter().map(expr).collect(), next)),
                    Node::Sort { keys, .. } => Box::new(Sort::new(keys.iter().map(sort_key).collect(), next)),
                    Node::Head { count, .. } => Box::new(Head::new(*count, next)),
                    Node::Cast { columns, .. } => {
                        let columns = columns.clone();
                        Box::new(Act::new(Box::new(move |row, _| cast(&columns, row)), next))
                    }
                    Node::Reduce { function, value, .. } => {
                        let (function, held) = (function.clone(), value.clone());
                        let step = move |row: Row<'_>, _: &mut Vec<_>| {
                            function.reduce(row, &held)?;
                            Ok(stage::Acted::Drop)
                        };
                        let held = value.clone();
                        let end = move |rows: &mut Vec<_>| {
                            rows.push(row::reduced(held.borrow().clone())?);
                            Ok(())
                        };
                        Box::new(Act::new(Box::new(step), Box::new(Finish::new(Box::new(end), next))))
                    }
                    Node::Stop { test, .. } => {
                        let test = test.clone();
                        Box::new(Stop::new(Box::new(move |row| test.test(row)), cursor.clone(), next))
                    }
                }
            }
        });
    }
    Ok(match stages.len() {
        1 => stages.remove(0),
        _ => Box::new(Fanout::new(stages)),
    })
}

/// The columns as `begin` is given them. A column without a name has its 1-based
/// position as its name.
fn column_names(columns: &[Option<String>]) -> Vec<String> {
    let name = |(position, column): (usize, &Option<String>)| column.clone().unwrap_or((position + 1).to_string());
    columns.iter().enumerate().map(name).collect()
}

fn rule(rule: &MatchRule) -> Rule {
    let test = rule
        .test
        .clone()
        .map(|test| Box::new(move |row: Row<'_>| test.test(row)) as Test);
    Rule {
        test,
        output: match &rule.output {
            MatchOutput::Same => stage::Output::Same,
            MatchOutput::Columns(columns) => stage::Output::Columns(columns.iter().map(column).collect()),
            MatchOutput::Action(action) => {
                let action = action.clone();
                stage::Output::Action(Box::new(move |row, emitted| action.act(row, emitted)))
            }
        },
    }
}

fn column(column: &SelectColumn) -> Column {
    Column {
        name: column.name.clone(),
        expr: expr(&column.expr),
    }
}

fn group_column(column: &SelectColumn) -> GroupColumn {
    let expr = match &column.expr {
        SelectExpr::Aggregate(WindowFunction::Aggregate(kind), of, None) => {
            GroupExpr::Aggregate(*kind, of.as_deref().map(expr))
        }
        key => GroupExpr::Key(expr(key)),
    };
    GroupColumn {
        name: column.name.clone(),
        expr,
    }
}

fn window_column(column: &SelectColumn) -> WindowColumn {
    let expr = match &column.expr {
        SelectExpr::Aggregate(function, of, Some(frame)) => WindowExpr::Over(Over {
            function: *function,
            of: of.as_deref().map(expr),
            by: frame.by.iter().map(expr).collect(),
            order: frame.order.iter().map(sort_key).collect(),
            unit: frame.unit,
            start: frame.start,
            end: frame.end,
            exclude: frame.exclude,
            ignore_nulls: frame.ignore_nulls,
        }),
        plain => WindowExpr::Plain(expr(plain)),
    };
    WindowColumn {
        name: column.name.clone(),
        expr,
    }
}

fn sort_key((key, descending): &(SelectExpr, bool)) -> SortKey {
    SortKey {
        expr: expr(key),
        descending: *descending,
    }
}

/// NOTE: an aggregate has no `Expr`. `group_column()` and `window_column()` handle
/// one, and nothing else is given one.
fn expr(expr: &SelectExpr) -> Expr {
    match expr {
        SelectExpr::Name(name) => Expr::Name(name.clone()),
        SelectExpr::Position(position) => Expr::Position(*position),
        SelectExpr::FromEnd(back) => Expr::FromEnd(*back),
        SelectExpr::Whole => Expr::Whole,
        SelectExpr::Filtered(test, of) => {
            let test = test.clone();
            Expr::Filtered(
                Box::new(move |row| test.test(row)),
                of.as_deref().map(|of| Box::new(self::expr(of))),
            )
        }
        SelectExpr::Compute(function) => {
            let function = function.clone();
            Expr::Compute(Box::new(move |row| function.compute(row)))
        }
        SelectExpr::Aggregate(..) => unreachable!("an aggregate is only allowed as a column of a select"),
    }
}

/// A column that a `cast` converts.
#[derive(Clone)]
pub enum CastColumn {
    Name(String),
    /// A 1-based position.
    Position(usize),
}

/// The row with each of `columns` converted to its kind.
fn cast(columns: &[(CastColumn, ScalarKind)], row: Row<'_>) -> Result<Acted> {
    let mut fields = row.fields();
    for (column, kind) in columns {
        let (label, found) = match (column, &mut fields) {
            (CastColumn::Name(name), Value::Object(fields)) => (
                name.clone(),
                fields
                    .to_mut()
                    .iter_mut()
                    .find(|(known, _)| known == name)
                    .map(|(_, value)| value),
            ),
            (CastColumn::Position(position), Value::Object(fields)) => (
                position.to_string(),
                fields.to_mut().get_mut(position - 1).map(|(_, value)| value),
            ),
            (CastColumn::Position(position), Value::Array(items)) => {
                (position.to_string(), items.to_mut().get_mut(position - 1))
            }
            (CastColumn::Name(name), _) => (name.clone(), None),
            (CastColumn::Position(position), _) => (position.to_string(), None),
        };
        let Some(value) = found else {
            bail!("cast: a row has no column {label}");
        };
        *value = scalar::convert(*kind, value).map_err(|error| anyhow!("cast: column {label}: {error}"))?;
    }
    Ok(Acted::Row(fields))
}

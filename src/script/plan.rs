use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Result;
use mlua::Table;

use super::row::RowFunction;
use crate::format::{Format, Source};
use crate::io::Output;
use crate::record::Row;
use crate::stage::{self, Column, Expect, Expr, Fanout, Filter, Match, Rule, Select, Stage, Test};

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
    },
    Expect {
        parent: Rc<Node>,
        names: Vec<String>,
    },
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
    /// The whole line of a row of a text source.
    Line,
    Compute(RowFunction),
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
            consumers
                .entry(Rc::as_ptr(node))
                .or_default()
                .push(Consumer::Sink(output.clone(), format));
            let mut node = node.clone();
            loop {
                let parent = match &*node {
                    Node::Source(_) => {
                        if !sources.iter().any(|source| Rc::ptr_eq(source, &node)) {
                            sources.push(node.clone());
                        }
                        break;
                    }
                    Node::Where { parent, .. }
                    | Node::Select { parent, .. }
                    | Node::Match { parent, .. }
                    | Node::Expect { parent, .. } => parent.clone(),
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
            let mut stage = stage_after(&source, &mut consumers)?;
            if let Node::Source(source) = &*source {
                source.run(&mut *stage)?;
            }
        }
        Ok(())
    }
}

/// The source that the stream ending at `node` reads.
fn source(node: &Rc<Node>) -> &Source {
    match &**node {
        Node::Source(source) => source,
        Node::Where { parent, .. }
        | Node::Select { parent, .. }
        | Node::Match { parent, .. }
        | Node::Expect { parent, .. } => source(parent),
    }
}

/// Something that receives the rows of a node.
enum Consumer {
    Node(Rc<Node>),
    Sink(Output, Format),
}

/// Builds the stage that receives the rows of `node`, which fans out if `node` has
/// more than one consumer.
fn stage_after(node: &Rc<Node>, consumers: &mut HashMap<*const Node, Vec<Consumer>>) -> Result<Box<dyn Stage>> {
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    for consumer in consumers.remove(&Rc::as_ptr(node)).unwrap_or_default() {
        stages.push(match consumer {
            Consumer::Sink(output, format) => format.sink(&output)?,
            Consumer::Node(child) => {
                let next = stage_after(&child, consumers)?;
                match &*child {
                    Node::Source(_) => unreachable!("a source is never the consumer of another node"),
                    Node::Where { test, .. } => {
                        let test = test.clone();
                        Box::new(Filter::new(Box::new(move |row| test.test(row)), next))
                    }
                    Node::Select { columns, .. } => Box::new(Select::new(columns.iter().map(column).collect(), next)),
                    Node::Match { rules, .. } => Box::new(Match::new(rules.iter().map(rule).collect(), next)),
                    Node::Expect { names, .. } => Box::new(Expect::new(names.clone(), next)),
                }
            }
        });
    }
    Ok(match stages.len() {
        1 => stages.remove(0),
        _ => Box::new(Fanout::new(stages)),
    })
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
                stage::Output::Action(Box::new(move |row| action.act(row)))
            }
        },
    }
}

fn column(column: &SelectColumn) -> Column {
    let expr = match &column.expr {
        SelectExpr::Name(name) => Expr::Name(name.clone()),
        SelectExpr::Position(position) => Expr::Position(*position),
        SelectExpr::Line => Expr::Line,
        SelectExpr::Compute(function) => {
            let function = function.clone();
            Expr::Compute(Box::new(move |row| function.compute(row)))
        }
    };
    Column {
        name: column.name.clone(),
        expr,
    }
}

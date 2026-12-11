use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Result;
use mlua::Table;

use super::row::RowFunction;
use crate::csv::{CsvSink, CsvSource, Output};
use crate::stage::{Column, Expr, Fanout, Filter, Select, Stage};

/// One step of a stream, as a program describes it. A stream is the chain of nodes from
/// a `Source` down to the node the program holds.
pub enum Node {
    Source(CsvSource),
    Where {
        parent: Rc<Node>,
        test: RowFunction,
    },
    Select {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
    },
}

pub struct SelectColumn {
    pub name: Option<String>,
    pub expr: SelectExpr,
}

pub enum SelectExpr {
    Name(String),
    /// A 0-based input position.
    Position(usize),
    Compute(RowFunction),
}

/// What a running program shares between its streams.
pub struct Session {
    /// The environment the program runs in, which is where a `where` expression finds
    /// the program's own global names.
    pub env: Table,
    /// Whether a source has a header row when the program does not say.
    pub header: bool,
    /// Set once the program derives any stream, to tell a program that forgot to write
    /// its result from one that never built one.
    pub derived: Cell<bool>,
    outputs: RefCell<Vec<(Rc<Node>, Output)>>,
}

impl Session {
    pub fn new(env: Table, header: bool) -> Self {
        Session {
            env,
            header,
            derived: Cell::new(false),
            outputs: RefCell::new(Vec::new()),
        }
    }

    pub fn write(&self, node: Rc<Node>, output: Output) {
        self.outputs.borrow_mut().push((node, output));
    }

    pub fn has_outputs(&self) -> bool {
        !self.outputs.borrow().is_empty()
    }

    /// Runs every output registered with `write()`. Each source is read once, however
    /// many outputs it feeds.
    pub fn execute(&self) -> Result<()> {
        let mut consumers: HashMap<*const Node, Vec<Consumer>> = HashMap::new();
        let mut sources: Vec<Rc<Node>> = Vec::new();
        for (node, output) in self.outputs.borrow().iter() {
            consumers
                .entry(Rc::as_ptr(node))
                .or_default()
                .push(Consumer::Sink(output.clone()));
            let mut node = node.clone();
            loop {
                let parent = match &*node {
                    Node::Source(_) => {
                        if !sources.iter().any(|source| Rc::ptr_eq(source, &node)) {
                            sources.push(node.clone());
                        }
                        break;
                    }
                    Node::Where { parent, .. } | Node::Select { parent, .. } => parent.clone(),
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

/// Something that receives the rows of a node.
enum Consumer {
    Node(Rc<Node>),
    Sink(Output),
}

/// Builds the stage that receives the rows of `node`, which fans out if `node` has
/// more than one consumer.
fn stage_after(node: &Rc<Node>, consumers: &mut HashMap<*const Node, Vec<Consumer>>) -> Result<Box<dyn Stage>> {
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    for consumer in consumers.remove(&Rc::as_ptr(node)).unwrap_or_default() {
        stages.push(match consumer {
            Consumer::Sink(output) => Box::new(CsvSink::new(&output)?),
            Consumer::Node(child) => {
                let next = stage_after(&child, consumers)?;
                match &*child {
                    Node::Source(_) => unreachable!("a source is never the consumer of another node"),
                    Node::Where { test, .. } => {
                        let test = test.clone();
                        Box::new(Filter::new(Box::new(move |row| test.test(row)), next))
                    }
                    Node::Select { columns, .. } => Box::new(Select::new(columns.iter().map(column).collect(), next)),
                }
            }
        });
    }
    Ok(match stages.len() {
        1 => stages.remove(0),
        _ => Box::new(Fanout::new(stages)),
    })
}

fn column(column: &SelectColumn) -> Column {
    let expr = match &column.expr {
        SelectExpr::Name(name) => Expr::Name(name.clone()),
        SelectExpr::Position(position) => Expr::Position(*position),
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

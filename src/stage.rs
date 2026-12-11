use anyhow::{bail, Result};

use crate::record::{Layout, Record, Row};
use crate::value::Value;

/// A step in a pipeline. Rows are pushed into it, and it pushes its results into the
/// stages after it.
///
/// The caller must call `start()` once, then `push()` for each row, then `finish()` once.
pub trait Stage {
    /// Receives the layout of the rows that will be pushed. Column references are
    /// checked here, so that a bad one fails before any row is processed.
    fn start(&mut self, layout: &Layout) -> Result<()>;

    fn push(&mut self, record: &dyn Record) -> Result<()>;

    fn finish(&mut self) -> Result<()>;
}

pub type Test = Box<dyn FnMut(Row<'_>) -> Result<bool>>;
pub type Compute = Box<dyn FnMut(Row<'_>) -> Result<Value<'static>>>;

/// Passes on the rows for which `test` returns true.
pub struct Filter {
    test: Test,
    layout: Layout,
    next: Box<dyn Stage>,
}

impl Filter {
    pub fn new(test: Test, next: Box<dyn Stage>) -> Self {
        Filter {
            test,
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Filter {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if (self.test)(Row {
            layout: &self.layout,
            record,
        })? {
            self.next.push(record)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// Where an output column of a `Select` gets its value.
pub enum Expr {
    Name(String),
    /// A 0-based input position.
    Position(usize),
    Compute(Compute),
}

pub struct Column {
    /// The output name. When `None`, the column keeps the name it has in the input.
    pub name: Option<String>,
    pub expr: Expr,
}

/// Builds each output row from the listed columns of the input row.
pub struct Select {
    columns: Vec<Column>,
    sources: Vec<Source>,
    layout: Layout,
    next: Box<dyn Stage>,
}

/// An `Expr` with its name resolved against the input layout.
enum Source {
    Position(usize),
    Compute(Compute),
}

impl Select {
    pub fn new(columns: Vec<Column>, next: Box<dyn Stage>) -> Self {
        Select {
            columns,
            sources: Vec::new(),
            layout: Layout::unknown(),
            next,
        }
    }
}

impl Stage for Select {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in std::mem::take(&mut self.columns) {
            let source = match column.expr {
                Expr::Name(name) => match layout.position(&name) {
                    Some(position) => Source::Position(position),
                    None => bail!("select: no column named \"{name}\"; {}", describe(layout)),
                },
                Expr::Position(position) => {
                    // Without a header the width is not known, and a row that is too
                    // short gives a null.
                    if layout.columns().is_some_and(|columns| position >= columns.len()) {
                        bail!("select: no column {}; {}", position + 1, describe(layout));
                    }
                    Source::Position(position)
                }
                Expr::Compute(compute) => Source::Compute(compute),
            };
            let inherited = match &source {
                Source::Position(position) => layout.name(*position).map(str::to_string),
                Source::Compute(_) => None,
            };
            names.push(column.name.or(inherited));
            self.sources.push(source);
        }
        self.layout = layout.clone();
        self.next.start(&Layout::new(names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut values = Vec::with_capacity(self.sources.len());
        for source in &mut self.sources {
            values.push(match source {
                Source::Position(position) => record.get(*position),
                Source::Compute(compute) => compute(row)?,
            });
        }
        self.next.push(&values)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

fn describe(layout: &Layout) -> String {
    match layout.columns() {
        None => "the input has no header".to_string(),
        Some(columns) => {
            let names: Vec<&str> = columns.iter().map(|name| name.as_deref().unwrap_or("?")).collect();
            format!("the input has {} columns: {}", names.len(), names.join(", "))
        }
    }
}

/// Pushes every row into each of `stages`, for a stream that is used more than once.
pub struct Fanout {
    stages: Vec<Box<dyn Stage>>,
}

impl Fanout {
    pub fn new(stages: Vec<Box<dyn Stage>>) -> Self {
        Fanout { stages }
    }
}

impl Stage for Fanout {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.start(layout))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.push(record))
    }

    fn finish(&mut self) -> Result<()> {
        self.stages.iter_mut().try_for_each(|stage| stage.finish())
    }
}

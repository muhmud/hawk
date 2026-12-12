use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{bail, Context, Result};

use crate::path::{self, Step};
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
    /// A column name, or a path into a column, e.g. `customer.country`.
    Name(String),
    /// A 0-based input position.
    Position(usize),
    /// The whole line of a row of a text source.
    Line,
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
    Line,
    Path(Path),
    Compute(Compute),
}

/// A value inside a record: the field at `head`, then `rest` followed into it.
struct Path {
    /// The text of the whole path, for a stream whose records name their own fields.
    /// A field with exactly this name wins, e.g. the key `"a.b"` over `b` inside `a`.
    whole: Option<String>,
    head: Head,
    rest: Vec<Step>,
}

enum Head {
    Position(usize),
    Field(String),
}

impl Path {
    fn read<'a>(&self, record: &'a dyn Record) -> Value<'a> {
        if let Some(value) = self.whole.as_ref().and_then(|whole| record.field(whole)) {
            return value;
        }
        let head = match &self.head {
            Head::Position(position) => record.get(*position),
            Head::Field(name) => record.field(name).unwrap_or(Value::Null),
        };
        path::walk(head, &self.rest)
    }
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

/// Resolves the column reference `name` against `layout`. Returns where its value comes
/// from and the name the output column takes from it, which for a path is its last key,
/// e.g. `country` for `customer.country`.
///
/// A name that matches a column exactly is that column, and is only read as a path
/// if there is no such column.
fn resolve(name: String, layout: &Layout) -> Result<(Source, Option<String>)> {
    if let Some(position) = layout.position(&name) {
        return Ok((Source::Position(position), Some(name)));
    }
    let mut steps = path::parse(&name).with_context(|| format!("select: bad column \"{name}\""))?;
    let last_key = steps.iter().rev().find_map(|step| match step {
        Step::Key(key) => Some(key.clone()),
        Step::Index(_) => None,
    });
    let head = match steps.remove(0) {
        Step::Key(key) if layout.names_in_records() => Head::Field(key),
        Step::Key(key) => match layout.position(&key) {
            Some(position) => Head::Position(position),
            None => bail!("select: no column named \"{key}\"; {}", describe(layout)),
        },
        Step::Index(index) if index >= 0 => Head::Position(index as usize),
        Step::Index(_) => bail!("select: \"{name}\" must start with a column"),
    };
    let whole = (layout.names_in_records() && !steps.is_empty()).then_some(name);
    Ok((
        Source::Path(Path {
            whole,
            head,
            rest: steps,
        }),
        last_key,
    ))
}

impl Stage for Select {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in std::mem::take(&mut self.columns) {
            let (source, inherited) = match column.expr {
                Expr::Name(name) => resolve(name, layout)?,
                Expr::Position(position) => {
                    // Without known columns the width is not known, and a row that is
                    // too short gives a null.
                    if layout.columns().is_some_and(|columns| position >= columns.len()) {
                        bail!("select: no column {}; {}", position + 1, describe(layout));
                    }
                    (Source::Position(position), layout.name(position).map(str::to_string))
                }
                Expr::Line => (Source::Line, None),
                Expr::Compute(compute) => (Source::Compute(compute), None),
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
                Source::Line => match record.line() {
                    Some(line) => Value::Text(Cow::Borrowed(line)),
                    None => bail!("select: 0 is the whole line, which only an unchanged row of a text source has"),
                },
                Source::Path(path) => path.read(record),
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

/// One rule of a `Match`.
pub struct Rule {
    /// The rows the rule takes. When `None`, it takes every row.
    pub test: Option<Test>,
    pub output: Output,
}

/// What a `Rule` does with a row it takes.
pub enum Output {
    /// Passes the row on unchanged.
    Same,
    /// Builds a row from these columns, as a `Select` does.
    Columns(Vec<Column>),
    Action(Action),
}

pub type Action = Box<dyn FnMut(Row<'_>) -> Result<Acted>>;

/// What an `Action` decided for one row.
pub enum Acted {
    Drop,
    /// Pass the row on unchanged.
    Same,
    /// Pass on this object or array in place of the row.
    Row(Value<'static>),
}

/// Gives each row to the first rule whose test it passes, and passes on what the rules
/// produce as one stream in input order. A row that no rule takes is dropped.
pub struct Match {
    /// Each rule's test, with the stage that produces its output and ends in a `Relay`.
    rules: Vec<(Option<Test>, Box<dyn Stage>)>,
    layout: Layout,
    merge: Rc<Merge>,
}

/// What the rules of a `Match` share: the stage after it, and what `Match::start()`
/// learns about their outputs.
struct Merge {
    next: RefCell<Box<dyn Stage>>,
    /// The output layout of each rule, in rule order.
    layouts: RefCell<Vec<Layout>>,
    /// How the rules' rows become rows of the stream after the `Match`.
    shape: RefCell<Shape>,
}

/// For each column of a `Shape::Union` output, its position in one rule's output.
type Positions = Vec<Option<usize>>;

enum Shape {
    /// Every rule has the same output layout, and rows are passed on as they are.
    Same,
    /// The rules name all their columns but differ. The output has every column of every
    /// rule, e.g. `id, qty` and `id, price` give `id, qty, price`. For each rule, in rule
    /// order, this holds the rule's position for each output column, if it has one.
    Union(Vec<Positions>),
    /// Any other case. The output is a stream whose records name their own fields.
    Mixed,
}

/// The last stage of a rule, which pushes the rule's rows into the stage after the
/// `Match`.
struct Relay {
    merge: Rc<Merge>,
    /// The rule's place in `Merge::layouts`.
    rule: usize,
    /// The names of the columns of the rule's output; see `names()`.
    names: Option<Vec<String>>,
}

impl Match {
    pub fn new(rules: Vec<Rule>, next: Box<dyn Stage>) -> Self {
        let merge = Rc::new(Merge {
            next: RefCell::new(next),
            layouts: RefCell::new(Vec::new()),
            shape: RefCell::new(Shape::Same),
        });
        let relay = || -> Box<dyn Stage> {
            Box::new(Relay {
                merge: merge.clone(),
                rule: 0,
                names: None,
            })
        };
        let rules = rules
            .into_iter()
            .map(|rule| {
                let stage: Box<dyn Stage> = match rule.output {
                    Output::Same => relay(),
                    Output::Columns(columns) => Box::new(Select::new(columns, relay())),
                    Output::Action(action) => Box::new(Act {
                        action,
                        layout: Layout::unknown(),
                        names: None,
                        next: relay(),
                    }),
                };
                (rule.test, stage)
            })
            .collect();
        Match {
            rules,
            layout: Layout::unknown(),
            merge,
        }
    }
}

impl Stage for Match {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        for (_, stage) in &mut self.rules {
            stage.start(layout)?;
        }
        let layouts = self.merge.layouts.borrow();
        let shapes = || layouts.iter().filter_map(names).collect();
        let (shape, layout) = match layouts.first() {
            Some(first) if layouts.iter().all(|layout| layout == first) => (Shape::Same, first.clone()),
            _ => match union(&layouts) {
                Some((names, positions)) => (Shape::Union(positions), Layout::named(names).with_shapes(shapes())),
                None => (Shape::Mixed, Layout::in_records().with_shapes(shapes())),
            },
        };
        *self.merge.shape.borrow_mut() = shape;
        self.merge.next.borrow_mut().start(&layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        for (test, stage) in &mut self.rules {
            let taken = match test {
                Some(test) => test(row)?,
                None => true,
            };
            if taken {
                return stage.push(record);
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.merge.next.borrow_mut().finish()
    }
}

/// The distinct column names of `layouts` in the order they first appear, with the
/// position of each in every layout. `None` if any layout has no columns or an unnamed
/// one.
fn union(layouts: &[Layout]) -> Option<(Vec<String>, Vec<Positions>)> {
    let mut names: Vec<String> = Vec::new();
    for layout in layouts {
        for name in layout.columns()? {
            let name = name.as_ref()?;
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    let positions = |layout: &Layout| names.iter().map(|name| layout.position(name)).collect();
    let positions = layouts.iter().map(positions).collect();
    Some((names, positions))
}

impl Stage for Relay {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = names(layout);
        let mut layouts = self.merge.layouts.borrow_mut();
        self.rule = layouts.len();
        layouts.push(layout.clone());
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let mut next = self.merge.next.borrow_mut();
        match (&*self.merge.shape.borrow(), &self.names) {
            (Shape::Union(positions), _) => {
                let field = |position: &Option<usize>| position.map_or(Value::Null, |position| record.get(position));
                next.push(&positions[self.rule].iter().map(field).collect::<Vec<_>>())
            }
            (Shape::Mixed, Some(names)) => next.push(&Named { names, record }),
            _ => next.push(record),
        }
    }

    /// The `Match` finishes the stage after it, once for all its rules.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// The name of each column of `layout`, if any of them is named. An unnamed column has
/// its 1-based position as its name.
fn names(layout: &Layout) -> Option<Vec<String>> {
    let name = |(position, name): (usize, &Option<String>)| name.clone().unwrap_or((position + 1).to_string());
    let columns = layout.columns().filter(|columns| columns.iter().any(Option::is_some))?;
    Some(columns.iter().enumerate().map(name).collect())
}

/// Runs the action of a `Rule` on each row, and passes on what it gives. Its output is a
/// stream whose records name their own fields.
struct Act {
    action: Action,
    layout: Layout,
    /// The names that a row passed on unchanged is given; see `names()`.
    names: Option<Vec<String>>,
    next: Box<dyn Stage>,
}

impl Stage for Act {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.names = names(layout);
        self.next.start(&Layout::in_records())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        match ((self.action)(row)?, &self.names) {
            (Acted::Drop, _) => Ok(()),
            (Acted::Same, Some(names)) => self.next.push(&Named { names, record }),
            (Acted::Same, None) => self.next.push(record),
            (Acted::Row(row), _) => self.next.push(&row),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// A positional record with the names of its fields attached.
struct Named<'a> {
    names: &'a [String],
    record: &'a dyn Record,
}

impl Record for Named<'_> {
    fn len(&self) -> usize {
        self.names.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.record.get(position)
    }

    fn named(&self) -> bool {
        true
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.names.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self.names.iter().position(|field| field == name)?;
        Some(self.record.get(position))
    }
}

/// Passes on rows that have exactly the columns `names`, in that order, and fails on any
/// other row. Rows without names of their own must have that many fields, and are given
/// the names.
pub struct Expect {
    names: Vec<String>,
    check: Check,
    /// The number of rows pushed so far, for error messages.
    rows: usize,
    next: Box<dyn Stage>,
}

/// How `Expect` handles a row, decided by the input layout.
enum Check {
    /// The layout has the expected names. Holds the input position of each.
    Reorder(Vec<usize>),
    /// The rows have no names: each must have as many fields as there are names.
    Width,
    /// Each record names its own fields and is checked against the names.
    Records,
}

impl Expect {
    pub fn new(names: Vec<String>, next: Box<dyn Stage>) -> Self {
        Expect {
            names,
            check: Check::Width,
            rows: 0,
            next,
        }
    }

    /// Fails unless `found` is the expected names in some order.
    fn compare(&self, found: &[&str]) -> Result<()> {
        let problem = match self.names.iter().find(|name| !found.contains(&name.as_str())) {
            Some(missing) => format!("no column \"{missing}\""),
            None => match found
                .iter()
                .find(|name| !self.names.iter().any(|expected| expected == *name))
            {
                Some(extra) => format!("unexpected column \"{extra}\""),
                None => return Ok(()),
            },
        };
        bail!("{problem} in a row with the columns {}", found.join(", "))
    }
}

impl Stage for Expect {
    /// Columns that are known here are checked now, so that a `match` rule or a `select`
    /// with the wrong columns fails before any row is read.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for shape in layout.shapes() {
            let shape: Vec<&str> = shape.iter().map(String::as_str).collect();
            self.compare(&shape).context("expect")?;
        }
        self.check = match (names(layout), layout.columns()) {
            (Some(found), _) => {
                let found: Vec<&str> = found.iter().map(String::as_str).collect();
                self.compare(&found).context("expect")?;
                let position = |name: &String| found.iter().position(|column| column == name);
                Check::Reorder(self.names.iter().filter_map(position).collect())
            }
            (None, Some(columns)) if columns.len() != self.names.len() => {
                bail!(
                    "expect: the input has {} columns, expected {}",
                    columns.len(),
                    self.names.len()
                )
            }
            (None, None) if layout.names_in_records() => Check::Records,
            (None, _) => Check::Width,
        };
        self.next.start(&Layout::named(&self.names))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.rows += 1;
        let row = || format!("expect: row {}", self.rows);
        match &self.check {
            Check::Reorder(positions) => {
                let values: Vec<Value> = positions.iter().map(|position| record.get(*position)).collect();
                self.next.push(&values)
            }
            Check::Records if record.named() => {
                let values: Option<Vec<Value>> = self.names.iter().map(|name| record.field(name)).collect();
                match values.filter(|values| values.len() == record.len()) {
                    Some(values) => self.next.push(&values),
                    None => {
                        let found: Vec<&str> = (0..record.len()).filter_map(|position| record.name(position)).collect();
                        self.compare(&found).with_context(row)?;
                        bail!("{}: a column appears twice", row())
                    }
                }
            }
            Check::Records | Check::Width if record.len() != self.names.len() => {
                bail!("{}: {} fields, expected {}", row(), record.len(), self.names.len())
            }
            Check::Records | Check::Width => self.next.push(record),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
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

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{bail, Result};
use mlua::{Function, Table};

use super::code::Code;
use super::row::{self, State, Template};
use crate::blocks::Blocks;
use crate::format::{self, Cursor, Format, Look, Source};
use crate::group::{Distinct, Group, GroupColumn, GroupExpr, Kind as GroupKind, Pivot, Sets};
use crate::io::{Input, Output};
use crate::joined::{self, Joined};
use crate::matching::Matcher;
use crate::pair::{Combine, Join, JoinKind, Pair, Port, SetOp};
use crate::record::{Layout, Record, Row};
use crate::sort::{Direction, Head, Keep, KeptRows, Sample, Skip, Sort, SortKey};
use crate::stage::{
    self, Act, Acted, Begin, Column, Drop, Dropped, Expect, Expr, Fanout, Filter, Finish, Mark, Match, Rule, Select,
    Spread, Stage, Stop, Test,
};
use crate::summarize::{Statistic, Summarize};
use crate::value::Value;
use crate::window::{Exclude, Function as WindowFunction, Over, Unit, Window, WindowColumn, WindowExpr};

/// What makes the rows of `Node::Generated`.
pub type Generator = Rc<dyn Fn(&mut dyn FnMut(Vec<Value<'static>>) -> anyhow::Result<bool>) -> anyhow::Result<()>>;

/// One step of a stream, as a program describes it. A stream is the chain of nodes from
/// a `Source` down to the node the program holds.
pub enum Node {
    Source(Source),
    /// The rows of a store's table, as the table is when the stream runs. `parent` is
    /// an empty JSON source, which `source()` gives for the stream's formats.
    Stored {
        parent: Rc<Node>,
        table: Arc<crate::store::Table>,
        /// How the read finds its rows; see `store::plan`.
        choice: crate::store::plan::Choice,
    },
    /// The rows of a store's column table, as the table is when the stream runs.
    /// `parent` is as `Stored` has it.
    Appended {
        parent: Rc<Node>,
        table: Arc<crate::store::columns::Appended>,
    },
    /// Rows that `rows` makes when the stream runs, with the fields `fields`, e.g. the
    /// changes in a store's log. `rows` gives each row to the function it is given,
    /// and stops once that gives false. `parent` is as `Stored` has it.
    Generated {
        parent: Rc<Node>,
        fields: Vec<String>,
        rows: Generator,
    },
    /// Joins the rows of `parent`, the left side, to those of `other`; see `pair::Join`.
    ///
    /// With `by_column` it runs as `joined::Joined`, if that takes its kind. The columns of
    /// both sides are then the same for every row, no two have one name, and there are no
    /// shared ones.
    Join {
        by_column: bool,
        parent: Rc<Node>,
        other: Rc<Node>,
        kind: JoinKind,
        left: Vec<SelectExpr>,
        right: Vec<SelectExpr>,
        shared: Vec<(String, String)>,
        function: &'static str,
        renames: Option<Vec<(String, Option<String>)>>,
        rest: Option<crate::pair::Rest>,
        test: Option<crate::pair::Test>,
    },
    /// Combines the rows of `parent`, the left side, and `other` as sets.
    Combine {
        parent: Rc<Node>,
        other: Rc<Node>,
        op: SetOp,
    },
    Where {
        parent: Rc<Node>,
        test: Code,
    },
    /// `between(start, stop)`: the rows from one that passes `start` to the next that
    /// passes `stop`, both included, and so on for each later row that passes `start`.
    Between {
        parent: Rc<Node>,
        start: Code,
        stop: Code,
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
    /// Converts rows to a schema; see `crate::schema::Conform`.
    Conform {
        parent: Rc<Node>,
        schema: Arc<crate::schema::Schema>,
    },
    /// Calls `function` with the column names before the first row, and keeps what it
    /// returns in `state`.
    Begin {
        parent: Rc<Node>,
        function: Function,
        state: Rc<State>,
    },
    /// `update { ... }`: the rows of the parent with the columns added; see
    /// `stage::Spread`.
    Extend {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
        /// Whether a row that has one of the columns already is an error.
        fresh: bool,
    },
    /// `format([template, columns...])`: each row as one value of text; see
    /// `stage::Format`.
    Format {
        parent: Rc<Node>,
        template: Option<Template>,
        columns: Vec<SelectExpr>,
    },
    /// `drop { ... }`: the 0-based positions and the names of the columns left out.
    Drop {
        parent: Rc<Node>,
        columns: Vec<SelectExpr>,
    },
    /// `map()`, or `update()` with a function; see `RowFunction::map()`.
    Map {
        parent: Rc<Node>,
        function: Code,
        /// Whether the function may drop a row, as `map()`'s may.
        dropping: bool,
    },
    /// Gives each row to `each`, and passes none on; see `Stream::each()`.
    Each {
        parent: Rc<Node>,
        each: Each,
    },
    /// `merge(other, options)`: the rows of the parent, changed by the rows of `other`
    /// with their keys, and then the rows of `other` with keys the parent lacks; see
    /// `merge::Merge`.
    Merge {
        parent: Rc<Node>,
        other: Rc<Node>,
        key: Vec<SelectExpr>,
        matched: super::merge::Policy,
        unmatched: super::merge::Policy,
    },
    /// `insert(function)`: the rows of the parent and those the function adds; see
    /// `RowFunction::insert()`.
    Insert {
        parent: Rc<Node>,
        function: Code,
    },
    /// See `RowFunction::end()`.
    Finish {
        parent: Rc<Node>,
        function: Code,
    },
    /// See `stage::Stop`.
    Stop {
        parent: Rc<Node>,
        test: Code,
    },
    /// A `select` with an aggregate among its columns; see `group::Group`.
    Group {
        parent: Rc<Node>,
        columns: Vec<SelectColumn>,
        sets: Sets,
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
    /// See `summarize::Summarize`.
    Summarize {
        parent: Rc<Node>,
        statistics: Vec<Statistic>,
    },
    /// The columns to order by, each with whether it is descending; see `sort::Sort`.
    Sort {
        parent: Rc<Node>,
        keys: Vec<(SelectExpr, Direction)>,
    },
    Head {
        parent: Rc<Node>,
        count: u64,
    },
    /// `live()`: the stream's output kept up to date as rows arrive; see `crate::live`.
    /// It is the last step of a stream.
    Live {
        parent: Rc<Node>,
        /// Whether a file is read from its end, for `live { from = "end" }`.
        from_end: bool,
    },
    Skip {
        parent: Rc<Node>,
        count: u64,
    },
    /// Holds the rows of `parent` the first time it is run, and gives the held rows
    /// every time after, without running `parent` again. NOTE: once `held` is filled,
    /// this node is a source: `parent()` gives `None` and `execute()` replays it.
    Snapshot {
        parent: Rc<Node>,
        held: Rc<RefCell<Option<Held>>>,
    },
    /// See `group::Pivot`.
    Pivot {
        parent: Rc<Node>,
        keys: Vec<SelectColumn>,
        on: Box<SelectExpr>,
        kind: GroupKind,
        of: Option<Box<SelectExpr>>,
        columns: Option<Vec<String>>,
    },
    /// Gives a row for each of `columns`, with the column's name in `name` and its value
    /// in `value`, in place of those columns.
    Unpivot {
        parent: Rc<Node>,
        columns: Vec<Unpivoted>,
        name: String,
        value: String,
    },
    /// Gives a row for each item of the array in `column`, with the item in its place.
    /// A row whose array is empty or missing is dropped unless `keep_empty`.
    Unnest {
        parent: Rc<Node>,
        column: String,
        keep_empty: bool,
    },
    /// Keeps a number of rows until the input ends; see `sort::Keep`.
    Keep {
        parent: Rc<Node>,
        rows: KeptRows,
        seed: Option<u64>,
    },
    /// Passes on each row with a probability; see `sort::Sample`.
    Sample {
        parent: Rc<Node>,
        fraction: f64,
        seed: Option<u64>,
    },
    /// Calls `function` with `value` and each row, and keeps what it returns in `value`.
    /// Its only output is one row, made from the last `value`.
    Reduce {
        parent: Rc<Node>,
        function: Code,
        value: Rc<State>,
    },
}

impl Node {
    /// The name of the step that makes the node, as an error names it.
    fn name(&self) -> &'static str {
        match self {
            Node::Source(_) => "source",
            Node::Stored { .. } => "rows",
            Node::Appended { .. } => "rows",
            Node::Generated { .. } => "rows",
            Node::Join { .. } => "join",
            Node::Combine { .. } => "union",
            Node::Where { .. } => "where",
            Node::Between { .. } => "between",
            Node::Select { .. } => "select",
            Node::Match { .. } => "match",
            Node::Expect { .. } => "expect",
            Node::Conform { .. } => "conform",
            Node::Begin { .. } => "begin",
            Node::Extend { .. } => "update",
            Node::Format { .. } => "format",
            Node::Drop { .. } => "drop",
            Node::Map { .. } => "map",
            Node::Each { .. } => "each",
            Node::Merge { .. } => "merge",
            Node::Insert { .. } => "insert",
            Node::Finish { .. } => "finish",
            Node::Stop { .. } => "stop",
            Node::Group { .. } => "select",
            Node::Window { .. } => "window",
            Node::Distinct { .. } => "distinct",
            Node::Summarize { .. } => "summarize",
            Node::Sort { .. } => "sort",
            Node::Head { .. } => "head",
            Node::Live { .. } => "live",
            Node::Skip { .. } => "skip",
            Node::Snapshot { .. } => "snapshot",
            Node::Pivot { .. } => "pivot",
            Node::Unpivot { .. } => "unpivot",
            Node::Unnest { .. } => "unnest",
            Node::Keep { .. } => "keep",
            Node::Sample { .. } => "sample",
            Node::Reduce { .. } => "reduce",
        }
    }

    /// The node whose rows this one receives, which every node but a source has.
    pub(super) fn parent(&self) -> Option<&Rc<Node>> {
        match self {
            Node::Source(_) | Node::Stored { .. } | Node::Appended { .. } | Node::Generated { .. } => None,
            Node::Snapshot { parent, held } => held.borrow().is_none().then_some(parent),
            Node::Where { parent, .. }
            | Node::Between { parent, .. }
            | Node::Join { parent, .. }
            | Node::Combine { parent, .. }
            | Node::Select { parent, .. }
            | Node::Match { parent, .. }
            | Node::Expect { parent, .. }
            | Node::Conform { parent, .. }
            | Node::Begin { parent, .. }
            | Node::Map { parent, .. }
            | Node::Insert { parent, .. }
            | Node::Each { parent, .. }
            | Node::Merge { parent, .. }
            | Node::Extend { parent, .. }
            | Node::Format { parent, .. }
            | Node::Drop { parent, .. }
            | Node::Finish { parent, .. }
            | Node::Stop { parent, .. }
            | Node::Group { parent, .. }
            | Node::Window { parent, .. }
            | Node::Distinct { parent, .. }
            | Node::Summarize { parent, .. }
            | Node::Sort { parent, .. }
            | Node::Head { parent, .. }
            | Node::Live { parent, .. }
            | Node::Skip { parent, .. }
            | Node::Pivot { parent, .. }
            | Node::Unpivot { parent, .. }
            | Node::Unnest { parent, .. }
            | Node::Keep { parent, .. }
            | Node::Sample { parent, .. }
            | Node::Reduce { parent, .. } => Some(parent),
        }
    }
}

impl Node {
    /// The node whose rows are the right side of this one, if it takes two streams.
    pub(super) fn other(&self) -> Option<&Rc<Node>> {
        match self {
            Node::Join { other, .. } | Node::Combine { other, .. } | Node::Merge { other, .. } => Some(other),
            _ => None,
        }
    }
}

/// The rows of a `Node::Snapshot`, and the layout they arrived with.
pub struct Held {
    layout: Layout,
    rows: Blocks,
}

impl Held {
    pub fn new(layout: Layout, rows: Blocks) -> Self {
        Held { layout, rows }
    }
}

/// Passes rows on, and puts a copy of them all in `held` when the input ends.
struct Snapshot {
    held: Rc<RefCell<Option<Held>>>,
    taken: Held,
    next: Box<dyn Stage>,
}

impl Stage for Snapshot {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.taken.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.taken.rows.push(record)?;
        match self.next.done() {
            true => Ok(()),
            false => self.next.push(record),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.taken.rows.finish()?;
        let taken = Held {
            layout: self.taken.layout.clone(),
            rows: std::mem::take(&mut self.taken.rows),
        };
        *self.held.borrow_mut() = Some(taken);
        self.next.finish()
    }

    /// Never, as the rows held are given to every later use of the snapshot, so they
    /// must be all of them, e.g. when the first use is `head(2)`.
    fn done(&self) -> bool {
        false
    }

    fn holds(&self) -> bool {
        true
    }

    /// Passes the rows of `blocks` on, on this thread, and then holds the blocks.
    fn hold(&mut self, blocks: Blocks) -> Result<()> {
        if !self.next.done() {
            blocks.replay_on(&mut *self.next, &self.taken.layout, 1)?;
        }
        self.taken.rows.append(blocks)
    }
}

/// One rule of a `match`: a condition and what to do with the rows it takes. Without a
/// condition the rule takes every row.
#[derive(Clone)]
pub struct MatchRule {
    pub test: Option<Code>,
    pub output: MatchOutput,
}

#[derive(Clone)]
pub enum MatchOutput {
    /// Passes the row on unchanged.
    Same,
    Columns(Vec<SelectColumn>),
    /// A function of the row that returns the row to pass on; see `RowFunction::act()`.
    Action(Code),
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
    Filtered(Code, Option<Box<SelectExpr>>),
    /// An aggregate of a column, e.g. `sum("qty")`, or another function of several
    /// rows, e.g. `lag("qty")`. The column is left out where the function reads none.
    /// With a frame it is windowed, and without one it is an aggregate of a group.
    Aggregate(WindowFunction, Option<Box<SelectExpr>>, Option<Box<Frame>>),
    Compute(Code),
    /// The input columns a pattern chooses; see `matching.rs`.
    Matching(Rc<Matcher>),
}

/// The rows a windowed column works over; see `window::Over`.
#[derive(Clone)]
pub struct Frame {
    pub by: Vec<SelectExpr>,
    /// The columns to order by, each with whether it is descending.
    pub order: Vec<(SelectExpr, Direction)>,
    pub unit: Unit,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub exclude: Exclude,
    pub ignore_nulls: bool,
    pub default: Value<'static>,
}

/// What `Node::Each` gives each row to.
pub type Each = Rc<RefCell<dyn FnMut(crate::record::Row<'_>) -> Result<()>>>;

/// What a running program shares between its streams.
pub struct Session {
    /// The environment the program runs in, which is where a `where` expression finds
    /// the program's own global names.
    env: Option<Table>,
    /// Whether a source has a header row when the program does not say. When `None`,
    /// the source's format decides.
    pub header: Option<bool>,
    /// Set once the program derives any stream, to tell a program that forgot to write
    /// its result from one that never built one.
    pub derived: Cell<bool>,
    /// Set once the program runs a stream itself, as `stream:each()` does, which uses
    /// what it derived.
    pub ran: Cell<bool>,
    /// Where the source being read has got to, which the program reads through `at`.
    pub cursor: Rc<Cursor>,
    /// The format of standard output when the program does not say.
    output: Cell<Option<Format>>,
    outputs: RefCell<Vec<Written>>,
    /// Set for the session of a query sent to a model, whose streams cannot `write()`,
    /// `snapshot()` or take `threads()`; see `model`.
    pub confined: bool,
    /// The file that `-u` writes back into, which takes what would go to standard output.
    back: RefCell<Option<WriteBack>>,
}

/// The file a run with `-u` rewrites, and the format it is written in when its name does
/// not say. `written` counts the streams sent to it.
pub struct WriteBack {
    pub path: PathBuf,
    pub format: Option<Format>,
    pub written: Cell<usize>,
}

/// A stream registered with `write()`.
struct Written {
    node: Rc<Node>,
    output: Output,
    /// The format `write()` was given, if any.
    format: Option<Format>,
    /// What `write()` was given besides the format; see `Look`.
    look: Look,
    /// The parts of the path, when it differs by row. `output` is then not used.
    parts: Option<Vec<PathPart>>,
}

/// A part of the path of an output that differs by row; see `format::Part`.
pub enum PathPart {
    Text(String),
    Value(SelectExpr),
}

impl Session {
    pub fn new(env: Table, header: Option<bool>, output: Option<Format>) -> Self {
        Session {
            env: Some(env),
            header,
            output: Cell::new(output),
            derived: Cell::new(false),
            ran: Cell::new(false),
            cursor: Rc::new(Cursor::default()),
            outputs: RefCell::new(Vec::new()),
            confined: false,
            back: RefCell::new(None),
        }
    }

    /// The session of a query sent to a model, whose names are those of `env`.
    pub fn confined(env: Table, header: Option<bool>) -> Self {
        Session {
            confined: true,
            ..Session::new(env, header, None)
        }
    }

    /// The session of a program in Rust, which has no Lua.
    pub fn rust(header: Option<bool>) -> Self {
        Session {
            env: None,
            header,
            output: Cell::new(None),
            derived: Cell::new(false),
            ran: Cell::new(false),
            cursor: Rc::new(Cursor::default()),
            outputs: RefCell::new(Vec::new()),
            confined: false,
            back: RefCell::new(None),
        }
    }

    /// The environment of the program's Lua.
    ///
    /// NOTE: only the Lua layer calls this. A session of a program in Rust has none.
    pub fn env(&self) -> &Table {
        self.env
            .as_ref()
            .expect("a session of a program in Lua has its environment")
    }

    /// Sends what the program writes to standard output into the file `path` instead,
    /// which it replaces once the run succeeds. `format` is used when the name of `path`
    /// does not say one.
    pub fn write_back(&self, path: PathBuf, format: Option<Format>) {
        *self.back.borrow_mut() = Some(WriteBack {
            path,
            format,
            written: Cell::new(0),
        });
    }

    /// How many streams went to the file `write_back()` named.
    pub fn written_back(&self) -> usize {
        self.back.borrow().as_ref().map_or(0, |back| back.written.get())
    }

    pub fn write(&self, node: Rc<Node>, output: Output, format: Option<Format>, look: Look) {
        let (output, format) = match (output, &*self.back.borrow()) {
            (Output::Stdout, Some(back)) => {
                back.written.set(back.written.get() + 1);
                let target = back.path.canonicalize().unwrap_or_else(|_| back.path.clone());
                (Output::replacing(target), format.or(back.format))
            }
            (output, _) => (output, format),
        };
        self.outputs.borrow_mut().push(Written {
            node,
            output,
            format,
            look,
            parts: None,
        });
    }

    /// Registers `node` as written to the file each row names with `parts`.
    pub fn write_split(&self, node: Rc<Node>, parts: Vec<PathPart>, format: Option<Format>, look: Look) {
        self.outputs.borrow_mut().push(Written {
            node,
            output: Output::Stdout,
            format,
            look,
            parts: Some(parts),
        });
    }

    /// The format an output is written in, and whether nothing chose it. It is the one
    /// `write()` was given, or the one the file's extension stands for, or for standard
    /// output the one given on the command line. Failing those, it is a table if the
    /// output is a terminal, and otherwise the format of the source the stream reads,
    /// or CSV if that is a database. A source written as it was read, as by the
    /// program `.`, keeps its format on a terminal too.
    fn format(&self, node: &Rc<Node>, output: &Output, format: Option<Format>) -> (Format, bool) {
        let implied = || match output {
            Output::Stdout => self.output.get(),
            output => output.path().and_then(Format::of_path),
        };
        if let Some(format) = format.or_else(implied) {
            return (format, false);
        }
        let fallback = match (output, source(node).format()) {
            _ if matches!(**node, Node::Format { .. }) => Format::Text,
            (Output::Stdout, _)
                if (format::on_terminal() || crate::io::showing()) && !matches!(**node, Node::Source(_)) =>
            {
                Format::Table
            }
            (_, format) => format.unchosen(),
        };
        (fallback, true)
    }

    /// The format `show_as()` chose, if any.
    pub fn shown_as(&self) -> Option<Format> {
        self.output.get()
    }

    /// Makes `format` the format of standard output when the program does not say.
    pub fn show_as(&self, format: Format) {
        self.output.set(Some(format));
    }

    /// Drops the outputs registered with `write()`, so that `execute()` can run again
    /// for those registered after.
    pub fn forget(&self) {
        self.outputs.borrow_mut().clear();
    }

    pub fn has_outputs(&self) -> bool {
        !self.outputs.borrow().is_empty()
    }

    /// Runs every output registered with `write()`. Each source is read once, however
    /// many outputs it feeds.
    ///
    /// An output file that is also an input is replaced only once the run succeeds; see
    /// `Output::beside()`.
    pub fn execute(&self) -> Result<()> {
        let inputs: Vec<PathBuf> = self
            .outputs
            .borrow()
            .iter()
            .flat_map(|written| read_by(&written.node))
            .collect();
        let outputs: Vec<Output> = self
            .outputs
            .borrow()
            .iter()
            .map(|written| written.output.beside(&inputs))
            .collect();
        let result = crate::store::shared::reading(|| self.run(&outputs));
        for output in &outputs {
            output.replace(result.is_ok())?;
        }
        result
    }

    /// Runs every output registered with `write()`, each to the entry of `outputs` at
    /// its position, with the input of a live stream followed; see `live()`.
    fn run(&self, outputs: &[Output]) -> Result<()> {
        let Some(from_end) = self.live()? else {
            return self.run_outputs(outputs);
        };
        let ran = crate::live::follow(from_end, || self.run_outputs(outputs));
        LIVE.with(|live| *live.borrow_mut() = Live::default());
        ran
    }

    /// Checks the live stream among the outputs, if there is one, and notes the nodes
    /// before it for `stage_after()`. Gives whether it reads a file from its end, if
    /// there is one.
    fn live(&self) -> Result<Option<bool>> {
        let outputs = self.outputs.borrow();
        let mut found = None;
        for written in outputs.iter() {
            let mut pending = vec![written.node.clone()];
            while let Some(node) = pending.pop() {
                if matches!(*node, Node::Live { .. }) {
                    match Rc::ptr_eq(&node, &written.node) {
                        true if found.is_some() => bail!("live: a program has one live stream"),
                        true => found = Some(node.clone()),
                        false => bail!("live: live() is the last step of a stream"),
                    }
                }
                pending.extend(node.parent().cloned());
                pending.extend(node.other().cloned());
            }
        }
        let Some(live) = found else {
            return Ok(None);
        };
        let mut upstream = std::collections::HashSet::new();
        let mut node = live.parent().cloned();
        while let Some(at) = node {
            let refused = |name: &str| format!("live: {name}() does not run in a live stream yet");
            match &*at {
                Node::Source(source) => crate::live::readable(source)?,
                Node::Stored { .. } | Node::Appended { .. } | Node::Generated { .. } | Node::Snapshot { .. } => {
                    bail!("live: a live stream reads a file, standard input or a socket")
                }
                Node::Group { sets, .. } if !matches!(sets, Sets::All) => bail!(refused("rollup")),
                Node::Extend { columns, .. }
                    if columns
                        .iter()
                        .any(|column| matches!(column.expr, SelectExpr::Aggregate(..))) =>
                {
                    bail!(refused("window"))
                }
                Node::Where { .. }
                | Node::Select { .. }
                | Node::Match { .. }
                | Node::Expect { .. }
                | Node::Conform { .. }
                | Node::Begin { .. }
                | Node::Map { .. }
                | Node::Extend { .. }
                | Node::Format { .. }
                | Node::Drop { .. }
                | Node::Group { .. }
                | Node::Sort { .. }
                | Node::Head { .. } => {}
                other => bail!(refused(other.name())),
            }
            upstream.insert(Rc::as_ptr(&at));
            node = at.parent().cloned();
        }
        LIVE.with(|state| {
            *state.borrow_mut() = Live {
                node: Some(Rc::as_ptr(&live)),
                upstream,
                shared: None,
            }
        });
        let Node::Live { from_end, .. } = &*live else {
            unreachable!("the node found is a live one")
        };
        Ok(Some(*from_end))
    }

    /// Runs every output registered with `write()`, each to the entry of `outputs` at
    /// its position.
    fn run_outputs(&self, outputs: &[Output]) -> Result<()> {
        let mut consumers: HashMap<*const Node, Vec<Consumer>> = HashMap::new();
        let mut sources: Vec<Rc<Node>> = Vec::new();
        for (
            Written {
                node,
                format: chosen,
                look,
                parts,
                ..
            },
            output,
        ) in self.outputs.borrow().iter().zip(outputs)
        {
            let (format, fallback) = self.format(node, output, *chosen);
            let read = source(node);
            // Text, CSV and TSV are written with the separator they were read with, unless
            // one is chosen. CSV and TSV take one only from their own format.
            let read_with = || match (format, read.format()) {
                (Format::Csv, Format::Csv) | (Format::Tsv, Format::Tsv) => read.separator.clone(),
                (Format::Csv | Format::Tsv, _) => None,
                _ => crate::text::written_separator(read),
            };
            let yaml = read.format() == Format::Yaml;
            let look = Look {
                edits: match (&read.inputs[..], &read.rows) {
                    ([Input::File(path)], None)
                        if matches!(
                            read.format(),
                            Format::Yaml | Format::Toml | Format::Env | Format::Properties
                        ) =>
                    {
                        Some(path.clone())
                    }
                    _ => None,
                },
                documents: yaml.then(|| read.documents.clone()),
                lone_as_text: fallback,
                separator: look
                    .separator
                    .clone()
                    .or_else(format::chosen_separator)
                    .or_else(read_with),
                ..look.clone()
            };
            let header = source(node).header == Some(true);
            consumers.entry(Rc::as_ptr(node)).or_default().push(match parts {
                None => Consumer::Sink(output.clone(), format, header, Box::new(look)),
                Some(parts) => {
                    let part = |part: &PathPart| match part {
                        PathPart::Text(text) => format::Part::Text(text.clone()),
                        PathPart::Value(value) => format::Part::Value(expr(value)),
                    };
                    let unsplit = source(node).format().unchosen();
                    Consumer::Split(Box::new(format::Split::new(
                        parts.iter().map(part).collect(),
                        *chosen,
                        unsplit,
                        header,
                        Look {
                            lone_as_text: false,
                            ..look
                        },
                    )))
                }
            });
            let mut pending = vec![node.clone()];
            while let Some(node) = pending.pop() {
                if node.parent().is_none() && !sources.iter().any(|source| Rc::ptr_eq(source, &node)) {
                    sources.push(node.clone());
                }
                let sides = [
                    (node.parent(), Consumer::Node(node.clone())),
                    (node.other(), Consumer::Right(node.clone())),
                ];
                for (parent, consumer) in sides {
                    let Some(parent) = parent else {
                        continue;
                    };
                    let siblings = consumers.entry(Rc::as_ptr(parent)).or_default();
                    if !siblings.iter().any(|known| known.same(&consumer)) {
                        siblings.push(consumer);
                        pending.push(parent.clone());
                    }
                }
            }
        }
        let by_column = |consumer: &Consumer| match consumer {
            Consumer::Node(node) => matches!(**node, Node::Join { by_column: true, .. }),
            _ => false,
        };
        let joins = consumers.values().flatten().any(by_column);
        let mut pairs = HashMap::new();
        let mut reads: Vec<Read> = Vec::new();
        if !joins {
            reads.extend(sources.into_iter().map(|source| (source, None)));
        } else {
            // The side of a join that ends first drops rows of the other as they come, so
            // what gives the most rows is read last. Of two that give as many, the one that is
            // joined first is read first, which is the last found.
            let mut sized = Vec::new();
            for source in sources.into_iter().rev() {
                let stage = stage_after(&source, &self.cursor, &mut consumers, &mut pairs)?;
                let rows = match &*source {
                    Node::Appended { table, .. } => table.version().len(),
                    Node::Stored { table, choice, .. } => table.estimate(&stage.tests(), choice)?,
                    _ => 0,
                };
                sized.push((rows, source, stage));
            }
            sized.sort_by_key(|(rows, ..)| *rows);
            reads.extend(sized.into_iter().map(|(_, source, stage)| (source, Some(stage))));
        }
        for (source, stage) in reads {
            let mut stage = match stage {
                Some(stage) => stage,
                None => stage_after(&source, &self.cursor, &mut consumers, &mut pairs)?,
            };
            match &*source {
                // When the program calls `exit()` while rows are being read, the
                // streams are finished with the rows read so far. No other source is
                // read. Once the streams are finishing, it ends the run where it is.
                Node::Source(source) => {
                    let mut root = Root {
                        stage: &mut *stage,
                        finishing: false,
                    };
                    match source.run(&self.cursor, &mut root) {
                        Err(_) if crate::io::exit_status().is_some() => {
                            return if root.finishing { Ok(()) } else { root.finish() };
                        }
                        ran => ran?,
                    }
                }
                Node::Snapshot { held, .. } => {
                    let held = held.borrow();
                    let held = held.as_ref().expect("a snapshot without rows has a parent");
                    stage.start(&held.layout)?;
                    held.rows.replay(&mut *stage, &held.layout)?;
                    stage.finish()?;
                }
                Node::Stored { table, choice, .. } => {
                    stage.start(&Layout::named(table.fields()))?;
                    let cursor = &self.cursor;
                    let wanted = stage.wanted();
                    let plans = match &wanted {
                        Some(wanted) => table.plans(&stage.tests(), wanted)?,
                        None => None,
                    };
                    match (wanted, plans) {
                        (Some(wanted), Some(plans)) => {
                            let width = wanted.places.len();
                            for (key, plan) in wanted.keys.chunks(width).zip(&plans) {
                                if stage.done() {
                                    break;
                                }
                                read_stored(table, plan, &mut *stage, cursor, Some((&wanted.places, key)))?;
                            }
                        }
                        _ => {
                            let plan = table.plan(&stage.tests(), choice)?;
                            read_stored(table, &plan, &mut *stage, cursor, None)?;
                        }
                    }
                    stage.finish()?;
                }
                Node::Appended { table, .. } => {
                    stage.start(&Layout::named(table.fields()))?;
                    crate::store::shared::reads_columns(table)?;
                    table.read(&table.version(), &mut *stage)?;
                    stage.finish()?;
                }
                Node::Generated { fields, rows, .. } => {
                    stage.start(&Layout::named(fields.iter().cloned()))?;
                    let cursor = &self.cursor;
                    rows(&mut |row| {
                        cursor.advance();
                        stage.push(&row)?;
                        Ok(!stage.done())
                    })?;
                    stage.finish()?;
                }
                _ => unreachable!("only a source, a table or a filled snapshot has no parent"),
            }
        }
        Ok(())
    }
}

/// The first stage after a source, which notes whether `finish()` has been called.
struct Root<'a> {
    stage: &'a mut dyn Stage,
    finishing: bool,
}

impl Stage for Root<'_> {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.stage.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.stage.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.finishing = true;
        self.stage.finish()
    }

    fn done(&self) -> bool {
        self.stage.done()
    }

    fn skips(&self, summary: &dyn crate::stage::Summary) -> bool {
        self.stage.skips(summary)
    }

    fn partial(&self) -> Option<crate::partial::Partial> {
        self.stage.partial()
    }

    fn tests(&self) -> Vec<crate::native::Expr> {
        self.stage.tests()
    }

    fn push_passed(&mut self, record: &dyn Record, passed: usize) -> Result<()> {
        self.stage.push_passed(record, passed)
    }

    fn compiled(&self) -> Option<crate::stage::Compiled> {
        self.stage.compiled()
    }

    fn write(&mut self, written: crate::stage::Written) -> Result<()> {
        self.stage.write(written)
    }

    fn merge(&mut self, tally: &crate::partial::Tally) -> Result<bool> {
        self.stage.merge(tally)
    }

    fn batch(&mut self, batch: &dyn crate::stage::Batch) -> Result<bool> {
        self.stage.batch(batch)
    }

    fn batches(&self) -> bool {
        self.stage.batches()
    }

    fn batch_passed(&mut self, batch: &dyn crate::stage::Batch, passed: usize) -> Result<bool> {
        self.stage.batch_passed(batch, passed)
    }

    fn holds(&self) -> bool {
        self.stage.holds()
    }

    fn hold(&mut self, blocks: Blocks) -> Result<()> {
        self.stage.hold(blocks)
    }
}

/// The names of the columns of the stream ending at `node`, as far as they are known
/// without reading it: those a snapshot holds, or those its source's first row or
/// schema gives. A step after the source is taken to keep the source's columns, so for
/// a `select` they are a guess.
pub fn columns(node: &Rc<Node>) -> Option<Vec<String>> {
    match &**node {
        Node::Snapshot { parent, held } => held
            .borrow()
            .as_ref()
            .and_then(|held| {
                held.layout
                    .columns()
                    .map(|columns| columns.iter().flatten().cloned().collect())
            })
            .or_else(|| columns(parent)),
        Node::Source(source) => source.peek_columns(),
        Node::Stored { table, .. } => Some(table.fields()),
        Node::Appended { table, .. } => Some(table.fields()),
        Node::Generated { fields, .. } => Some(fields.clone()),
        _ => node.parent().and_then(columns),
    }
}

/// The source that the stream ending at `node` reads.
fn source(node: &Rc<Node>) -> &Source {
    match (&**node, node.parent()) {
        (Node::Source(source), _) => source,
        (
            Node::Snapshot { parent, .. }
            | Node::Stored { parent, .. }
            | Node::Appended { parent, .. }
            | Node::Generated { parent, .. },
            _,
        ) => self::source(parent),
        (_, Some(parent)) => self::source(parent),
        (_, None) => unreachable!("only a source has no parent"),
    }
}

/// The files read by the stream ending at `node`, on both sides of any node that takes
/// two streams.
fn read_by(node: &Rc<Node>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if let Node::Source(source) = &**node {
            files.extend(source.inputs.iter().filter_map(|input| match input {
                Input::File(path) => Some(path.clone()),
                _ => None,
            }));
        }
        pending.extend(node.parent());
        pending.extend(node.other());
    }
    files
}

/// Gives `stage` the rows of `table` that `plan` finds, or of those the ones that have the
/// values of `key` in the columns at its positions.
fn read_stored(
    table: &std::sync::Arc<crate::store::Table>,
    plan: &crate::store::plan::Plan,
    stage: &mut dyn Stage,
    cursor: &Cursor,
    key: Option<(&[usize], &[i64])>,
) -> Result<()> {
    crate::store::shared::reads(table, plan.only())?;
    let has = |record: &dyn Record| {
        let equal = |(place, value): (&usize, &i64)| record.get(*place) == crate::value::Value::Int(*value);
        key.is_none_or(|(places, values)| places.iter().zip(values).all(equal))
    };
    let (lower, upper) = match plan {
        crate::store::plan::Plan::Index(lookup) => {
            return table.lookup(lookup, |record| {
                cursor.advance();
                if has(record) {
                    stage.push(record)?;
                }
                Ok(!stage.done())
            });
        }
        crate::store::plan::Plan::Range(range) => range.bounds(),
        crate::store::plan::Plan::Scan(..) => (&[][..], None),
    };
    table.pages_within(plan.only(), lower, upper, |columns| {
        let batch = Page {
            columns,
            cursor,
            current: Cell::new(-1),
        };
        if key.is_none() && stage.batch(&batch)? {
            cursor.skip(columns.rows() as i64 - 1 - batch.current.get());
            return Ok(!stage.done());
        }
        for row in 0..columns.rows() {
            cursor.advance();
            if has(&columns.row(row)) {
                stage.push(&columns.row(row))?;
            }
            if stage.done() {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// A source, with the stage it gives its rows to if that is made by now.
type Read = (Rc<Node>, Option<Box<dyn Stage>>);

/// Something that receives the rows of a node.
enum Consumer {
    Node(Rc<Node>),
    /// A node that takes two streams, as the consumer of its right side.
    Right(Rc<Node>),
    /// An output, its format, whether its source was said to have a header row, and
    /// how a table is drawn.
    Sink(Output, Format, bool, Box<Look>),
    /// An output to the file each row names.
    Split(Box<format::Split>),
}

impl Consumer {
    fn same(&self, other: &Consumer) -> bool {
        match (self, other) {
            (Consumer::Node(a), Consumer::Node(b)) | (Consumer::Right(a), Consumer::Right(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// What takes both sides of a node that takes two streams.
#[derive(Clone)]
enum Both {
    Pair(Rc<RefCell<Pair>>),
    Joined(Rc<RefCell<Joined>>),
}

impl Both {
    /// The stage that takes a side, 0 for the left and 1 for the right.
    fn port(&self, side: usize) -> Box<dyn Stage> {
        match (self, side) {
            (Both::Pair(pair), 0) => Box::new(Port::left(pair)),
            (Both::Pair(pair), _) => Box::new(Port::right(pair)),
            (Both::Joined(joined), side) => Box::new(joined::Port::new(joined, side)),
        }
    }
}

/// The `Both` of each node that takes two streams, which both of its ports share.
type Pairs = HashMap<*const Node, Both>;

/// The `Both` of `node`, built with the stages after it the first time it is asked for.
fn pair_of(
    node: &Rc<Node>,
    cursor: &Rc<Cursor>,
    consumers: &mut HashMap<*const Node, Vec<Consumer>>,
    pairs: &mut Pairs,
) -> Result<Both> {
    if let Some(pair) = pairs.get(&Rc::as_ptr(node)) {
        return Ok(pair.clone());
    }
    let next = stage_after(node, cursor, consumers, pairs)?;
    let combine: Box<dyn Combine> = match &**node {
        Node::Join {
            by_column: true,
            kind,
            left,
            right,
            rest,
            ..
        } if Joined::takes(*kind) => {
            let on = [left, right].map(|side| side.iter().map(expr).collect());
            let joined = Both::Joined(Rc::new(RefCell::new(Joined::new(*kind, on, rest.clone(), next))));
            pairs.insert(Rc::as_ptr(node), joined.clone());
            return Ok(joined);
        }
        Node::Join {
            kind,
            left,
            right,
            shared,
            function,
            renames,
            rest,
            test,
            ..
        } => Box::new(Join {
            kind: *kind,
            left: left.iter().map(expr).collect(),
            right: right.iter().map(expr).collect(),
            shared: shared.clone(),
            function,
            renames: renames.clone(),
            rest: rest.clone(),
            test: test.clone(),
        }),
        Node::Combine { op, .. } => Box::new(*op),
        Node::Merge {
            key,
            matched,
            unmatched,
            ..
        } => Box::new(super::merge::Merge::new(
            [key.iter().map(expr).collect(), key.iter().map(expr).collect()],
            matched.clone(),
            unmatched.clone(),
        )),
        _ => unreachable!("only a node that takes two streams has a pair"),
    };
    let pair = Both::Pair(Pair::new(combine, next));
    pairs.insert(Rc::as_ptr(node), pair.clone());
    Ok(pair)
}

/// The live stream of the outputs being run, if there is one; see `Session::live()`.
#[derive(Default)]
struct Live {
    node: Option<*const Node>,
    /// The nodes before it, which run as `crate::live` has them.
    upstream: std::collections::HashSet<*const Node>,
    /// What its stages share, once its sink is made.
    shared: Option<crate::live::Shared>,
}

thread_local! {
    static LIVE: RefCell<Live> = RefCell::default();
}

/// What the stages of the live stream share, which its sink made.
fn live_shared() -> crate::live::Shared {
    LIVE.with(|live| live.borrow().shared.clone())
        .expect("the sink of a live stream is made before the stages before it")
}

/// The stage of `child`, a node of the live stream, before `next`, if it runs otherwise
/// in a live stream than it does elsewhere.
fn live_stage(child: &Rc<Node>, next: Box<dyn Stage>) -> std::result::Result<Box<dyn Stage>, Box<dyn Stage>> {
    if !LIVE.with(|live| live.borrow().upstream.contains(&Rc::as_ptr(child))) {
        return Err(next);
    }
    Ok(match &**child {
        Node::Group { columns, .. } => Box::new(crate::live::Group::new(
            columns.iter().map(group_column).collect(),
            live_shared(),
            next,
        )),
        Node::Sort { keys, .. } => Box::new(crate::live::Ordered::new(
            keys.iter().map(sort_key).collect(),
            live_shared(),
            next,
        )),
        Node::Head { count, .. } => Box::new(crate::live::Limit::new(*count, live_shared(), next)),
        _ => return Err(next),
    })
}

/// Builds the stage that receives the rows of `node`, which fans out if `node` has
/// more than one consumer.
fn stage_after(
    node: &Rc<Node>,
    cursor: &Rc<Cursor>,
    consumers: &mut HashMap<*const Node, Vec<Consumer>>,
    pairs: &mut Pairs,
) -> Result<Box<dyn Stage>> {
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    for consumer in consumers.remove(&Rc::as_ptr(node)).unwrap_or_default() {
        stages.push(match consumer {
            Consumer::Sink(output, format, header, look) => format.sink(&output, header, *look)?,
            Consumer::Split(split) => split,
            Consumer::Right(child) => pair_of(&child, cursor, consumers, pairs)?.port(1),
            Consumer::Node(child) if child.other().is_some() => pair_of(&child, cursor, consumers, pairs)?.port(0),
            Consumer::Node(child) => {
                // A sort that only a `head` reads keeps no more rows than it passes on.
                let limit = match (&*child, consumers.get(&Rc::as_ptr(&child)).map(Vec::as_slice)) {
                    (Node::Sort { .. }, Some([Consumer::Node(only)])) => match &**only {
                        Node::Head { count, .. } => Some(*count),
                        _ => None,
                    },
                    _ => None,
                };
                if LIVE.with(|live| live.borrow().node == Some(Rc::as_ptr(&child))) {
                    let board = matches!(
                        consumers.get(&Rc::as_ptr(&child)).map(Vec::as_slice),
                        Some([Consumer::Sink(Output::Stdout, Format::Table, ..)])
                    ) && format::on_terminal();
                    let changes = match board {
                        true => {
                            consumers.remove(&Rc::as_ptr(&child));
                            None
                        }
                        false => Some(stage_after(&child, cursor, consumers, pairs)?),
                    };
                    let shared = crate::live::Shared::new(board, changes);
                    LIVE.with(|live| live.borrow_mut().shared = Some(shared.clone()));
                    stages.push(Box::new(crate::live::Sink::new(shared)));
                    continue;
                }
                let next = stage_after(&child, cursor, consumers, pairs)?;
                let next = match live_stage(&child, next) {
                    Ok(stage) => {
                        stages.push(stage);
                        continue;
                    }
                    Err(next) => next,
                };
                match &*child {
                    Node::Source(_)
                    | Node::Stored { .. }
                    | Node::Appended { .. }
                    | Node::Generated { .. }
                    | Node::Join { .. }
                    | Node::Combine { .. }
                    | Node::Merge { .. } => {
                        unreachable!("a source or a node that takes two streams is handled before this")
                    }
                    Node::Snapshot { held, .. } => Box::new(Snapshot {
                        held: held.clone(),
                        taken: Held {
                            layout: Layout::unknown(),
                            rows: Blocks::default(),
                        },
                        next,
                    }),
                    Node::Where { test, .. } => {
                        let test = test.clone();
                        let native = test.native();
                        Box::new(Filter::new(Box::new(move |row| test.test(row)), native, next))
                    }
                    Node::Between { start, stop, .. } => {
                        let (start, stop) = (start.clone(), stop.clone());
                        let mut inside = false;
                        let test = move |row: Row<'_>| {
                            if !inside && !start.test(row)? {
                                return Ok(false);
                            }
                            inside = !stop.test(row)?;
                            Ok(true)
                        };
                        Box::new(Filter::new(Box::new(test), None, next))
                    }
                    Node::Select { columns, .. } => Box::new(Select::new(columns.iter().map(column).collect(), next)),
                    Node::Match { rules, all, .. } => {
                        Box::new(Match::new(rules.iter().map(rule).collect(), *all, next))
                    }
                    Node::Expect { names, .. } => Box::new(Expect::new(names.clone(), next)),
                    Node::Conform { schema, .. } => Box::new(crate::schema::Conform::new(schema.clone(), next)),
                    Node::Begin { function, state, .. } => {
                        let (function, state) = (function.clone(), state.clone());
                        let begin = move |layout: &Layout| {
                            *state.borrow_mut() = function.call(layout.columns().map(column_names))?;
                            Ok(())
                        };
                        Box::new(Begin::new(Box::new(begin), next))
                    }
                    Node::Extend { columns, fresh, .. } => {
                        let original = Rc::new(RefCell::new(Layout::unknown()));
                        let spread = Box::new(Spread::new(original.clone(), *fresh, next));
                        let windowed = columns
                            .iter()
                            .any(|column| matches!(column.expr, SelectExpr::Aggregate(..)));
                        let extended: Box<dyn Stage> = match windowed {
                            true => {
                                let row = WindowColumn {
                                    name: None,
                                    expr: WindowExpr::Plain(Expr::Fields),
                                };
                                let columns = std::iter::once(row).chain(columns.iter().map(window_column));
                                Box::new(Window::new(columns.collect(), spread))
                            }
                            false => {
                                let row = Column {
                                    name: None,
                                    expr: Expr::Fields,
                                };
                                let columns = std::iter::once(row).chain(columns.iter().map(column));
                                Box::new(Select::new(columns.collect(), spread))
                            }
                        };
                        Box::new(Mark::new(original, extended))
                    }
                    Node::Format { template, columns, .. } => {
                        let render = template.clone().map(|template| -> stage::Render {
                            Box::new(move |values: &[Value<'_>]| template.fill(values))
                        });
                        Box::new(stage::Format::new(columns.iter().map(expr).collect(), render, next))
                    }
                    Node::Drop { columns, .. } => {
                        let dropped = |column: &SelectExpr| match column {
                            SelectExpr::Name(name) => Dropped::Name(name.clone()),
                            SelectExpr::Position(position) => Dropped::Position(*position),
                            SelectExpr::Matching(matcher) => Dropped::Matching(matcher.clone()),
                            _ => unreachable!("drop takes only names, positions and patterns"),
                        };
                        Box::new(Drop::new(columns.iter().map(dropped).collect(), next))
                    }
                    Node::Map { function, dropping, .. } => {
                        let (function, dropping) = (function.clone(), *dropping);
                        Box::new(Act::new(
                            Box::new(move |row, emitted| function.map(row, emitted, dropping)),
                            next,
                        ))
                    }
                    Node::Each { each, .. } => {
                        let each = each.clone();
                        Box::new(Act::new(
                            Box::new(move |row, _| {
                                (each.borrow_mut())(row)?;
                                Ok(Acted::Drop)
                            }),
                            next,
                        ))
                    }
                    Node::Insert { function, .. } => {
                        let function = function.clone();
                        Box::new(Act::new(
                            Box::new(move |row, emitted| function.insert(row, emitted)),
                            next,
                        ))
                    }
                    Node::Finish { function, .. } => {
                        let function = function.clone();
                        Box::new(Finish::new(Box::new(move |emitted| function.end(emitted)), next))
                    }
                    Node::Group { columns, sets, .. } => Box::new(Group::new(
                        columns.iter().map(group_column).collect(),
                        sets.clone(),
                        next,
                    )),
                    Node::Window { columns, .. } => {
                        Box::new(Window::new(columns.iter().map(window_column).collect(), next))
                    }
                    Node::Distinct { columns, .. } => Box::new(Distinct::new(columns.iter().map(expr).collect(), next)),
                    Node::Summarize { statistics, .. } => Box::new(Summarize::new(statistics.clone(), next)),
                    Node::Sort { keys, .. } => Box::new(Sort::new(keys.iter().map(sort_key).collect(), limit, next)),
                    Node::Head { count, .. } => Box::new(Head::new(*count, next)),
                    Node::Live { .. } => unreachable!("the sink of a live stream is made above"),
                    Node::Skip { count, .. } => Box::new(Skip::new(*count, next)),
                    Node::Pivot {
                        keys,
                        on,
                        kind,
                        of,
                        columns,
                        ..
                    } => Box::new(Pivot::new(
                        keys.iter().map(group_column).collect(),
                        expr(on),
                        kind.clone(),
                        of.as_deref().map(expr),
                        columns.clone(),
                        next,
                    )),
                    Node::Unpivot {
                        columns, name, value, ..
                    } => {
                        let (columns, name, value) = (columns.clone(), name.clone(), value.clone());
                        let action =
                            move |row: Row<'_>, emitted: &mut Vec<_>| unpivot(&columns, &name, &value, row, emitted);
                        Box::new(Act::new(Box::new(action), next))
                    }
                    Node::Unnest { column, keep_empty, .. } => {
                        let (column, keep_empty) = (column.clone(), *keep_empty);
                        let action =
                            move |row: Row<'_>, emitted: &mut Vec<_>| unnest(&column, keep_empty, row, emitted);
                        Box::new(Act::new(Box::new(action), next))
                    }
                    Node::Keep { rows, seed, .. } => Box::new(Keep::new(*rows, *seed, next)),
                    Node::Sample { fraction, seed, .. } => Box::new(Sample::new(*fraction, *seed, next)),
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
            GroupExpr::Aggregate(kind.clone(), of.as_deref().map(expr))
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
            function: function.clone(),
            of: of.as_deref().map(expr),
            by: frame.by.iter().map(expr).collect(),
            order: frame.order.iter().map(sort_key).collect(),
            unit: frame.unit,
            start: frame.start,
            end: frame.end,
            exclude: frame.exclude,
            ignore_nulls: frame.ignore_nulls,
            default: frame.default.clone(),
        }),
        plain => WindowExpr::Plain(expr(plain)),
    };
    WindowColumn {
        name: column.name.clone(),
        expr,
    }
}

fn sort_key((key, direction): &(SelectExpr, Direction)) -> SortKey {
    SortKey {
        expr: expr(key),
        direction: *direction,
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
            match function.native() {
                Some(native) => Expr::Native(native, Box::new(move |row| function.compute(row))),
                None => Expr::Compute(Box::new(move |row| function.compute(row))),
            }
        }
        SelectExpr::Matching(matcher) => Expr::Matching(matcher.clone()),
        SelectExpr::Aggregate(..) => unreachable!("an aggregate is only allowed as a column of a select"),
    }
}

/// The fields of a row that has names, for the stage called `user`.
fn named_fields(user: &str, row: Row<'_>) -> Result<Vec<(String, Value<'static>)>> {
    match row.fields() {
        Value::Object(fields) => Ok(fields.into_owned()),
        _ => bail!("{user}: the rows have no column names"),
    }
}

/// A column for `unpivot` to turn into rows: a name, or the columns a pattern chooses.
#[derive(Clone)]
pub enum Unpivoted {
    Name(String),
    Matching(Rc<Matcher>),
}

fn unpivot(
    columns: &[Unpivoted],
    name: &str,
    value: &str,
    row: Row<'_>,
    emitted: &mut Vec<Value<'static>>,
) -> Result<Acted> {
    let fields = named_fields("unpivot", row)?;
    // The names of the columns of this row, in the order given, and for a pattern in
    // the order of the row. A column is taken once.
    let mut columns_of_row: Vec<String> = Vec::new();
    for column in columns {
        match column {
            Unpivoted::Name(column) => columns_of_row.push(column.clone()),
            Unpivoted::Matching(matcher) => {
                for (field, _) in &fields {
                    if !columns_of_row.contains(field)
                        && !columns
                            .iter()
                            .any(|other| matches!(other, Unpivoted::Name(other) if other == field))
                        && matcher.renamed(field)?.is_some()
                    {
                        columns_of_row.push(field.clone());
                    }
                }
            }
        }
    }
    let columns = &columns_of_row;
    let kept: Vec<_> = fields
        .iter()
        .filter(|(field, _)| !columns.contains(field))
        .cloned()
        .collect();
    for column in columns {
        let Some((_, found)) = fields.iter().find(|(field, _)| field == column) else {
            bail!("unpivot: a row has no column \"{column}\"");
        };
        let mut fields = kept.clone();
        fields.push((name.to_string(), Value::Str(column.clone().into())));
        fields.push((value.to_string(), found.clone()));
        emitted.push(Value::Object(fields.into()));
    }
    Ok(Acted::Drop)
}

/// `unnest`: a row for each item of the array at `column`, which is a field or a path
/// of keys into one, e.g. `order.items`. A field called exactly `column` wins. A row
/// with no array there is dropped, or with `keep_empty` passed on with a null there.
/// A value that is not an array is one item.
fn unnest(column: &str, keep_empty: bool, row: Row<'_>, emitted: &mut Vec<Value<'static>>) -> Result<Acted> {
    let fields = Value::Object(named_fields("unnest", row)?.into());
    let whole = [column];
    let keys: Vec<&str> = column.split('.').collect();
    let path: &[&str] = match &fields {
        Value::Object(fields) if fields.iter().any(|(name, _)| name == column) => &whole,
        _ => &keys,
    };
    let items = match found(&fields, path) {
        Some(Value::Array(items)) => items.to_vec(),
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return Ok(Acted::Same),
    };
    if items.is_empty() && keep_empty {
        return Ok(Acted::Row(placed(&fields, path, Value::Null)));
    }
    emitted.extend(items.into_iter().map(|item| placed(&fields, path, item)));
    Ok(Acted::Drop)
}

/// The value at the end of `path`, a list of keys followed from `value`.
fn found<'a>(value: &'a Value<'static>, path: &[&str]) -> Option<&'a Value<'static>> {
    path.iter().try_fold(value, |value, key| match value {
        Value::Object(fields) => fields.iter().find(|(name, _)| name == key).map(|field| &field.1),
        _ => None,
    })
}

/// A copy of `value` with `item` at the end of `path`. Keys that are missing on the way
/// are added, and a value on the way that is not an object is replaced by one.
fn placed(value: &Value<'static>, path: &[&str], item: Value<'static>) -> Value<'static> {
    let Some((key, rest)) = path.split_first() else {
        return item;
    };
    let mut fields = match value {
        Value::Object(fields) => fields.to_vec(),
        _ => Vec::new(),
    };
    match fields.iter().position(|(name, _)| name == key) {
        Some(place) => fields[place].1 = placed(&fields[place].1, rest, item),
        None => fields.push((key.to_string(), placed(&Value::Null, rest, item))),
    }
    Value::Object(fields.into())
}

/// A page of a stored table as a batch, which moves the cursor to each row it pushes
/// or visits, as `parquet::Whole` does.
struct Page<'c> {
    columns: &'c crate::store::Columns<'c>,
    cursor: &'c crate::format::Cursor,
    /// The row the cursor is at, or -1 before the first.
    current: Cell<i64>,
}

impl crate::stage::Batch for Page<'_> {
    fn rows(&self) -> usize {
        self.columns.rows()
    }

    fn column(&self, position: usize) -> Result<crate::stage::Slice<'_>> {
        Ok(self.columns.column(position))
    }

    fn value(&self, position: usize, row: usize) -> crate::value::Value<'_> {
        self.columns.value(position, row)
    }

    fn nulls(&self, position: usize) -> Option<crate::bits::Bits> {
        self.columns.nulls(position)
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        self.cursor.skip(row as i64 - self.current.replace(row as i64));
        stage.push(&self.columns.row(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn crate::record::Record) -> Result<()>) -> Result<()> {
        self.cursor.skip(row as i64 - self.current.replace(row as i64));
        f(&self.columns.row(row))
    }
}

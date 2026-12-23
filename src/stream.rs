//! Streams for a program in Rust: the steps that hawk's Lua streams take, run by the
//! same plan, with closures of Rust or native expressions in place of Lua functions.
//!
//!   let total = Stream::read("orders.csv")
//!       .filter_where("qty > 1")?
//!       .select([col("customer"), sum("qty").named("total")])
//!       .sort([desc("total")])
//!       .collect()?;
//!
//! stream    the steps from a source to the rows a program takes; nothing is read
//!           until `for_each()`, `collect()` or `write()` runs it
//! row       what a closure is given: the fields of one row, by name through
//!           `Row::named()`, and by place through `Row::at()`
//! column    one column of a `select`: a column of the input, a closure of the row,
//!           or an aggregate, which makes the select give a row for each group
//!
//! NOTE: a stream holds `Rc`s, so it stays on the thread that made it. The plan may
//! still read and filter on threads of its own.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, Result};

use crate::blocks::Blocks;
use crate::format::{Format, Look, Source};
use crate::group::{Kind, Sets};
use crate::io::{Input, Output};
use crate::record::Layout;
pub use crate::record::Row;
use crate::script::code::{Closure, Code};
use crate::script::plan::{Each, Held, Node, SelectColumn, SelectExpr, Session};
use crate::sort::Direction;
pub use crate::stage::Acted;
pub use crate::value::Value;
use crate::window::Function as WindowFunction;

#[derive(Clone)]
pub struct Stream {
    node: Rc<Node>,
    session: Rc<Session>,
}

/// A column of `select()`; see the glossary.
#[derive(Clone)]
pub struct Column(SelectColumn);

/// A column to sort by, with its direction.
#[derive(Clone)]
pub struct Key(SelectExpr, Direction);

/// The input column `name`.
pub fn col(name: &str) -> Column {
    Column(SelectColumn {
        name: None,
        expr: SelectExpr::Name(name.to_string()),
    })
}

/// A column called `name`, worked out from each row by `compute`.
pub fn computed(name: &str, compute: impl Fn(Row<'_>) -> Result<Value<'static>> + 'static) -> Column {
    Column(SelectColumn {
        name: Some(name.to_string()),
        expr: SelectExpr::Compute(Code::Rust(Rc::new(Closure::Compute(Box::new(compute))))),
    })
}

/// A column called `name`, worked out from each row by the native expression `text`,
/// e.g. `"qty * price"`.
pub fn expression(name: &str, text: &str) -> Result<Column> {
    Ok(Column(SelectColumn {
        name: Some(name.to_string()),
        expr: SelectExpr::Compute(Code::Native(native(text)?)),
    }))
}

fn aggregate(kind: Kind, of: Option<&str>) -> Column {
    Column(SelectColumn {
        name: None,
        expr: SelectExpr::Aggregate(
            WindowFunction::Aggregate(kind),
            of.map(|name| Box::new(SelectExpr::Name(name.to_string()))),
            None,
        ),
    })
}

/// The rows of each group.
pub fn count() -> Column {
    aggregate(Kind::Count, None)
}

pub fn sum(column: &str) -> Column {
    aggregate(Kind::Sum, Some(column))
}

pub fn avg(column: &str) -> Column {
    aggregate(Kind::Avg, Some(column))
}

pub fn min(column: &str) -> Column {
    aggregate(Kind::Min, Some(column))
}

pub fn max(column: &str) -> Column {
    aggregate(Kind::Max, Some(column))
}

impl Column {
    /// The column, called `name`.
    pub fn named(mut self, name: &str) -> Column {
        self.0.name = Some(name.to_string());
        self
    }
}

/// Sorts by `column`, smallest first.
pub fn asc(column: &str) -> Key {
    Key(SelectExpr::Name(column.to_string()), Direction::default())
}

/// Sorts by `column`, largest first.
pub fn desc(column: &str) -> Key {
    let direction = Direction {
        descending: true,
        ..Direction::default()
    };
    Key(SelectExpr::Name(column.to_string()), direction)
}

/// The native expression `text`; see `native.rs`.
fn native(text: &str) -> Result<crate::native::Expr> {
    let makers: Vec<_> = crate::native::Maker::all().collect();
    let names = crate::native::Names {
        makers: &makers,
        ..Default::default()
    };
    crate::native::parse_with(text, None, names).ok_or_else(|| anyhow!("hawk cannot work out {text:?} without Lua"))
}

impl Stream {
    fn new(node: Node) -> Stream {
        Stream {
            node: Rc::new(node),
            session: Rc::new(Session::rust(None)),
        }
    }

    /// A stream of `node`, whose steps belong to `session`, such as one that a Lua
    /// program made; see `crate::script::embed`.
    pub(crate) fn of(node: Rc<Node>, session: Rc<Session>) -> Stream {
        Stream { node, session }
    }

    fn then(&self, node: Node) -> Stream {
        Stream {
            node: Rc::new(node),
            session: self.session.clone(),
        }
    }

    /// The rows of the file at `path`, in the format its extension names.
    pub fn read(path: impl AsRef<Path>) -> Stream {
        Stream::new(Node::Source(Source {
            inputs: vec![Input::File(path.as_ref().to_path_buf())],
            ..Default::default()
        }))
    }

    /// The rows of the file at `path`, in `format`.
    pub fn read_as(path: impl AsRef<Path>, format: Format) -> Stream {
        Stream::new(Node::Source(Source {
            inputs: vec![Input::File(path.as_ref().to_path_buf())],
            format: Some(format),
            ..Default::default()
        }))
    }

    /// The rows of `bytes`, in `format`, under the name `name` in messages.
    pub fn read_bytes(name: &str, bytes: impl Into<Arc<[u8]>>, format: Format) -> Stream {
        Stream::new(Node::Source(Source {
            inputs: vec![Input::Bytes(name.to_string(), bytes.into())],
            format: Some(format),
            ..Default::default()
        }))
    }

    /// `rows`, each the values of the columns `names` in order.
    pub fn rows<R>(names: &[&str], rows: impl IntoIterator<Item = R>) -> Result<Stream>
    where
        R: AsRef<[Value<'static>]>,
    {
        let layout = Layout::named(names.iter().copied());
        let mut blocks = Blocks::default();
        for row in rows {
            blocks.push(&row.as_ref().to_vec())?;
        }
        blocks.finish()?;
        let empty = Rc::new(Node::Source(Source::default()));
        Ok(Stream::new(Node::Snapshot {
            parent: empty,
            held: Rc::new(RefCell::new(Some(Held::new(layout, blocks)))),
        }))
    }

    /// The rows of a store's table, as the table is when the stream runs.
    pub fn stored(table: Arc<crate::store::Table>) -> Stream {
        let parent = Source {
            format: Some(Format::Json),
            ..Default::default()
        };
        Stream::new(Node::Stored {
            parent: Rc::new(Node::Source(parent)),
            table,
            choice: crate::store::plan::Choice::Auto,
        })
    }

    /// The rows for which `test` gives true.
    pub fn filter(&self, test: impl Fn(Row<'_>) -> Result<bool> + 'static) -> Stream {
        self.then(Node::Where {
            parent: self.node.clone(),
            test: Code::Rust(Rc::new(Closure::Test(Box::new(test)))),
        })
    }

    /// The rows for which the native expression `text` is true, e.g. `"qty > 1"`.
    /// It is worked out a batch of rows at a time where the source reads batches.
    pub fn filter_where(&self, text: &str) -> Result<Stream> {
        Ok(self.then(Node::Where {
            parent: self.node.clone(),
            test: Code::Native(native(text)?),
        }))
    }

    /// Each row as `map` gives it: `Acted::Row` with an object or array in its
    /// place, `Acted::Same` for the row as it is, or `Acted::Drop`. Rows that `map`
    /// pushes to its second argument come before it.
    pub fn map(&self, map: impl Fn(Row<'_>, &mut Vec<Value<'static>>) -> Result<Acted> + 'static) -> Stream {
        self.then(Node::Map {
            parent: self.node.clone(),
            function: Code::Rust(Rc::new(Closure::Map(Box::new(map)))),
            dropping: true,
        })
    }

    /// The columns `columns` of each row, or of each group if any is an aggregate.
    pub fn select(&self, columns: impl IntoIterator<Item = Column>) -> Stream {
        let columns: Vec<_> = columns.into_iter().map(|column| column.0).collect();
        let parent = self.node.clone();
        let grouped = columns
            .iter()
            .any(|column| matches!(column.expr, SelectExpr::Aggregate(_, _, None)));
        self.then(match grouped {
            true => Node::Group {
                parent,
                columns,
                sets: Sets::All,
            },
            false => Node::Select { parent, columns },
        })
    }

    pub fn sort(&self, keys: impl IntoIterator<Item = Key>) -> Stream {
        self.then(Node::Sort {
            parent: self.node.clone(),
            keys: keys.into_iter().map(|Key(expr, direction)| (expr, direction)).collect(),
        })
    }

    pub fn head(&self, count: u64) -> Stream {
        self.then(Node::Head {
            parent: self.node.clone(),
            count,
        })
    }

    /// Runs the stream, giving each row to `each`.
    pub fn for_each(&self, each: impl FnMut(Row<'_>) -> Result<()> + 'static) -> Result<()> {
        let each: Each = Rc::new(RefCell::new(each));
        let node = Rc::new(Node::Each {
            parent: self.node.clone(),
            each,
        });
        let nowhere = crate::io::Shared(std::sync::Arc::new(std::sync::Mutex::new(std::io::sink())));
        let run = self.session.apart();
        run.write(node, Output::Writer(nowhere), Some(Format::Json), Look::default());
        run.execute()
    }

    /// Runs the stream, and gives each row as an object.
    pub fn collect(&self) -> Result<Vec<Value<'static>>> {
        let rows = Rc::new(RefCell::new(Vec::new()));
        let kept = rows.clone();
        self.for_each(move |row| {
            kept.borrow_mut().push(row.fields().owned());
            Ok(())
        })?;
        Ok(rows.take())
    }

    /// Runs the stream, writing its rows to `path` in the format its extension names.
    pub fn write(&self, path: impl AsRef<Path>) -> Result<()> {
        let run = self.session.apart();
        run.write(
            self.node.clone(),
            Output::File(path.as_ref().to_path_buf()),
            None,
            Look::default(),
        );
        run.execute()
    }

    /// Runs the stream, writing its rows to `writer` in `format`, as `look` says, e.g.
    /// as the body of an HTTP response.
    pub fn write_to(&self, writer: impl std::io::Write + Send + 'static, format: Format, look: Look) -> Result<()> {
        let run = self.session.apart();
        let writer = crate::io::Shared(Arc::new(std::sync::Mutex::new(writer)));
        run.write(self.node.clone(), Output::Writer(writer), Some(format), look);
        run.execute()
    }
}

//! Binds SQL to the tables of a store: from the syntax tree of `sqlparser` to a
//! `Statement`, whose plan `script::sql` runs.
//!
//! Glossary:
//!   field      a column of a result, with the name a client sees
//!   unit       a table, a subquery or an outer join of `from`, which is joined to the
//!              others in an order that `bind` chooses
//!   link       an equality between a subquery and the query around it, e.g.
//!              `i.order_id = o.id`. It becomes a column of the subquery, by which what
//!              it found is looked up
//!   rest       the other tests of an `exists` that read both, e.g. `i.id <> o.id`

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use sqlparser::ast::{self, Expr as Ast, SetExpr, TableFactor};

use super::expr::{null, Compare, Expr, Pattern};
use super::function::{self, Gives, Takes};
use super::value::{self, Interval};
use super::{
    fail, unsupported, SqlError, Type, AMBIGUOUS, GROUPING, MISMATCH, NO_COLUMN, NO_FUNCTION, NO_TABLE, SYNTAX,
    UNSUPPORTED,
};
use crate::group::Kind;
use crate::pair::{JoinKind, SetOp};
use crate::scalar::Op;
use crate::sort::Direction;
use crate::store::{self, columns::Appended};
use crate::value::Value;
use crate::window::{Function as Over, Unit, RANGE_SCALE};

/// A table that a name of SQL stands for.
#[derive(Clone)]
pub enum Relation {
    Table(Arc<store::Table>),
    Columns(Arc<Appended>),
    /// A table of the catalog.
    Rows(Vec<(String, Type)>, Rc<Vec<Vec<Value<'static>>>>),
}

/// Where the tables of a statement are found.
pub trait Tables {
    /// The table called `name`, of the schema given if there is one.
    fn find(&self, schema: Option<&str>, name: &str) -> Option<Relation>;
    /// The name of the store, which is the database to a client.
    fn database(&self) -> &str;
}

/// The steps of a query.
pub enum Plan {
    Table(Arc<store::Table>),
    Columns(Arc<Appended>),
    Rows(Rc<Vec<Vec<Value<'static>>>>, usize),
    Values(Vec<Vec<Expr>>),
    /// `generate_series()`: the first value, the last, and the step.
    Series(Vec<Expr>),
    Filter(Box<Plan>, Expr),
    Project(Box<Plan>, Vec<Expr>),
    Join {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        on: Vec<(Expr, Expr)>,
        /// What a pair has to pass besides, over the columns of the left side and then
        /// the right's.
        rest: Option<Expr>,
    },
    /// Gives the keys and then the aggregates.
    Group {
        input: Box<Plan>,
        keys: Vec<Expr>,
        aggregates: Vec<Aggregate>,
        /// The keys of each grouping set, if there is more than the one of all the keys.
        sets: Option<Vec<Vec<usize>>>,
    },
    /// Gives the columns of the input and then the windowed ones.
    Window(Box<Plan>, Vec<Windowed>),
    /// The first row with each value of the first so many columns.
    Distinct(Box<Plan>, usize),
    Sort(Box<Plan>, Vec<(Expr, Direction)>),
    /// The most rows and how many are passed over first.
    Limit(Box<Plan>, Option<Expr>, Option<Expr>),
    Combine(SetOp, Box<Plan>, Box<Plan>),
}

#[derive(Clone, Debug)]
pub struct Aggregate {
    pub kind: Kind,
    pub of: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct Windowed {
    pub function: Over,
    pub of: Option<Expr>,
    pub by: Vec<Expr>,
    pub order: Vec<(Expr, Direction)>,
    pub unit: Unit,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub default: Value<'static>,
}

impl Plan {
    pub fn width(&self) -> usize {
        match self {
            Plan::Table(table) => table.schema.fields.len(),
            Plan::Columns(table) => table.schema.fields.len(),
            Plan::Rows(_, width) => *width,
            Plan::Values(rows) => rows.first().map_or(0, Vec::len),
            Plan::Series(_) => 1,
            Plan::Filter(input, _) | Plan::Distinct(input, _) | Plan::Sort(input, _) | Plan::Limit(input, ..) => {
                input.width()
            }
            Plan::Project(_, columns) => columns.len(),
            Plan::Join { left, right, .. } => left.width() + right.width(),
            Plan::Group { keys, aggregates, .. } => keys.len() + aggregates.len(),
            Plan::Window(input, columns) => input.width() + columns.len(),
            Plan::Combine(_, left, _) => left.width(),
        }
    }
}

/// A column of a result.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub kind: Type,
}

/// A subquery of an expression; see `expr::Found` for what it becomes.
pub struct Sub {
    pub plan: Plan,
    pub kind: SubKind,
}

pub enum SubKind {
    /// The plan gives the value and then the keys. With `first` a key has its first row,
    /// as for `limit 1`. `empty` is the value where there is no row.
    Scalar { first: bool, empty: Expr },
    /// The plan gives the keys, of which there are `keys`, and then what `rest` reads.
    Exists { keys: usize, rest: Option<Expr> },
    /// The plan gives the value and then the keys.
    In,
}

/// What `on conflict` does.
pub enum Conflict {
    Fail,
    Skip,
    /// The positions to set, with the expressions over the stored row and then the row
    /// that was to be inserted, and the test that a stored row has to pass.
    Update(Vec<(usize, Expr)>, Option<Expr>),
}

pub enum Action {
    Query(Plan),
    Insert {
        into: Relation,
        /// The position of each column of `rows`.
        columns: Vec<usize>,
        rows: Plan,
        conflict: Conflict,
        returning: Option<Vec<Expr>>,
    },
    Update {
        table: Arc<store::Table>,
        test: Option<Expr>,
        set: Vec<(usize, Expr)>,
        returning: Option<Vec<Expr>>,
    },
    Delete {
        table: Arc<store::Table>,
        test: Option<Expr>,
        returning: Option<Vec<Expr>>,
    },
    Begin,
    Commit,
    Rollback,
    /// A statement that has no effect here, with the tag a client is told, e.g. `SET`.
    Nothing(&'static str),
    Empty,
}

/// A statement that is ready to run.
pub struct Statement {
    pub action: Action,
    /// The columns of its rows. It gives none if there are no fields, unless `rows`.
    pub fields: Vec<Field>,
    pub params: Vec<Type>,
    pub subs: Vec<Sub>,
    /// Whether it reads the catalog, whose rows are made as it is bound.
    pub fleeting: bool,
}

impl Statement {
    /// Whether the statement answers with rows, even if there are none.
    pub fn rows(&self) -> bool {
        match &self.action {
            Action::Query(_) => true,
            Action::Insert { returning, .. } | Action::Update { returning, .. } | Action::Delete { returning, .. } => {
                returning.is_some()
            }
            _ => false,
        }
    }

    pub fn writes(&self) -> bool {
        matches!(
            self.action,
            Action::Insert { .. } | Action::Update { .. } | Action::Delete { .. }
        )
    }
}

#[derive(Clone, Debug)]
struct Column {
    /// What the column is qualified with, e.g. `o` of `orders o`.
    table: Option<String>,
    name: String,
    kind: Type,
    /// Whether the values are of a kind that SQL has no type for, so that the column is
    /// read as text.
    foreign: bool,
    nullable: bool,
    /// The right side's column of a `using`, which only its qualified name means.
    hidden: bool,
    /// The number of its table, and whether the column is part of that table's key.
    of: usize,
    key: bool,
}

#[derive(Clone, Debug, Default)]
struct Scope {
    columns: Vec<Column>,
}

#[derive(Clone)]
struct Typed {
    expr: Expr,
    kind: Type,
}

/// A query that is bound: its fields, which are the first columns of its plan, and for a
/// subquery the links, each with the column it became.
struct Bound {
    plan: Plan,
    fields: Vec<Field>,
    links: Vec<Expr>,
    rest: Option<(Expr, Vec<Expr>)>,
    empty: Expr,
    /// Whether `limit 1` was left out, for the one that looks the rows up to apply.
    first: bool,
}

/// What a subquery is for, which decides what it may have in common with the query
/// around it.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Rows,
    Scalar,
    Exists,
    In,
}

/// What the names and the calls of an expression can mean.
struct Place<'s> {
    scope: &'s Scope,
    outer: Option<&'s Scope>,
    aggregates: Option<&'s RefCell<Vec<(Aggregate, Type)>>>,
    windows: Option<&'s RefCell<Vec<(Windowed, Type)>>>,
    named: &'s [ast::NamedWindowDefinition],
    /// Whether the query reads a table of the catalog that has no rows, so that an
    /// expression which is not supported does not matter. It is null.
    hollow: bool,
}

impl<'s> Place<'s> {
    fn of(scope: &'s Scope, outer: Option<&'s Scope>) -> Place<'s> {
        Place {
            scope,
            outer,
            aggregates: None,
            windows: None,
            named: &[],
            hollow: false,
        }
    }
}

type Ctes = Vec<(String, Rc<ast::Cte>, usize)>;

pub struct Binder<'t> {
    tables: &'t dyn Tables,
    params: RefCell<Vec<Type>>,
    subs: RefCell<Vec<Sub>>,
    /// The queries of `with` that can be seen, the nearest last. Each sees those before
    /// it, of which there are as many as its number says.
    ctes: RefCell<Ctes>,
    fleeting: Cell<bool>,
    /// The number of the next table, for `Column::of`.
    next: Cell<usize>,
}

/// Binds `statement`, whose first parameters have the types `given`.
pub fn bind(statement: &ast::Statement, given: &[Type], tables: &dyn Tables) -> Result<Statement> {
    let binder = Binder {
        tables,
        params: RefCell::new(given.to_vec()),
        subs: RefCell::default(),
        ctes: RefCell::default(),
        fleeting: Cell::new(false),
        next: Cell::new(0),
    };
    let (action, fields) = binder.statement(statement)?;
    // A parameter that nothing gave a type is text.
    let params = binder.params.into_inner().into_iter();
    Ok(Statement {
        action,
        fields,
        params: params
            .map(|kind| if kind == Type::Unknown { Type::Text } else { kind })
            .collect(),
        subs: binder.subs.into_inner(),
        fleeting: binder.fleeting.get(),
    })
}

/// The name that `ident` stands for, which is in lower case unless it is quoted.
fn folded(ident: &ast::Ident) -> String {
    match ident.quote_style {
        Some(_) => ident.value.clone(),
        None => ident.value.to_lowercase(),
    }
}

/// The schema, if it is given, and the name of a table or a function.
fn split(name: &ast::ObjectName) -> Result<(Option<String>, String)> {
    let mut parts = Vec::new();
    for part in &name.0 {
        match part {
            ast::ObjectNamePart::Identifier(ident) => parts.push(folded(ident)),
            ast::ObjectNamePart::Function(_) => return Err(unsupported(format!("the name {name}"))),
        }
    }
    let last = parts.pop().ok_or_else(|| fail(SYNTAX, "a name is empty"))?;
    Ok((parts.pop(), last))
}

/// Whether an unquoted name, which is folded to lower case, or a quoted one means the
/// field `field`. Fields of hawk may have capitals, and need no quotes.
fn means(written: &str, field: &str) -> bool {
    written == field || (field.to_lowercase() == written)
}

fn mismatch(a: Type, op: impl std::fmt::Display, b: Type) -> anyhow::Error {
    fail(
        NO_FUNCTION,
        format!("operator does not exist: {} {op} {}", a.name(), b.name()),
    )
}

impl Scope {
    /// The column that `name` means, qualified with `table` if that is given.
    fn find(&self, table: Option<&str>, name: &str) -> Result<Option<usize>> {
        let matching = |exact: bool| {
            let mut found = self.columns.iter().enumerate().filter(|(_, column)| {
                let same = if exact {
                    column.name == name
                } else {
                    means(name, &column.name)
                };
                let qualified = match table {
                    Some(table) => column.table.as_deref().is_some_and(|known| means(table, known)),
                    None => !column.hidden,
                };
                same && qualified
            });
            (found.next().map(|(at, _)| at), found.next().is_some())
        };
        for exact in [true, false] {
            match matching(exact) {
                (Some(_), true) => return Err(fail(AMBIGUOUS, format!("column reference \"{name}\" is ambiguous"))),
                (Some(at), false) => return Ok(Some(at)),
                (None, _) => {}
            }
        }
        Ok(None)
    }

    fn typed(&self, at: usize, outer: bool) -> Typed {
        let column = &self.columns[at];
        let expr = if outer { Expr::Outer(at) } else { Expr::Column(at) };
        match column.foreign {
            true => Typed {
                expr: Expr::Cast(Box::new(expr), Type::Text),
                kind: Type::Text,
            },
            false => Typed {
                expr,
                kind: column.kind,
            },
        }
    }
}

fn constant(value: Value<'static>, kind: Type) -> Typed {
    Typed {
        expr: Expr::Const(value),
        kind,
    }
}

fn boolean(expr: Expr) -> Typed {
    Typed { expr, kind: Type::Bool }
}

/// The type that two branches or two columns share, if one does.
fn shared(a: Type, b: Type) -> Option<Type> {
    let rank = |kind: Type| match kind {
        Type::Int => 0,
        Type::Numeric => 1,
        Type::Float => 2,
        _ => 3,
    };
    let moment = |kind: Type| match kind {
        Type::Date => 1,
        Type::Timestamp => 2,
        Type::Instant => 3,
        _ => 0,
    };
    match (a, b) {
        (a, b) if a == b => Some(a),
        (Type::Unknown, other) | (other, Type::Unknown) => Some(other),
        (Type::Label, Type::Text) | (Type::Text, Type::Label) => Some(Type::Text),
        (a, b) if a.number() && b.number() => Some(if rank(a) > rank(b) { a } else { b }),
        (a, b) if moment(a) > 0 && moment(b) > 0 => Some(if moment(a) > moment(b) { a } else { b }),
        _ => None,
    }
}

/// The text of an expression by which two are known to be the same.
fn same(expr: &Expr) -> String {
    format!("{expr:?}")
}

impl Binder<'_> {
    fn statement(&self, statement: &ast::Statement) -> Result<(Action, Vec<Field>)> {
        use ast::Statement as S;
        let nothing = |tag| Ok((Action::Nothing(tag), Vec::new()));
        match statement {
            S::Query(query) => {
                let bound = self.query(query, None, Use::Rows)?;
                Ok((Action::Query(bound.plan), bound.fields))
            }
            S::Insert(insert) => self.insert(insert),
            S::Update(update) => self.update(update),
            S::Delete(delete) => self.delete(delete),
            S::StartTransaction { .. } => Ok((Action::Begin, Vec::new())),
            S::Commit { .. } => Ok((Action::Commit, Vec::new())),
            S::Rollback { savepoint: None, .. } => Ok((Action::Rollback, Vec::new())),
            S::Set(_) => nothing("SET"),
            S::Discard { .. } => nothing("DISCARD ALL"),
            S::Deallocate { .. } => nothing("DEALLOCATE"),
            S::ShowVariable { variable } => self.show(variable),
            S::CreateTable { .. } | S::AlterTable { .. } | S::Drop { .. } | S::CreateIndex { .. } => Err(fail(
                UNSUPPORTED,
                "the program that serves the store declares its tables and indexes, in their schemas",
            )),
            S::Savepoint { .. } | S::ReleaseSavepoint { .. } | S::Rollback { .. } => Err(unsupported("a savepoint")),
            other => {
                let text = other.to_string();
                let word = text.split_whitespace().next().unwrap_or_default().to_string();
                Err(unsupported(word))
            }
        }
    }

    fn show(&self, variable: &[ast::Ident]) -> Result<(Action, Vec<Field>)> {
        let name = variable
            .iter()
            .map(|part| part.value.to_lowercase())
            .collect::<Vec<_>>()
            .join("_");
        let name = match name.as_str() {
            "transaction_isolation_level" => "transaction_isolation".to_string(),
            "time_zone" => "timezone".to_string(),
            _ => name,
        };
        let shown = super::server::setting(&name)
            .ok_or_else(|| fail("42704", format!("unrecognized configuration parameter \"{name}\"")))?;
        let plan = Plan::Rows(Rc::new(vec![vec![value::text(shown)]]), 1);
        let field = Field { name, kind: Type::Text };
        Ok((Action::Query(plan), vec![field]))
    }

    // Queries.

    fn query(&self, query: &ast::Query, outer: Option<&Scope>, used: Use) -> Result<Bound> {
        let seen = self.ctes.borrow().len();
        if let Some(with) = &query.with {
            if with.recursive {
                return Err(unsupported("with recursive"));
            }
            for cte in &with.cte_tables {
                let mut ctes = self.ctes.borrow_mut();
                let before = ctes.len();
                ctes.push((folded(&cte.alias.name), Rc::new(cte.clone()), before));
            }
        }
        let bound = self.query_within(query, outer, used);
        self.ctes.borrow_mut().truncate(seen);
        bound
    }

    fn query_within(&self, query: &ast::Query, outer: Option<&Scope>, used: Use) -> Result<Bound> {
        let order: &[ast::OrderByExpr] = match query.order_by.as_ref().map(|order| &order.kind) {
            None => &[],
            Some(ast::OrderByKind::Expressions(order)) => order,
            Some(ast::OrderByKind::All(_)) => return Err(unsupported("order by all")),
        };
        let (limit, offset) = match &query.limit_clause {
            None => (None, None),
            Some(ast::LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) => {
                if !limit_by.is_empty() {
                    return Err(unsupported("limit by"));
                }
                (limit.as_ref(), offset.as_ref().map(|offset| &offset.value))
            }
            Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => (Some(limit), Some(offset)),
        };
        let limit = match &query.fetch {
            Some(fetch) if fetch.with_ties || fetch.percent => return Err(unsupported("fetch with ties or percent")),
            Some(fetch) => fetch.quantity.as_ref(),
            None => limit,
        };
        let nowhere = Scope::default();
        let count = |ast: Option<&Ast>| -> Result<Option<Expr>> {
            let Some(ast) = ast else { return Ok(None) };
            let place = Place::of(&nowhere, None);
            let typed = self.expr(ast, &place)?;
            Ok(Some(self.coerced(typed, Type::Int)?.expr))
        };
        let (limit, offset) = (count(limit)?, count(offset)?);
        let mut bound = match &*query.body {
            SetExpr::Select(select) => self.select(select, order, outer, used)?,
            SetExpr::Query(inner) => {
                let mut bound = self.query(inner, outer, used)?;
                self.sorted(&mut bound, order)?;
                bound
            }
            SetExpr::Values(values) => {
                let mut bound = self.values(values)?;
                self.sorted(&mut bound, order)?;
                bound
            }
            SetExpr::SetOperation { .. } => {
                let mut bound = self.combined(&query.body, outer)?;
                self.sorted(&mut bound, order)?;
                bound
            }
            SetExpr::Table(table) => {
                let name = ast::ObjectName::from(
                    table
                        .schema_name
                        .iter()
                        .chain(&table.table_name)
                        .cloned()
                        .collect::<Vec<_>>(),
                );
                let (plan, scope) = self.relation(&name, None)?;
                let fields = named(&scope);
                let mut bound = Bound::plain(plan, fields);
                self.sorted(&mut bound, order)?;
                bound
            }
            SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
                let _ = statement;
                return Err(unsupported("a write within a query"));
            }
            SetExpr::Merge(_) => return Err(unsupported("merge")),
        };
        if limit.is_some() || offset.is_some() {
            let linked = !bound.links.is_empty() || bound.rest.is_some();
            let one = offset.is_none() && matches!(limit, Some(Expr::Const(Value::Int(1))));
            match (linked, used) {
                (true, Use::Exists) if offset.is_none() && !matches!(limit, Some(Expr::Const(Value::Int(0)))) => {}
                (true, Use::Scalar) if one => bound.first = true,
                (true, _) => return Err(unsupported("limit in a subquery that refers to the query around it")),
                (false, _) => {
                    // The columns that only the sort needed are cut off after the limit.
                    let width = bound.fields.len();
                    bound.plan = match bound.plan {
                        Plan::Project(input, columns) if trims(&columns, width) => {
                            Plan::Project(Box::new(Plan::Limit(input, limit, offset)), columns)
                        }
                        plan => Plan::Limit(Box::new(plan), limit, offset),
                    };
                }
            }
        }
        Ok(bound)
    }

    /// Sorts the rows of `bound` by `order`, whose names and numbers mean its fields.
    fn sorted(&self, bound: &mut Bound, order: &[ast::OrderByExpr]) -> Result<()> {
        if order.is_empty() {
            return Ok(());
        }
        let scope = Scope {
            columns: bound
                .fields
                .iter()
                .map(|field| Column::plain(&field.name, field.kind))
                .collect(),
        };
        let mut keys = Vec::new();
        for item in order {
            let expr = match self.position(&item.expr, bound.fields.len())? {
                Some(at) => Expr::Column(at),
                None => self.expr(&item.expr, &Place::of(&scope, None))?.expr,
            };
            keys.push((expr, direction(item)));
        }
        let plan = std::mem::replace(&mut bound.plan, Plan::Values(Vec::new()));
        bound.plan = Plan::Sort(Box::new(plan), keys);
        Ok(())
    }

    /// The column that a number in `order by` or `group by` means, counted from 0.
    fn position(&self, ast: &Ast, width: usize) -> Result<Option<usize>> {
        let Ast::Value(value) = ast else { return Ok(None) };
        let ast::Value::Number(number, _) = &value.value else {
            return Ok(None);
        };
        let at: usize = number.parse().unwrap_or(0);
        match (1..=width).contains(&at) {
            true => Ok(Some(at - 1)),
            false => Err(fail("42P10", format!("position {number} is not in select list"))),
        }
    }

    fn values(&self, values: &ast::Values) -> Result<Bound> {
        let nowhere = Scope::default();
        let place = Place::of(&nowhere, None);
        let mut rows = Vec::new();
        for row in &values.rows {
            let row = row
                .content
                .iter()
                .map(|item| self.expr(item, &place))
                .collect::<Result<Vec<_>>>()?;
            rows.push(row);
        }
        let width = rows.first().map_or(0, Vec::len);
        if rows.iter().any(|row| row.len() != width) {
            return Err(fail(SYNTAX, "VALUES lists must all be the same length"));
        }
        let mut kinds = vec![Type::Unknown; width];
        for (at, kind) in kinds.iter_mut().enumerate() {
            for row in &rows {
                *kind = shared(*kind, row[at].kind).ok_or_else(|| {
                    fail(
                        MISMATCH,
                        format!(
                            "VALUES types {} and {} cannot be matched",
                            kind.name(),
                            row[at].kind.name()
                        ),
                    )
                })?;
            }
        }
        // A column of nothing but parameters and literals stays unknown, for an insert to
        // give its type.
        let rows = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .zip(&kinds)
                    .map(|(item, kind)| match kind {
                        Type::Unknown => Ok(item.expr),
                        kind => Ok(self.coerced(item, *kind)?.expr),
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;
        let fields = kinds.iter().enumerate().map(|(at, kind)| Field {
            name: format!("column{}", at + 1),
            kind: *kind,
        });
        Ok(Bound::plain(Plan::Values(rows), fields.collect()))
    }

    fn combined(&self, body: &SetExpr, outer: Option<&Scope>) -> Result<Bound> {
        let SetExpr::SetOperation {
            left,
            op,
            set_quantifier,
            right,
        } = body
        else {
            let query = ast::Query {
                with: None,
                body: Box::new(body.clone()),
                order_by: None,
                limit_clause: None,
                fetch: None,
                locks: Vec::new(),
                for_clause: None,
                settings: None,
                format_clause: None,
                pipe_operators: Vec::new(),
            };
            return self.query(&query, outer, Use::Rows);
        };
        let all = match set_quantifier {
            ast::SetQuantifier::All => true,
            ast::SetQuantifier::Distinct | ast::SetQuantifier::None => false,
            _ => return Err(unsupported("by name")),
        };
        let op = match (op, all) {
            (ast::SetOperator::Union, true) => SetOp::Concat,
            (ast::SetOperator::Union, false) => SetOp::Union,
            (ast::SetOperator::Intersect, false) => SetOp::Intersect,
            (ast::SetOperator::Except | ast::SetOperator::Minus, false) => SetOp::Except,
            _ => return Err(unsupported("intersect all and except all")),
        };
        let (left, right) = (self.combined(left, outer)?, self.combined(right, outer)?);
        if left.fields.len() != right.fields.len() {
            return Err(fail(
                SYNTAX,
                "each side of a set operation must have the same number of columns",
            ));
        }
        if !left.links.is_empty() || !right.links.is_empty() {
            return Err(unsupported("a set operation that refers to the query around it"));
        }
        let mut fields = Vec::new();
        for (a, b) in left.fields.iter().zip(&right.fields) {
            let kind = shared(a.kind, b.kind).ok_or_else(|| {
                fail(
                    MISMATCH,
                    format!("types {} and {} cannot be matched", a.kind.name(), b.kind.name()),
                )
            })?;
            fields.push(Field {
                name: a.name.clone(),
                kind: if kind == Type::Unknown { Type::Text } else { kind },
            });
        }
        let side = |bound: Bound| -> Result<Plan> {
            let columns = bound
                .fields
                .iter()
                .zip(&fields)
                .enumerate()
                .map(|(at, (from, to))| {
                    let typed = Typed {
                        expr: Expr::Column(at),
                        kind: from.kind,
                    };
                    Ok(self.coerced(typed, to.kind)?.expr)
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Plan::Project(Box::new(bound.plan), columns))
        };
        let (left, right) = (side(left)?, side(right)?);
        Ok(Bound::plain(Plan::Combine(op, Box::new(left), Box::new(right)), fields))
    }

    fn select(
        &self,
        select: &ast::Select,
        order: &[ast::OrderByExpr],
        outer: Option<&Scope>,
        used: Use,
    ) -> Result<Bound> {
        if select.into.is_some() || select.top.is_some() || select.qualify.is_some() || !select.lateral_views.is_empty()
        {
            return Err(unsupported("select into, top, qualify or lateral view"));
        }
        // The tables, and the tests that join them.
        let mut scope = Scope::default();
        let mut units = Vec::new();
        let mut tests = Vec::new();
        for from in &select.from {
            self.from(from, &mut scope, &mut units, &mut tests)?;
        }
        let hollow = units
            .iter()
            .any(|(plan, _)| matches!(plan, Plan::Rows(rows, _) if rows.is_empty()));
        if let Some(selection) = &select.selection {
            let bound = self
                .expr(selection, &Place::of(&scope, outer))
                .and_then(|test| self.coerced(test, Type::Bool));
            match bound {
                Err(error) if hollow && unknown(&error) => {}
                test => tests.extend(test?.expr.conjuncts()),
            }
        }
        // The tests that read the query around this one.
        let mut links = Vec::new();
        let mut rest = Vec::new();
        let is_outer = |part: &Expr| matches!(part, Expr::Outer(_));
        let is_column = |part: &Expr| matches!(part, Expr::Column(_));
        let (linked, tests): (Vec<_>, Vec<_>) = tests.into_iter().partition(|test| test.any(&is_outer));
        for test in linked {
            match test {
                Expr::Compare(Compare::Eq, a, b) if !a.any(&is_column) && !b.any(&is_outer) => links.push((*a, *b)),
                Expr::Compare(Compare::Eq, a, b) if !b.any(&is_column) && !a.any(&is_outer) => links.push((*b, *a)),
                test if used == Use::Exists => rest.push(test),
                _ if hollow => {}
                _ => {
                    return Err(unsupported(
                        "a subquery that refers to the query around it other than by equalities in its where",
                    ))
                }
            }
        }
        let plan = joined(units, tests, scope.columns.len());

        // The columns, whose aggregates and windowed columns are gathered as they are met.
        let aggregates = RefCell::new(Vec::new());
        let windows = RefCell::new(Vec::new());
        let place = Place {
            scope: &scope,
            outer,
            aggregates: Some(&aggregates),
            windows: Some(&windows),
            named: &select.named_window,
            hollow,
        };
        let mut fields = Vec::new();
        let mut columns = Vec::new();
        for item in &select.projection {
            self.item(item, &place, &mut fields, &mut columns)?;
        }
        let mut grouped = Vec::new();
        let mut sets = None;
        match &select.group_by {
            ast::GroupByExpr::All(_) => return Err(unsupported("group by all")),
            ast::GroupByExpr::Expressions(items, with) => {
                if !with.is_empty() {
                    return Err(unsupported("group by ... with"));
                }
                self.grouping(items, &scope, outer, &fields, &columns, &mut grouped, &mut sets)?;
            }
        }
        let having = match &select.having {
            Some(having) => {
                let having = self.expr(having, &place)?;
                Some(self.coerced(having, Type::Bool)?.expr)
            }
            None => None,
        };
        // A key of `order by` is a field by its name or its number, or else an expression
        // over the tables.
        let mut sort = Vec::new();
        for item in order {
            let by_name = match &item.expr {
                Ast::Identifier(ident) => {
                    let name = folded(ident);
                    let mut known = fields.iter().enumerate().filter(|(_, field)| means(&name, &field.name));
                    match (known.next(), known.next()) {
                        (Some((at, _)), None) => Some(at),
                        (Some((at, _)), Some((other, _))) if same(&columns[at].expr) == same(&columns[other].expr) => {
                            Some(at)
                        }
                        (Some(_), Some(_)) => return Err(fail(AMBIGUOUS, format!("ORDER BY \"{name}\" is ambiguous"))),
                        _ => None,
                    }
                }
                other => self.position(other, fields.len())?,
            };
            let expr = match by_name {
                Some(at) => columns[at].expr.clone(),
                None => self.expr(&item.expr, &place)?.expr,
            };
            sort.push((expr, direction(item)));
        }
        let mut columns: Vec<Expr> = columns.into_iter().map(|column| column.expr).collect();
        let mut having = having;
        let mut plan = plan;
        let mut inner: Vec<Expr> = links.iter().map(|(_, inner)| inner.clone()).collect();
        let mut aggregates = aggregates.into_inner();
        let mut windows = windows.into_inner();
        let mut empty = null();
        let grouping = !aggregates.is_empty() || !grouped.is_empty() || having.is_some() || sets.is_some();
        if grouping {
            if !rest.is_empty() {
                return Err(unsupported(
                    "an aggregate in a subquery that refers to the query around it other than by equalities",
                ));
            }
            let alone = grouped.is_empty();
            let asked = grouped.len();
            for link in &inner {
                if !grouped.iter().any(|key| same(key) == same(link)) {
                    grouped.push(link.clone());
                }
            }
            if alone && having.is_none() && !columns.is_empty() {
                empty = emptied(&columns[0], &aggregates)?;
            }
            // A column of a table whose whole key is grouped by has one value in a group.
            let mut more = grouped.clone();
            let whole = |of: usize| {
                let mut keys = scope
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| column.of == of && column.key)
                    .peekable();
                keys.peek().is_some()
                    && keys.all(|(at, _)| {
                        grouped[..asked]
                            .iter()
                            .any(|key| matches!(key, Expr::Column(k) if *k == at))
                    })
            };
            let settled = |expr: &Expr, more: &mut Vec<Expr>| -> Result<Expr> {
                over(expr, more, &mut |at, more| {
                    let column = &scope.columns[at];
                    if sets.is_none() && whole(column.of) {
                        more.push(Expr::Column(at));
                        return Ok(Expr::Column(more.len() - 1));
                    }
                    Err(fail(
                        GROUPING,
                        format!(
                            "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                            column.name
                        ),
                    ))
                })
            };
            for column in &mut columns {
                *column = settled(column, &mut more)?;
            }
            for (key, _) in &mut sort {
                *key = settled(key, &mut more)?;
            }
            if let Some(having) = &mut having {
                *having = settled(having, &mut more)?;
            }
            for link in &mut inner {
                *link = settled(link, &mut more)?;
            }
            for (window, _) in &mut windows {
                window.each(&mut |expr| settled(expr, &mut more))?;
            }
            let width = more.len();
            let placed = |expr: &Expr| {
                replaced(expr, &|part| match part {
                    Expr::Aggregate(number) => Some(Expr::Column(width + number)),
                    _ => None,
                })
            };
            columns.iter_mut().for_each(|column| *column = placed(column));
            sort.iter_mut().for_each(|(key, _)| *key = placed(key));
            having = having.map(|having| placed(&having));
            for (window, _) in &mut windows {
                window.each(&mut |expr| Ok(placed(expr)))?;
            }
            plan = Plan::Group {
                input: Box::new(plan),
                keys: more,
                aggregates: aggregates.drain(..).map(|(aggregate, _)| aggregate).collect(),
                sets,
            };
            if let Some(having) = having {
                plan = Plan::Filter(Box::new(plan), having);
            }
        }
        if !windows.is_empty() {
            if !links.is_empty() || !rest.is_empty() {
                return Err(unsupported("a window in a subquery that refers to the query around it"));
            }
            let width = plan.width();
            let placed = |expr: &Expr| {
                replaced(expr, &|part| match part {
                    Expr::Windowed(number) => Some(Expr::Column(width + number)),
                    _ => None,
                })
            };
            columns.iter_mut().for_each(|column| *column = placed(column));
            sort.iter_mut().for_each(|(key, _)| *key = placed(key));
            plan = Plan::Window(Box::new(plan), windows.into_iter().map(|(window, _)| window).collect());
        }

        let outward = |expr: &Expr| {
            replaced(expr, &|part| match part {
                Expr::Outer(at) => Some(Expr::Column(*at)),
                _ => None,
            })
        };
        let keys: Vec<Expr> = links.iter().map(|(outer, _)| outward(outer)).collect();
        if used == Use::Exists {
            // Its columns do not matter, only whether there is a row.
            let mut extras = Vec::new();
            rest.iter().for_each(|test| test.columns(&mut extras));
            let mut outers = Vec::new();
            rest.iter().for_each(|test| outers_of(test, &mut outers));
            let test = Expr::joined(rest).map(|test| {
                replaced(&test, &|part| match part {
                    Expr::Column(at) => Some(Expr::Column(extras.iter().position(|extra| extra == at)?)),
                    Expr::Outer(at) => {
                        let place = outers.iter().position(|outer| outer == at)?;
                        Some(Expr::Column(extras.len() + place))
                    }
                    _ => None,
                })
            });
            let outputs = inner.into_iter().chain(extras.iter().map(|at| Expr::Column(*at)));
            return Ok(Bound {
                plan: Plan::Project(Box::new(plan), outputs.collect()),
                fields,
                links: keys,
                rest: test.map(|test| (test, outers.into_iter().map(Expr::Column).collect())),
                empty,
                first: false,
            });
        }

        let width = fields.len();
        columns.extend(inner);
        let shown = columns.len();
        let distinct = match &select.distinct {
            None | Some(ast::Distinct::All) => None,
            Some(ast::Distinct::Distinct) => Some(Vec::new()),
            Some(ast::Distinct::On(items)) => {
                let items = items
                    .iter()
                    .map(|item| Ok(self.expr(item, &Place::of(&scope, outer))?.expr));
                Some(items.collect::<Result<Vec<_>>>()?)
            }
        };
        // The keys of the sort are columns of the rows that are sorted.
        let mut keys_of = |expr: &Expr| match columns.iter().position(|column| same(column) == same(expr)) {
            Some(at) => at,
            None => {
                columns.push(expr.clone());
                columns.len() - 1
            }
        };
        let sort: Vec<(Expr, Direction)> = sort
            .iter()
            .map(|(key, direction)| (Expr::Column(keys_of(key)), *direction))
            .collect();
        match distinct {
            None => {
                let total = columns.len();
                plan = Plan::Project(Box::new(plan), columns);
                if !sort.is_empty() {
                    plan = Plan::Sort(Box::new(plan), sort);
                }
                if total > shown {
                    plan = Plan::Project(Box::new(plan), (0..shown).map(Expr::Column).collect());
                }
            }
            Some(on) if on.is_empty() => {
                if columns.len() > shown {
                    return Err(fail(
                        "42P10",
                        "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                    ));
                }
                plan = Plan::Distinct(Box::new(Plan::Project(Box::new(plan), columns)), shown);
                if !sort.is_empty() {
                    plan = Plan::Sort(Box::new(plan), sort);
                }
            }
            Some(on) => {
                if grouping {
                    return Err(unsupported("distinct on with group by"));
                }
                // The keys come first, as `Plan::Distinct` reads them.
                let count = on.len();
                let moved = |expr: &Expr| expr.moved(&|at| at + count);
                let all = on.into_iter().chain(columns.iter().cloned()).collect();
                plan = Plan::Project(Box::new(plan), all);
                if !sort.is_empty() {
                    let sort = sort.iter().map(|(key, direction)| (moved(key), *direction));
                    plan = Plan::Sort(Box::new(plan), sort.collect());
                }
                plan = Plan::Distinct(Box::new(plan), count);
                let shown = (count..count + shown).map(Expr::Column).collect();
                plan = Plan::Project(Box::new(plan), shown);
            }
        }
        debug_assert!(width <= shown);
        Ok(Bound {
            plan,
            fields,
            links: keys,
            rest: None,
            empty,
            first: false,
        })
    }

    /// Adds the fields and the columns of one item of a select list.
    fn item(
        &self,
        item: &ast::SelectItem,
        place: &Place<'_>,
        fields: &mut Vec<Field>,
        columns: &mut Vec<Typed>,
    ) -> Result<()> {
        let mut all = |table: Option<String>, options: &ast::WildcardAdditionalOptions| -> Result<()> {
            if options.opt_exclude.is_some() || options.opt_except.is_some() || options.opt_replace.is_some() {
                return Err(unsupported("leaving columns out of *"));
            }
            let mut any = false;
            for (at, column) in place.scope.columns.iter().enumerate() {
                let wanted = match &table {
                    Some(table) => column.table.as_deref().is_some_and(|known| means(table, known)),
                    None => !column.hidden,
                };
                if wanted {
                    any = true;
                    let typed = place.scope.typed(at, false);
                    fields.push(Field {
                        name: column.name.clone(),
                        kind: typed.kind,
                    });
                    columns.push(typed);
                }
            }
            match (any, table) {
                (false, Some(table)) => Err(fail(
                    NO_TABLE,
                    format!("missing FROM-clause entry for table \"{table}\""),
                )),
                (false, None) => Err(fail(SYNTAX, "SELECT * with no tables specified is not valid")),
                _ => Ok(()),
            }
        };
        let (ast, alias) = match item {
            ast::SelectItem::UnnamedExpr(ast) => (ast, None),
            ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(folded(alias))),
            ast::SelectItem::Wildcard(options) => return all(None, options),
            ast::SelectItem::QualifiedWildcard(ast::SelectItemQualifiedWildcardKind::ObjectName(name), options) => {
                return all(Some(split(name)?.1), options)
            }
            _ => return Err(unsupported(format!("{item} in a select list"))),
        };
        let typed = self.expr(ast, place)?;
        fields.push(Field {
            name: alias.unwrap_or_else(|| name_of(ast)),
            kind: match typed.kind {
                // A literal that nothing gives a type is text.
                Type::Unknown if !matches!(typed.expr, Expr::Param(_)) => Type::Text,
                kind => kind,
            },
        });
        columns.push(match typed {
            Typed {
                expr: Expr::Param(_),
                kind: Type::Unknown,
            } => self.coerced(typed, Type::Text)?,
            typed => typed,
        });
        if let Some(field) = fields.last_mut().filter(|field| field.kind == Type::Unknown) {
            field.kind = Type::Text;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn grouping(
        &self,
        items: &[Ast],
        scope: &Scope,
        outer: Option<&Scope>,
        fields: &[Field],
        columns: &[Typed],
        keys: &mut Vec<Expr>,
        sets: &mut Option<Vec<Vec<usize>>>,
    ) -> Result<()> {
        let key = |ast: &Ast, keys: &mut Vec<Expr>| -> Result<usize> {
            let expr = match (self.position(ast, fields.len())?, ast) {
                (Some(at), _) => columns[at].expr.clone(),
                (None, Ast::Identifier(ident)) if scope.find(None, &folded(ident))?.is_none() => {
                    let name = folded(ident);
                    match fields.iter().position(|field| means(&name, &field.name)) {
                        Some(at) => columns[at].expr.clone(),
                        None => self.expr(ast, &Place::of(scope, outer))?.expr,
                    }
                }
                _ => self.expr(ast, &Place::of(scope, outer))?.expr,
            };
            if expr.any(&|part| matches!(part, Expr::Aggregate(_) | Expr::Windowed(_))) {
                return Err(fail(GROUPING, "aggregate functions are not allowed in GROUP BY"));
            }
            Ok(match keys.iter().position(|known| same(known) == same(&expr)) {
                Some(at) => at,
                None => {
                    keys.push(expr);
                    keys.len() - 1
                }
            })
        };
        let list = |items: &[Ast], keys: &mut Vec<Expr>| -> Result<Vec<usize>> {
            items.iter().map(|item| key(item, keys)).collect()
        };
        let lists = |lists: &[Vec<Ast>], keys: &mut Vec<Expr>| -> Result<Vec<Vec<usize>>> {
            lists.iter().map(|items| list(items, keys)).collect()
        };
        let mut made: Vec<Vec<usize>> = vec![Vec::new()];
        for item in items {
            let these: Vec<Vec<usize>> = match item {
                Ast::Rollup(items) => {
                    let parts = lists(items, keys)?;
                    (0..=parts.len()).rev().map(|count| parts[..count].concat()).collect()
                }
                Ast::Cube(items) => {
                    let parts = lists(items, keys)?;
                    if parts.len() > 10 {
                        return Err(unsupported("a cube of more than 10 keys"));
                    }
                    (0..1usize << parts.len())
                        .rev()
                        .map(|mask| {
                            let chosen = parts.iter().enumerate();
                            chosen
                                .filter(|(at, _)| mask >> (parts.len() - 1 - at) & 1 == 1)
                                .flat_map(|(_, part)| part.iter().copied())
                                .collect()
                        })
                        .collect()
                }
                Ast::GroupingSets(items) => lists(items, keys)?,
                Ast::Tuple(items) => vec![list(items, keys)?],
                item => vec![vec![key(item, keys)?]],
            };
            made = made
                .iter()
                .flat_map(|set| these.iter().map(move |more| [&set[..], &more[..]].concat()))
                .collect();
        }
        if made.len() > 1 {
            *sets = Some(made);
        }
        Ok(())
    }

    // Tables.

    /// Adds the columns of `from` to `scope`, and its units and tests to the others.
    fn from(
        &self,
        from: &ast::TableWithJoins,
        scope: &mut Scope,
        units: &mut Vec<(Plan, usize)>,
        tests: &mut Vec<Expr>,
    ) -> Result<()> {
        let first = units.len();
        let start = scope.columns.len();
        self.factor(&from.relation, scope, units, tests)?;
        for join in &from.joins {
            use ast::JoinOperator as J;
            let (kind, constraint) = match &join.join_operator {
                J::Join(on) | J::Inner(on) => (JoinKind::Inner, on),
                J::CrossJoin(on) => (JoinKind::Cross, on),
                J::Left(on) | J::LeftOuter(on) => (JoinKind::Left, on),
                J::Right(on) | J::RightOuter(on) => (JoinKind::Right, on),
                J::FullOuter(on) => (JoinKind::Full, on),
                _ => return Err(unsupported("this kind of join")),
            };
            let middle = scope.columns.len();
            let (mut right, mut within) = (Vec::new(), Vec::new());
            self.factor(&join.relation, scope, &mut right, &mut within)?;
            let on = self.constraint(constraint, kind, scope, start, middle)?;
            if matches!(kind, JoinKind::Inner | JoinKind::Cross) {
                units.extend(right);
                tests.extend(within);
                tests.extend(on);
                continue;
            }
            // An outer join is a unit of what is to its left, as no test after it may be
            // made before it.
            let end = scope.columns.len();
            let lefts: Vec<(Plan, usize)> = units.drain(first..).collect();
            let left = match first {
                0 => joined_from(lefts, std::mem::take(tests), start, middle),
                _ => {
                    let (own, others) = std::mem::take(tests).into_iter().partition::<Vec<_>, _>(|test| {
                        let mut columns = Vec::new();
                        test.columns(&mut columns);
                        columns.iter().all(|at| (start..middle).contains(at))
                    });
                    *tests = others;
                    joined_from(lefts, own, start, middle)
                }
            };
            let right = joined_from(right, within, middle, end);
            for column in &mut scope.columns[start..end] {
                column.nullable = true;
            }
            units.push((outer_join(left, right, kind, on, start, middle), start));
        }
        Ok(())
    }

    fn constraint(
        &self,
        constraint: &ast::JoinConstraint,
        kind: JoinKind,
        scope: &mut Scope,
        start: usize,
        middle: usize,
    ) -> Result<Vec<Expr>> {
        let names: Vec<String> = match constraint {
            ast::JoinConstraint::On(on) => {
                let within = Scope {
                    columns: scope.columns.clone(),
                };
                let test = self.expr(on, &Place::of(&within, None))?;
                return Ok(self.coerced(test, Type::Bool)?.expr.conjuncts());
            }
            ast::JoinConstraint::None => return Ok(Vec::new()),
            ast::JoinConstraint::Using(names) | ast::JoinConstraint::UsingAlias(names, _) => {
                names.iter().map(|name| Ok(split(name)?.1)).collect::<Result<_>>()?
            }
            ast::JoinConstraint::Natural => scope.columns[middle..]
                .iter()
                .filter(|column| {
                    let mut left = scope.columns[start..middle].iter();
                    left.any(|other| !other.hidden && other.name == column.name)
                })
                .map(|column| column.name.clone())
                .collect(),
        };
        let mut tests = Vec::new();
        for name in names {
            let find = |columns: &[Column]| {
                columns
                    .iter()
                    .position(|column| !column.hidden && means(&name, &column.name))
            };
            let (Some(left), Some(right)) = (find(&scope.columns[start..middle]), find(&scope.columns[middle..]))
            else {
                return Err(fail(
                    NO_COLUMN,
                    format!("column \"{name}\" specified in USING clause does not exist in both tables"),
                ));
            };
            let (left, right) = (start + left, middle + right);
            tests.push(
                self.compared(Compare::Eq, scope.typed(left, false), scope.typed(right, false))?
                    .expr,
            );
            match kind {
                JoinKind::Full => return Err(unsupported("a full join with using")),
                // The side whose rows are all kept has the value.
                JoinKind::Right => scope.columns[left].hidden = true,
                _ => scope.columns[right].hidden = true,
            }
        }
        Ok(tests)
    }

    fn factor(
        &self,
        factor: &TableFactor,
        scope: &mut Scope,
        units: &mut Vec<(Plan, usize)>,
        tests: &mut Vec<Expr>,
    ) -> Result<()> {
        let start = scope.columns.len();
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let (plan, added) = self.relation(name, alias.as_ref())?;
                scope.columns.extend(added.columns);
                units.push((plan, start));
            }
            TableFactor::Table {
                name,
                alias,
                args: Some(args),
                ..
            } => {
                let (_, function) = split(name)?;
                if function != "generate_series" {
                    return Err(unsupported(format!("{function}() in FROM")));
                }
                let nowhere = Scope::default();
                let mut kind = Type::Int;
                let mut parts = Vec::new();
                for (at, arg) in args.args.iter().enumerate() {
                    let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(arg)) = arg else {
                        return Err(unsupported("this argument of generate_series()"));
                    };
                    let typed = self.expr(arg, &Place::of(&nowhere, None))?;
                    if at == 0 && typed.kind != Type::Unknown {
                        kind = if typed.kind == Type::Date {
                            Type::Instant
                        } else {
                            typed.kind
                        };
                    }
                    let wanted = if at == 2 && !kind.number() {
                        Type::Interval
                    } else {
                        kind
                    };
                    parts.push(self.coerced(typed, wanted)?.expr);
                }
                if !(2..=3).contains(&parts.len()) || !matches!(kind, Type::Int | Type::Timestamp | Type::Instant) {
                    return Err(unsupported("generate_series() of these arguments"));
                }
                let mut column = Column::plain("generate_series", kind);
                if let Some(alias) = alias {
                    column.table = Some(folded(&alias.name));
                    column.name = folded(alias.columns.first().map_or(&alias.name, |column| &column.name));
                }
                scope.columns.push(column);
                units.push((Plan::Series(parts), start));
            }
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias,
                ..
            } => {
                let bound = self.query(subquery, None, Use::Rows)?;
                let columns = self.renamed(&bound.fields, alias.as_ref())?;
                scope.columns.extend(columns);
                units.push((bound.plan, start));
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => {
                // Its tables are one unit, as an outer join in it may read all of them.
                let (mut inner, mut within) = (Vec::new(), Vec::new());
                self.from(table_with_joins, scope, &mut inner, &mut within)?;
                let end = scope.columns.len();
                let (own, others) = within.into_iter().partition::<Vec<_>, _>(|test| {
                    let mut columns = Vec::new();
                    test.columns(&mut columns);
                    columns.iter().all(|at| (start..end).contains(at))
                });
                tests.extend(others);
                units.push((joined_from(inner, own, start, end), start));
            }
            TableFactor::Derived { lateral: true, .. } => return Err(unsupported("lateral")),
            other => return Err(unsupported(format!("{other} in FROM"))),
        }
        Ok(())
    }

    /// The columns of a subquery of `from`, with the names that `alias` gives them.
    fn renamed(&self, fields: &[Field], alias: Option<&ast::TableAlias>) -> Result<Vec<Column>> {
        let of = self.numbered();
        let given = alias.map_or(&[][..], |alias| &alias.columns);
        if given.len() > fields.len() {
            return Err(fail("42P10", "the alias has more columns than its table"));
        }
        Ok(fields
            .iter()
            .enumerate()
            .map(|(at, field)| Column {
                table: alias.map(|alias| folded(&alias.name)),
                name: given
                    .get(at)
                    .map_or_else(|| field.name.clone(), |column| folded(&column.name)),
                of,
                ..Column::plain("", field.kind)
            })
            .collect())
    }

    fn numbered(&self) -> usize {
        let number = self.next.get();
        self.next.set(number + 1);
        number
    }

    /// The table, or the query of `with`, called `name`.
    fn relation(&self, name: &ast::ObjectName, alias: Option<&ast::TableAlias>) -> Result<(Plan, Scope)> {
        let (schema, table) = split(name)?;
        let cte = match schema {
            Some(_) => None,
            None => {
                let ctes = self.ctes.borrow();
                let found = ctes.iter().rev().find(|(known, ..)| *known == table);
                found.map(|(_, cte, before)| (cte.clone(), *before))
            }
        };
        if let Some((cte, before)) = cte {
            let hidden = self.ctes.borrow_mut().split_off(before);
            let bound = self.query(&cte.query, None, Use::Rows);
            self.ctes.borrow_mut().extend(hidden);
            let bound = bound?;
            let mut columns = self.renamed(&bound.fields, Some(&cte.alias))?;
            if let Some(alias) = alias {
                let fields: Vec<Field> = columns
                    .iter()
                    .map(|column| Field {
                        name: column.name.clone(),
                        kind: column.kind,
                    })
                    .collect();
                columns = self.renamed(&fields, Some(alias))?;
            }
            return Ok((bound.plan, Scope { columns }));
        }
        let relation = self.found(schema.as_deref(), &table)?;
        let mut columns = self.columns(&relation, &table);
        if let Some(alias) = alias {
            let called = folded(&alias.name);
            for (at, column) in columns.iter_mut().enumerate() {
                column.table = Some(called.clone());
                if let Some(given) = alias.columns.get(at) {
                    column.name = folded(&given.name);
                }
            }
        }
        let plan = match relation {
            Relation::Table(table) => Plan::Table(table),
            Relation::Columns(table) => Plan::Columns(table),
            Relation::Rows(columns, rows) => Plan::Rows(rows, columns.len()),
        };
        Ok((plan, Scope { columns }))
    }

    fn found(&self, schema: Option<&str>, name: &str) -> Result<Relation> {
        let relation = self.tables.find(schema, name).ok_or_else(|| {
            let name = match schema {
                Some(schema) => format!("{schema}.{name}"),
                None => name.to_string(),
            };
            fail(NO_TABLE, format!("relation \"{name}\" does not exist"))
        })?;
        if matches!(relation, Relation::Rows(..)) {
            self.fleeting.set(true);
        }
        Ok(relation)
    }

    fn columns(&self, relation: &Relation, table: &str) -> Vec<Column> {
        let of = self.numbered();
        let schema = match relation {
            Relation::Table(table) => &table.schema,
            Relation::Columns(table) => &table.schema,
            Relation::Rows(columns, _) => {
                return columns
                    .iter()
                    .map(|(name, kind)| Column {
                        table: Some(table.to_string()),
                        of,
                        ..Column::plain(name, *kind)
                    })
                    .collect()
            }
        };
        schema
            .fields
            .iter()
            .map(|(name, field)| {
                use crate::scalar::Kind as Scalar;
                use crate::schema::Kind;
                Column {
                    table: Some(table.to_string()),
                    name: name.clone(),
                    kind: Type::of(&field.kind),
                    foreign: matches!(field.kind, Kind::Scalar(Scalar::Money | Scalar::Ip)),
                    nullable: field.optional,
                    hidden: false,
                    of,
                    key: schema.key.contains(name),
                }
            })
            .collect()
    }

    // Writes.

    fn stored(&self, name: &ast::ObjectName, alias: Option<&ast::Ident>) -> Result<(Relation, Scope)> {
        let (schema, table) = split(name)?;
        let relation = self.found(schema.as_deref(), &table)?;
        if matches!(relation, Relation::Rows(..)) {
            return Err(fail("42501", format!("the catalog's {table} cannot be changed")));
        }
        let mut columns = self.columns(&relation, &table);
        if let Some(alias) = alias {
            columns.iter_mut().for_each(|column| column.table = Some(folded(alias)));
        }
        Ok((relation, Scope { columns }))
    }

    fn column(scope: &Scope, table: &ast::ObjectName, name: &ast::ObjectName) -> Result<usize> {
        let (_, name) = split(name)?;
        scope.find(None, &name)?.ok_or_else(|| {
            fail(
                NO_COLUMN,
                format!("column \"{name}\" of relation \"{table}\" does not exist"),
            )
        })
    }

    fn returning(
        &self,
        items: Option<&Vec<ast::SelectItem>>,
        scope: &Scope,
    ) -> Result<(Option<Vec<Expr>>, Vec<Field>)> {
        let Some(items) = items else {
            return Ok((None, Vec::new()));
        };
        let (mut fields, mut columns) = (Vec::new(), Vec::new());
        let place = Place::of(scope, None);
        for item in items {
            self.item(item, &place, &mut fields, &mut columns)?;
        }
        Ok((Some(columns.into_iter().map(|column| column.expr).collect()), fields))
    }

    fn insert(&self, insert: &ast::Insert) -> Result<(Action, Vec<Field>)> {
        let ast::TableObject::TableName(name) = &insert.table else {
            return Err(unsupported("insert into this"));
        };
        let alias = insert.table_alias.as_ref().map(|alias| &alias.alias);
        let (relation, scope) = self.stored(name, alias)?;
        let mut columns: Vec<usize> = match insert.columns.is_empty() {
            true => (0..scope.columns.len()).collect(),
            false => insert
                .columns
                .iter()
                .map(|column| Self::column(&scope, name, column))
                .collect::<Result<_>>()?,
        };
        let rows = match &insert.source {
            None => Plan::Values(vec![Vec::new()]),
            Some(source) => {
                // `default` in a row of values leaves the column out, which only a row of
                // its own can do.
                let bound = match &*source.body {
                    SetExpr::Values(values) if source.order_by.is_none() && source.limit_clause.is_none() => {
                        let is_default = |item: &Ast| matches!(item, Ast::Identifier(ident) if ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("default"));
                        let first = values.rows.first().map_or(&[][..], |row| &row.content[..]);
                        let left: Vec<usize> = (0..first.len()).filter(|at| is_default(&first[*at])).collect();
                        let mut values = values.clone();
                        for row in &mut values.rows {
                            let defaults = (0..row.content.len()).filter(|at| is_default(&row.content[*at]));
                            if !defaults.eq(left.iter().copied()) {
                                return Err(unsupported("default in some of the rows of an insert"));
                            }
                            let mut at = 0;
                            row.content.retain(|_| {
                                at += 1;
                                !left.contains(&(at - 1))
                            });
                        }
                        let total = first.len();
                        if total > columns.len() || (!insert.columns.is_empty() && total < columns.len()) {
                            return Err(fail(SYNTAX, "INSERT has a different number of columns and expressions"));
                        }
                        columns.truncate(total);
                        let mut at = 0;
                        columns.retain(|_| {
                            at += 1;
                            !left.contains(&(at - 1))
                        });
                        self.values(&values)?
                    }
                    _ => self.query(source, None, Use::Rows)?,
                };
                let width = bound.fields.len();
                if width > columns.len() || (!insert.columns.is_empty() && width < columns.len()) {
                    return Err(fail(SYNTAX, "INSERT has a different number of columns and expressions"));
                }
                columns.truncate(width);
                let kinds: Vec<Type> = columns.iter().map(|at| scope.columns[*at].kind).collect();
                match bound.plan {
                    Plan::Values(rows) => Plan::Values(
                        rows.into_iter()
                            .map(|row| {
                                let items = row.into_iter().zip(bound.fields.iter().zip(&kinds));
                                items
                                    .map(|(expr, (field, kind))| {
                                        let typed = Typed { expr, kind: field.kind };
                                        Ok(self.assigned(typed, *kind)?.expr)
                                    })
                                    .collect::<Result<Vec<_>>>()
                            })
                            .collect::<Result<_>>()?,
                    ),
                    plan => {
                        let columns = bound.fields.iter().zip(&kinds).enumerate();
                        let columns = columns.map(|(at, (field, kind))| {
                            let typed = Typed {
                                expr: Expr::Column(at),
                                kind: field.kind,
                            };
                            Ok(self.assigned(typed, *kind)?.expr)
                        });
                        Plan::Project(Box::new(plan), columns.collect::<Result<_>>()?)
                    }
                }
            }
        };
        let conflict = match &insert.on {
            None => Conflict::Fail,
            Some(ast::OnInsert::OnConflict(on)) => {
                let Relation::Table(table) = &relation else {
                    return Err(unsupported("on conflict of a table without a key"));
                };
                if let Some(ast::ConflictTarget::OnConstraint(_)) = &on.conflict_target {
                    return Err(unsupported("on conflict on constraint"));
                }
                if let Some(ast::ConflictTarget::Columns { columns, .. }) = &on.conflict_target {
                    let named = columns
                        .iter()
                        .map(|column| {
                            scope
                                .find(None, &folded(column))?
                                .map(|at| scope.columns[at].name.clone())
                                .ok_or_else(|| fail(NO_COLUMN, format!("column \"{column}\" does not exist")))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let key = &table.schema.key;
                    if named.len() != key.len() || !named.iter().all(|name| key.contains(name)) {
                        return Err(unsupported("on conflict of columns other than the key"));
                    }
                }
                match &on.action {
                    ast::OnConflictAction::DoNothing => Conflict::Skip,
                    ast::OnConflictAction::DoUpdate(update) => {
                        let mut both = scope.clone();
                        both.columns.extend(scope.columns.iter().map(|column| Column {
                            table: Some("excluded".to_string()),
                            hidden: true,
                            ..column.clone()
                        }));
                        let set = self.assignments(&update.assignments, name, &scope, &both)?;
                        let test = match &update.selection {
                            Some(test) => {
                                let test = self.expr(test, &Place::of(&both, None))?;
                                Some(self.coerced(test, Type::Bool)?.expr)
                            }
                            None => None,
                        };
                        Conflict::Update(set, test)
                    }
                }
            }
            Some(_) => return Err(unsupported("on duplicate key update; use on conflict")),
        };
        let (returning, fields) = self.returning(insert.returning.as_ref(), &scope)?;
        let action = Action::Insert {
            into: relation,
            columns,
            rows,
            conflict,
            returning,
        };
        Ok((action, fields))
    }

    fn assignments(
        &self,
        assignments: &[ast::Assignment],
        table: &ast::ObjectName,
        scope: &Scope,
        read: &Scope,
    ) -> Result<Vec<(usize, Expr)>> {
        let mut set = Vec::new();
        for assignment in assignments {
            let ast::AssignmentTarget::ColumnName(name) = &assignment.target else {
                return Err(unsupported("setting several columns at once"));
            };
            let at = Self::column(scope, table, name)?;
            let typed = self.expr(&assignment.value, &Place::of(read, None))?;
            set.push((at, self.assigned(typed, scope.columns[at].kind)?.expr));
        }
        Ok(set)
    }

    /// The table of an `update` or a `delete`, which has a key, and its scope.
    fn changing(&self, from: &ast::TableWithJoins) -> Result<(Arc<store::Table>, Scope, ast::ObjectName)> {
        let TableFactor::Table { name, alias, .. } = &from.relation else {
            return Err(unsupported("changing this"));
        };
        if !from.joins.is_empty() {
            return Err(unsupported("changing a join"));
        }
        match self.stored(name, alias.as_ref().map(|alias| &alias.name))? {
            (Relation::Table(table), scope) => Ok((table, scope, name.clone())),
            _ => Err(unsupported(
                "changing the rows of a column table, which only takes new ones,",
            )),
        }
    }

    fn test(&self, selection: Option<&Ast>, scope: &Scope) -> Result<Option<Expr>> {
        let Some(selection) = selection else { return Ok(None) };
        let test = self.expr(selection, &Place::of(scope, None))?;
        Ok(Expr::joined(implied(self.coerced(test, Type::Bool)?.expr.conjuncts())))
    }

    fn update(&self, update: &ast::Update) -> Result<(Action, Vec<Field>)> {
        if update.from.is_some() || update.limit.is_some() || !update.order_by.is_empty() {
            return Err(unsupported("update with from, order by or limit"));
        }
        let (table, scope, name) = self.changing(&update.table)?;
        let set = self.assignments(&update.assignments, &name, &scope, &scope)?;
        let test = self.test(update.selection.as_ref(), &scope)?;
        let (returning, fields) = self.returning(update.returning.as_ref(), &scope)?;
        let action = Action::Update {
            table,
            test,
            set,
            returning,
        };
        Ok((action, fields))
    }

    fn delete(&self, delete: &ast::Delete) -> Result<(Action, Vec<Field>)> {
        if delete.using.is_some() || delete.limit.is_some() || !delete.order_by.is_empty() || !delete.tables.is_empty()
        {
            return Err(unsupported("delete with using, order by or limit"));
        }
        let (ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from)) = &delete.from;
        let [from] = &from[..] else {
            return Err(unsupported("delete from several tables"));
        };
        let (table, scope, _) = self.changing(from)?;
        let test = self.test(delete.selection.as_ref(), &scope)?;
        let (returning, fields) = self.returning(delete.returning.as_ref(), &scope)?;
        let action = Action::Delete { table, test, returning };
        Ok((action, fields))
    }

    // Expressions.

    /// `typed` as a value of `kind`, where only a literal, a parameter and a null become
    /// one without `cast()`, and a number another number.
    fn coerced(&self, typed: Typed, kind: Type) -> Result<Typed> {
        if typed.kind == kind || kind == Type::Unknown {
            return Ok(typed);
        }
        let expr = match (typed.kind, typed.expr) {
            (Type::Unknown, Expr::Param(at)) => {
                let mut params = self.params.borrow_mut();
                if params[at] == Type::Unknown {
                    params[at] = if kind == Type::Label { Type::Text } else { kind };
                }
                match params[at] == kind || kind == Type::Label {
                    true => Expr::Param(at),
                    false => Expr::Cast(Box::new(Expr::Param(at)), kind),
                }
            }
            (Type::Unknown, Expr::Const(value)) => Expr::Const(value::cast(&value, kind)?),
            (from, Expr::Const(value)) if from.number() && kind.number() => Expr::Const(value::cast(&value, kind)?),
            (Type::Unknown, expr) => Expr::Cast(Box::new(expr), kind),
            (Type::Label, expr) if kind == Type::Text => Expr::Cast(Box::new(expr), kind),
            (Type::Text, expr) if kind == Type::Label => expr,
            (from, expr) if from.number() && kind.number() => match kind {
                // A whole number is a numeric as it is.
                Type::Numeric if from == Type::Int => expr,
                _ => Expr::Cast(Box::new(expr), kind),
            },
            (Type::Date, expr) if matches!(kind, Type::Timestamp | Type::Instant) => Expr::Cast(Box::new(expr), kind),
            (Type::Timestamp, expr) if kind == Type::Instant => Expr::Cast(Box::new(expr), kind),
            (from, _) => {
                return Err(fail(
                    MISMATCH,
                    format!("expected {}, but the expression is {}", kind.name(), from.name()),
                ))
            }
        };
        Ok(Typed { expr, kind })
    }

    /// `coerced()` for a value that is stored in a column of type `kind`, which the
    /// column's schema then converts and checks.
    fn assigned(&self, typed: Typed, kind: Type) -> Result<Typed> {
        match (typed.kind, kind) {
            (Type::Text | Type::Label, Type::Json) | (_, Type::Label) if typed.kind != Type::Unknown => {
                Ok(Typed { kind, expr: typed.expr })
            }
            (from, Type::Text) if from != Type::Unknown => Ok(Typed {
                expr: Expr::Cast(Box::new(typed.expr), kind),
                kind,
            }),
            (Type::Instant, Type::Timestamp | Type::Date | Type::Time) | (Type::Timestamp, Type::Date | Type::Time) => {
                Ok(Typed {
                    expr: Expr::Cast(Box::new(typed.expr), kind),
                    kind,
                })
            }
            (Type::List(_), Type::Json) => Ok(Typed { expr: typed.expr, kind }),
            _ => self.coerced(typed, kind),
        }
    }

    fn compared(&self, op: Compare, a: Typed, b: Typed) -> Result<Typed> {
        let word = match op {
            Compare::Eq => "=",
            Compare::Ne => "<>",
            Compare::Lt => "<",
            Compare::Le => "<=",
            Compare::Gt => ">",
            Compare::Ge => ">=",
        };
        let (a, b) = self.matched(a, b, word, matches!(op, Compare::Eq | Compare::Ne))?;
        Ok(boolean(Expr::Compare(op, Box::new(a), Box::new(b))))
    }

    /// Two expressions that can be compared. `equal` is whether only for being equal.
    fn matched(&self, a: Typed, b: Typed, word: &str, equal: bool) -> Result<(Expr, Expr)> {
        let kind = shared(a.kind, b.kind).ok_or_else(|| mismatch(a.kind, word, b.kind))?;
        if kind == Type::Json {
            return Err(unsupported("comparing json"));
        }
        // Numbers of different types are compared as they are.
        if a.kind.number() && b.kind.number() {
            return Ok((a.expr, b.expr));
        }
        let fixed = |typed: &Typed| typed.kind == Type::Unknown;
        let kind = match kind {
            // A column of labels is compared with a literal as it is, by which an index
            // on it can be used.
            Type::Label if equal && (fixed(&a) || fixed(&b)) => Type::Label,
            Type::Label | Type::Unknown => Type::Text,
            kind => kind,
        };
        Ok((self.coerced(a, kind)?.expr, self.coerced(b, kind)?.expr))
    }

    fn arithmetic(&self, op: Op, a: Typed, b: Typed) -> Result<Typed> {
        // An interval that is written has its months, which no value of one can.
        let months = |typed: &Typed, other: Type| match (&typed.expr, typed.kind) {
            (Expr::Const(Value::Str(text)), Type::Interval) => Some(value::interval(text)),
            (Expr::Const(Value::Str(text)), Type::Unknown)
                if matches!(other, Type::Timestamp | Type::Instant | Type::Date) && value::interval(text).is_ok() =>
            {
                Some(value::interval(text))
            }
            _ => None,
        };
        let moment = |kind: Type| matches!(kind, Type::Date | Type::Timestamp | Type::Instant | Type::Time);
        for (of, by, back) in [(&a, &b, op == Op::Sub), (&b, &a, false)] {
            if !moment(of.kind) || !matches!(op, Op::Add | Op::Sub) || (back != (op == Op::Sub)) {
                continue;
            }
            if let Some(by) = months(by, of.kind) {
                return Ok(Typed {
                    expr: Expr::Moved(Box::new(of.expr.clone()), by?, back),
                    kind: if of.kind == Type::Date {
                        Type::Timestamp
                    } else {
                        of.kind
                    },
                });
            }
        }
        let (a, b) = (self.settled(a)?, self.settled(b)?);
        let word = op.symbol();
        let refused = mismatch(a.kind, word, b.kind);
        let kind = match (a.kind, op, b.kind) {
            (Type::Unknown, _, Type::Unknown) => {
                return Err(fail("42725", format!("operator is not unique: unknown {word} unknown")))
            }
            (Type::Date, Op::Sub, Type::Unknown) => Type::Date,
            (Type::Date, Op::Add, Type::Unknown) => Type::Int,
            (Type::Unknown, _, other) | (other, _, Type::Unknown) if other.number() => other,
            (Type::Unknown, _, other) | (other, _, Type::Unknown) => other,
            _ => Type::Unknown,
        };
        let (a, b) = match (a.kind, b.kind) {
            (Type::Unknown, _) => (self.coerced(a, kind)?, b),
            (_, Type::Unknown) => (a, self.coerced(b, kind)?),
            _ => (a, b),
        };
        let kind = match (a.kind, op, b.kind) {
            (x, _, y) if x.number() && y.number() => shared(x, y).unwrap_or(Type::Numeric),
            (Type::Date, Op::Sub, Type::Date) => Type::Int,
            (Type::Date, Op::Add | Op::Sub, Type::Int) | (Type::Int, Op::Add, Type::Date) => Type::Date,
            (Type::Date, Op::Add | Op::Sub, Type::Interval) | (Type::Interval, Op::Add, Type::Date) => Type::Timestamp,
            (x @ (Type::Timestamp | Type::Instant | Type::Time), Op::Add | Op::Sub, Type::Interval)
            | (Type::Interval, Op::Add, x @ (Type::Timestamp | Type::Instant | Type::Time)) => x,
            (Type::Interval, Op::Add | Op::Sub, Type::Interval) => Type::Interval,
            (Type::Interval, Op::Mul | Op::Div, y) if y.number() => Type::Interval,
            (x, Op::Mul, Type::Interval) if x.number() => Type::Interval,
            (x, Op::Sub, y) if moment(x) && moment(y) => {
                let kind = shared(x, y).ok_or(refused)?;
                let (a, b) = (self.coerced(a, kind)?, self.coerced(b, kind)?);
                return Ok(Typed {
                    expr: Expr::Arithmetic(op, Box::new(a.expr), Box::new(b.expr)),
                    kind: Type::Interval,
                });
            }
            _ => return Err(refused),
        };
        let (mut a, mut b) = (a.expr, b.expr);
        if kind == Type::Float && op == Op::Div {
            // A `number` of hawk's may hold whole numbers, whose quotient is cut short.
            [&mut a, &mut b]
                .into_iter()
                .filter(|side| !matches!(side, Expr::Const(Value::Float(_))))
                .for_each(|side| *side = Expr::Cast(Box::new(side.clone()), Type::Float));
        }
        let expr = match (kind, op) {
            (Type::Numeric, Op::Div) => Expr::Call(function::find("/", 2).expect("it is there"), vec![a, b]),
            _ => Expr::Arithmetic(op, Box::new(a), Box::new(b)),
        };
        Ok(Typed { expr, kind })
    }

    /// `typed` with an interval that is written made a value.
    fn settled(&self, typed: Typed) -> Result<Typed> {
        match typed {
            Typed {
                expr: Expr::Const(Value::Str(text)),
                kind: Type::Interval,
            } => Ok(constant(
                value::cast(&Value::Str(text), Type::Interval)?,
                Type::Interval,
            )),
            typed => Ok(typed),
        }
    }

    fn list(&self, items: &[Ast], place: &Place<'_>) -> Result<Vec<Typed>> {
        items.iter().map(|item| self.expr(item, place)).collect()
    }

    /// Branches of one value, with the type they share.
    fn branches(&self, branches: Vec<Typed>, what: &str) -> Result<(Vec<Expr>, Type)> {
        let mut kind = Type::Unknown;
        for branch in &branches {
            kind = shared(kind, branch.kind).ok_or_else(|| {
                fail(
                    MISMATCH,
                    format!(
                        "{what} types {} and {} cannot be matched",
                        kind.name(),
                        branch.kind.name()
                    ),
                )
            })?;
        }
        // A branch may be text that is none of an enum's labels.
        if matches!(kind, Type::Unknown | Type::Label) {
            kind = Type::Text;
        }
        let exprs = branches
            .into_iter()
            .map(|branch| Ok(self.coerced(branch, kind)?.expr))
            .collect::<Result<_>>()?;
        Ok((exprs, kind))
    }

    /// A test that is true of what `ast` gives.
    fn truth(&self, ast: &Ast, place: &Place<'_>) -> Result<Expr> {
        let typed = self.expr(ast, place)?;
        Ok(self.coerced(typed, Type::Bool)?.expr)
    }

    fn expr(&self, ast: &Ast, place: &Place<'_>) -> Result<Typed> {
        let negated = |typed: Typed, negated: bool| match negated {
            true => boolean(Expr::Not(Box::new(typed.expr))),
            false => typed,
        };
        Ok(match ast {
            _ if place.hollow => match self.expr(
                ast,
                &Place {
                    hollow: false,
                    ..*place
                },
            ) {
                Err(error) if unknown(&error) => constant(Value::Null, Type::Text),
                typed => typed?,
            },
            Ast::Nested(inner) => self.expr(inner, place)?,
            Ast::Collate { expr, .. } => self.expr(expr, place)?,
            Ast::Identifier(ident) => self.name(None, &folded(ident), place, ident.quote_style.is_none())?,
            Ast::CompoundIdentifier(parts) => {
                let (name, before) = parts.split_last().ok_or_else(|| fail(SYNTAX, "a name is empty"))?;
                self.name(before.last().map(folded).as_deref(), &folded(name), place, false)?
            }
            Ast::Value(value) => self.literal(&value.value)?,
            Ast::TypedString(typed) => {
                let written = self.literal(&typed.value.value)?;
                self.cast(written, &typed.data_type)?
            }
            Ast::Interval(interval) => {
                let Ast::Value(written) = &*interval.value else {
                    return Err(unsupported("an interval of an expression"));
                };
                let mut written = match &written.value {
                    ast::Value::SingleQuotedString(text) => text.clone(),
                    ast::Value::Number(number, _) => number.clone(),
                    other => return Err(unsupported(format!("interval {other}"))),
                };
                if let Some(unit) = &interval.leading_field {
                    written = format!("{written} {unit}");
                }
                // It is kept as it is written until it meets what it is added to; see
                // `arithmetic()`.
                value::interval(&written)?;
                constant(value::text(written), Type::Interval)
            }
            Ast::IsNull(inner) => boolean(Expr::IsNull(Box::new(self.expr(inner, place)?.expr))),
            Ast::IsNotNull(inner) => negated(boolean(Expr::IsNull(Box::new(self.expr(inner, place)?.expr))), true),
            Ast::IsTrue(inner) | Ast::IsNotTrue(inner) | Ast::IsFalse(inner) | Ast::IsNotFalse(inner) => {
                let wanted = matches!(ast, Ast::IsTrue(_) | Ast::IsNotTrue(_));
                let inner = Box::new(self.truth(inner, place)?);
                let other = Box::new(Expr::Const(Value::Bool(wanted)));
                let is = boolean(Expr::Not(Box::new(Expr::Distinct(inner, other))));
                negated(is, matches!(ast, Ast::IsNotTrue(_) | Ast::IsNotFalse(_)))
            }
            Ast::IsUnknown(inner) => boolean(Expr::IsNull(Box::new(self.truth(inner, place)?))),
            Ast::IsNotUnknown(inner) => negated(boolean(Expr::IsNull(Box::new(self.truth(inner, place)?))), true),
            Ast::IsDistinctFrom(a, b) | Ast::IsNotDistinctFrom(a, b) => {
                let (a, b) = (self.expr(a, place)?, self.expr(b, place)?);
                let (a, b) = self.matched(a, b, "is distinct from", true)?;
                let distinct = boolean(Expr::Distinct(Box::new(a), Box::new(b)));
                negated(distinct, matches!(ast, Ast::IsNotDistinctFrom(..)))
            }
            Ast::Between {
                expr,
                negated: not,
                low,
                high,
            } => {
                let value = self.expr(expr, place)?;
                let low = self.compared(Compare::Ge, value.clone(), self.expr(low, place)?)?;
                let high = self.compared(Compare::Le, value, self.expr(high, place)?)?;
                negated(boolean(Expr::And(vec![low.expr, high.expr])), *not)
            }
            Ast::In {
                expr,
                target,
                negated: not,
                ..
            } => {
                let found = match target {
                    ast::InTarget::List(items) => {
                        let value = self.expr(expr, place)?;
                        let mut list = Vec::new();
                        let mut of = value.clone();
                        for item in items {
                            let item = self.expr(item, place)?;
                            let (value, item) = self.matched(of.clone(), item, "=", true)?;
                            of.expr = value;
                            list.push(item);
                        }
                        match list.len() {
                            1 => boolean(Expr::Compare(Compare::Eq, Box::new(of.expr), Box::new(list.remove(0)))),
                            _ => boolean(Expr::In(Box::new(of.expr), list)),
                        }
                    }
                    ast::InTarget::Subquery(query) => self.within(expr, query, place)?,
                    _ => return Err(unsupported("in unnest()")),
                };
                negated(found, *not)
            }
            Ast::Exists { subquery, negated: not } => {
                let bound = self.query(subquery, Some(place.scope), Use::Exists)?;
                let keys = bound.links.len();
                let mut parts = bound.links;
                let rest = bound.rest.map(|(test, outers)| {
                    parts.extend(outers);
                    test
                });
                let plan = match parts.is_empty() {
                    true => Plan::Limit(Box::new(bound.plan), Some(Expr::Const(Value::Int(1))), None),
                    false => bound.plan,
                };
                let sub = self.sub(plan, SubKind::Exists { keys, rest });
                negated(boolean(Expr::Sub(sub, parts)), *not)
            }
            Ast::Subquery(query) => {
                let bound = self.query(query, Some(place.scope), Use::Scalar)?;
                let [field] = &bound.fields[..] else {
                    return Err(fail(SYNTAX, "subquery must return only one column"));
                };
                let kind = field.kind;
                let sub = SubKind::Scalar {
                    first: bound.first,
                    empty: bound.empty,
                };
                Typed {
                    expr: Expr::Sub(self.sub(bound.plan, sub), bound.links),
                    kind,
                }
            }
            Ast::UnaryOp { op, expr } => {
                let inner = match op {
                    ast::UnaryOperator::Not => return Ok(boolean(Expr::Not(Box::new(self.truth(expr, place)?)))),
                    _ => self.expr(expr, place)?,
                };
                let inner = match inner.kind {
                    Type::Unknown => self.coerced(inner, Type::Float)?,
                    _ => self.settled(inner)?,
                };
                if !inner.kind.number() && inner.kind != Type::Interval {
                    return Err(fail(
                        NO_FUNCTION,
                        format!("operator does not exist: {op} {}", inner.kind.name()),
                    ));
                }
                match (op, inner) {
                    (ast::UnaryOperator::Plus, inner) => inner,
                    (
                        ast::UnaryOperator::Minus,
                        Typed {
                            expr: Expr::Const(Value::Int(int)),
                            kind,
                        },
                    ) if int != i64::MIN => constant(Value::Int(-int), kind),
                    // The least integer is written as the negative of one that does not fit.
                    (
                        ast::UnaryOperator::Minus,
                        Typed {
                            expr: Expr::Const(value @ Value::Scalar(_)),
                            ..
                        },
                    ) if value.text() == "9223372036854775808" => constant(Value::Int(i64::MIN), Type::Int),
                    (ast::UnaryOperator::Minus, inner) => Typed {
                        kind: inner.kind,
                        expr: Expr::Negate(Box::new(inner.expr)),
                    },
                    (op, _) => return Err(unsupported(format!("the operator {op}"))),
                }
            }
            Ast::BinaryOp { left, op, right } => self.binary(left, op, right, place)?,
            Ast::Like {
                negated: not,
                any: false,
                expr,
                pattern,
                escape_char,
            }
            | Ast::ILike {
                negated: not,
                any: false,
                expr,
                pattern,
                escape_char,
            } => {
                let escape = match escape_char.as_deref() {
                    None => Some('\\'),
                    Some(Ast::Value(value)) => match &value.value {
                        ast::Value::SingleQuotedString(text) => text.chars().next(),
                        other => return Err(unsupported(format!("escape {other}"))),
                    },
                    Some(other) => return Err(unsupported(format!("escape {other}"))),
                };
                let loose = matches!(ast, Ast::ILike { .. });
                let matches = self.matches(Pattern::Like, expr, pattern, escape, loose, place)?;
                negated(matches, *not)
            }
            Ast::AnyOp {
                left,
                compare_op,
                right,
                ..
            } => {
                if *compare_op != ast::BinaryOperator::Eq {
                    return Err(unsupported("any() with an operator other than ="));
                }
                let right = strip(right);
                if let Ast::Subquery(query) = right {
                    return self.within(left, query, place);
                }
                let value = self.expr(left, place)?;
                let list = self.expr(right, place)?;
                let of = match (value.kind, list.kind) {
                    (Type::Unknown, Type::List(of)) => *of,
                    (Type::Unknown | Type::Label, _) => Type::Text,
                    (kind, _) => kind,
                };
                let list = match list.kind {
                    Type::Unknown => self.coerced(list, of.list())?,
                    Type::List(_) => list,
                    other => return Err(fail(MISMATCH, format!("any() takes a list, not {}", other.name()))),
                };
                let value = self.coerced(value, of)?;
                boolean(Expr::OneOf(Box::new(value.expr), Box::new(list.expr)))
            }
            Ast::AllOp {
                left,
                compare_op: ast::BinaryOperator::NotEq,
                right,
            } => {
                let any = Ast::AnyOp {
                    left: left.clone(),
                    compare_op: ast::BinaryOperator::Eq,
                    right: right.clone(),
                    is_some: false,
                };
                negated(self.expr(&any, place)?, true)
            }
            Ast::Array(array) => {
                let items = self.list(&array.elem, place)?;
                let (items, kind) = self.branches(items, "ARRAY")?;
                if items.iter().any(|item| !item.fixed()) {
                    return Err(unsupported("an array of columns"));
                }
                // It is a list of constants once it is resolved, which `in` reads.
                let context = super::expr::Context {
                    params: Vec::new(),
                    found: Vec::new(),
                };
                let values = items
                    .iter()
                    .map(|item| match item.resolved(&context)? {
                        Expr::Const(value) => Ok(value),
                        _ => Err(unsupported("an array of parameters")),
                    })
                    .collect::<Result<Vec<_>>>()?;
                constant(Value::Array(values.into()), kind.list())
            }
            Ast::Cast { expr, data_type, .. } => {
                let inner = self.expr(expr, place)?;
                self.cast(inner, data_type)?
            }
            Ast::AtTimeZone { timestamp, time_zone } => {
                let Ast::Value(zone) = &**time_zone else {
                    return Err(unsupported("a time zone of an expression"));
                };
                let zone = match &zone.value {
                    ast::Value::SingleQuotedString(zone) => zone.to_uppercase(),
                    _ => String::new(),
                };
                if !matches!(zone.as_str(), "UTC" | "GMT" | "Z" | "ETC/UTC") {
                    return Err(unsupported("a time zone other than UTC"));
                }
                let inner = self.expr(timestamp, place)?;
                match inner.kind {
                    Type::Instant => Typed {
                        expr: Expr::Cast(Box::new(inner.expr), Type::Timestamp),
                        kind: Type::Timestamp,
                    },
                    _ => self.coerced(inner, Type::Instant)?,
                }
            }
            Ast::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let operand = operand
                    .as_deref()
                    .map(|operand| self.expr(operand, place))
                    .transpose()?;
                let mut tests = Vec::new();
                let mut branches = Vec::new();
                for when in conditions {
                    tests.push(match &operand {
                        Some(operand) => {
                            self.compared(Compare::Eq, operand.clone(), self.expr(&when.condition, place)?)?
                                .expr
                        }
                        None => self.truth(&when.condition, place)?,
                    });
                    branches.push(self.expr(&when.result, place)?);
                }
                branches.push(match else_result {
                    Some(otherwise) => self.expr(otherwise, place)?,
                    None => constant(Value::Null, Type::Unknown),
                });
                let (mut branches, kind) = self.branches(branches, "CASE")?;
                let otherwise = branches.pop().expect("an else is added above");
                Typed {
                    expr: Expr::Case(tests.into_iter().zip(branches).collect(), Box::new(otherwise)),
                    kind,
                }
            }
            Ast::Extract { field, expr, .. } => {
                let inner = self.expr(expr, place)?;
                let name = constant(value::text(field.to_string().to_lowercase()), Type::Text);
                self.called("date_part", vec![name, inner])?
            }
            Ast::Ceil { expr, .. } => self.called("ceil", vec![self.expr(expr, place)?])?,
            Ast::Floor { expr, .. } => self.called("floor", vec![self.expr(expr, place)?])?,
            Ast::Position { expr, r#in } => {
                self.called("strpos", vec![self.expr(r#in, place)?, self.expr(expr, place)?])?
            }
            Ast::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let start = match substring_from {
                    Some(from) => self.expr(from, place)?,
                    None => constant(Value::Int(1), Type::Int),
                };
                let mut arguments = vec![self.expr(expr, place)?, start];
                if let Some(count) = substring_for {
                    arguments.push(self.expr(count, place)?);
                }
                self.called("substring", arguments)?
            }
            Ast::Trim {
                trim_where,
                trim_what,
                expr,
                trim_characters,
            } => {
                let name = match trim_where {
                    Some(ast::TrimWhereField::Leading) => "ltrim",
                    Some(ast::TrimWhereField::Trailing) => "rtrim",
                    _ => "btrim",
                };
                let mut arguments = vec![self.expr(expr, place)?];
                let letters = trim_characters.as_ref().and_then(|letters| letters.first());
                if let Some(what) = trim_what.as_deref().or(letters) {
                    arguments.push(self.expr(what, place)?);
                }
                self.called(name, arguments)?
            }
            Ast::Function(function) => self.function(function, place)?,
            other => return Err(unsupported(format!("the expression {other}"))),
        })
    }

    fn sub(&self, plan: Plan, kind: SubKind) -> usize {
        let mut subs = self.subs.borrow_mut();
        subs.push(Sub { plan, kind });
        subs.len() - 1
    }

    /// `expr in (query)`.
    fn within(&self, expr: &Ast, query: &ast::Query, place: &Place<'_>) -> Result<Typed> {
        let value = self.expr(expr, place)?;
        let bound = self.query(query, Some(place.scope), Use::In)?;
        let [field] = &bound.fields[..] else {
            return Err(fail(SYNTAX, "subquery has too many columns"));
        };
        let found = Typed {
            expr: Expr::Column(0),
            kind: field.kind,
        };
        let labels = value.kind == Type::Label || field.kind == Type::Label;
        let (value, found) = self.matched(value, found, "=", !labels)?;
        let plan = match found {
            Expr::Column(_) => bound.plan,
            found => {
                let others = (1..=bound.links.len()).map(Expr::Column);
                Plan::Project(Box::new(bound.plan), std::iter::once(found).chain(others).collect())
            }
        };
        let mut parts = bound.links;
        parts.push(value);
        Ok(boolean(Expr::Sub(self.sub(plan, SubKind::In), parts)))
    }

    fn name(&self, table: Option<&str>, name: &str, place: &Place<'_>, bare: bool) -> Result<Typed> {
        if let Some(at) = place.scope.find(table, name)? {
            return Ok(place.scope.typed(at, false));
        }
        let known = |scope: &Scope, table: &str| {
            let mut columns = scope.columns.iter();
            columns.any(|column| column.table.as_deref().is_some_and(|known| means(table, known)))
        };
        let here = table.is_some_and(|table| known(place.scope, table));
        if let Some(outer) = place.outer.filter(|_| !here) {
            if let Some(at) = outer.find(table, name)? {
                return Ok(outer.typed(at, true));
            }
        }
        if bare {
            if matches!(name, "current_user" | "session_user" | "user") {
                return Ok(constant(value::text("hawk"), Type::Text));
            }
            if name.starts_with("current_") || name.starts_with("local") {
                if let Some(function) = function::find(name, 0) {
                    return self.built(function, Vec::new());
                }
            }
        }
        Err(match table {
            Some(table) if !here => fail(NO_TABLE, format!("missing FROM-clause entry for table \"{table}\"")),
            Some(table) => fail(NO_COLUMN, format!("column {table}.{name} does not exist")),
            None => fail(NO_COLUMN, format!("column \"{name}\" does not exist")),
        })
    }

    fn literal(&self, literal: &ast::Value) -> Result<Typed> {
        use ast::Value as V;
        Ok(match literal {
            V::Null => constant(Value::Null, Type::Unknown),
            V::Boolean(bool) => constant(Value::Bool(*bool), Type::Bool),
            V::Number(number, _) => match number.parse::<i64>() {
                Ok(int) => constant(Value::Int(int), Type::Int),
                Err(_) => constant(
                    value::cast(&value::text(number.as_str()), Type::Numeric)?,
                    Type::Numeric,
                ),
            },
            V::SingleQuotedString(text)
            | V::EscapedStringLiteral(text)
            | V::UnicodeStringLiteral(text)
            | V::NationalStringLiteral(text) => constant(value::text(text.as_str()), Type::Unknown),
            V::DollarQuotedString(text) => constant(value::text(text.value.as_str()), Type::Unknown),
            V::HexStringLiteral(digits) => {
                let read = value::cast(&value::text(format!("\\x{digits}")), Type::Bytes)?;
                constant(read, Type::Bytes)
            }
            V::Placeholder(name) => {
                let number: usize = name
                    .strip_prefix('$')
                    .and_then(|number| number.parse().ok())
                    .filter(|number| (1..=65_535).contains(number))
                    .ok_or_else(|| fail("42P02", format!("there is no parameter {name}")))?;
                let mut params = self.params.borrow_mut();
                if params.len() < number {
                    params.resize(number, Type::Unknown);
                }
                Typed {
                    expr: Expr::Param(number - 1),
                    kind: params[number - 1],
                }
            }
            other => return Err(unsupported(format!("the literal {other}"))),
        })
    }

    fn cast(&self, inner: Typed, to: &ast::DataType) -> Result<Typed> {
        use ast::DataType as D;
        let name = match to {
            D::Custom(name, _) => split(name)?.1,
            D::Regclass => "regclass".to_string(),
            _ => String::new(),
        };
        match name.as_str() {
            "regclass" | "regtype" | "regproc" | "regprocedure" | "regnamespace" | "regrole" | "oid" => {
                return self.registered(inner, &name)
            }
            _ => {}
        }
        let kind = type_of(to)?;
        let places = match to {
            D::Numeric(info) | D::Decimal(info) | D::Dec(info) => match info {
                ast::ExactNumberInfo::PrecisionAndScale(_, scale) => Some(*scale),
                ast::ExactNumberInfo::Precision(_) => Some(0),
                ast::ExactNumberInfo::None => None,
            },
            _ => None,
        };
        let length = match to {
            D::Varchar(Some(length)) | D::CharacterVarying(Some(length)) | D::Char(Some(length)) => match length {
                ast::CharacterLength::IntegerLength { length, .. } => Some(*length),
                ast::CharacterLength::Max => None,
            },
            _ => None,
        };
        let typed = match (&inner.expr, inner.kind) {
            (Expr::Param(_), Type::Unknown) => self.coerced(inner, kind)?,
            (Expr::Const(Value::Str(text)), Type::Unknown | Type::Text) if kind == Type::Interval => {
                value::interval(text)?;
                constant(Value::Str(text.clone()), Type::Interval)
            }
            (Expr::Const(value), Type::Unknown) => constant(value::cast(value, kind)?, kind),
            (_, from) if from == kind => inner,
            _ => Typed {
                expr: Expr::Cast(Box::new(self.settled(inner)?.expr), kind),
                kind,
            },
        };
        if let Some(places) = places {
            return self.called("round", vec![typed, constant(Value::Int(places), Type::Int)]);
        }
        if let Some(length) = length {
            return self.called("left", vec![typed, constant(Value::Int(length as i64), Type::Int)]);
        }
        Ok(typed)
    }

    /// A cast to one of the types by which a client of the catalog names a table, as
    /// `'orders'::regclass` does.
    fn registered(&self, inner: Typed, to: &str) -> Result<Typed> {
        self.fleeting.set(true);
        let names = |of: &str, column: &str| -> Vec<(Value<'static>, String)> {
            let Some(Relation::Rows(columns, rows)) = self.tables.find(Some("pg_catalog"), of) else {
                return Vec::new();
            };
            let at = |name: &str| columns.iter().position(|(known, _)| known == name).unwrap_or(0);
            let (oid, name) = (at("oid"), at(column));
            rows.iter()
                .map(|row| (row[oid].clone(), row[name].text().into_owned()))
                .collect()
        };
        let known = match to {
            "regclass" => names("pg_class", "relname"),
            "regtype" => names("pg_type", "oid")
                .into_iter()
                .map(|(oid, _)| {
                    let number = match oid {
                        Value::Int(number) => number,
                        _ => 0,
                    };
                    (oid, function::type_name(number).to_string())
                })
                .collect(),
            "regnamespace" => names("pg_namespace", "nspname"),
            _ => Vec::new(),
        };
        match &inner.expr {
            Expr::Const(Value::Str(text)) => {
                let name = text.rsplit('.').next().unwrap_or(text).trim_matches('"');
                if let Ok(number) = name.parse::<i64>() {
                    return Ok(constant(Value::Int(number), Type::Int));
                }
                match known.into_iter().find(|(_, known)| known == name) {
                    Some((oid, _)) => Ok(constant(oid, Type::Int)),
                    None => Err(fail(NO_TABLE, format!("relation \"{text}\" does not exist"))),
                }
            }
            _ if to == "oid" => Ok(inner),
            // A number shows as the name of what it is the number of.
            _ => {
                let of = inner.expr.clone();
                let whens = known
                    .into_iter()
                    .map(|(oid, name)| {
                        let test = Expr::Compare(Compare::Eq, Box::new(of.clone()), Box::new(Expr::Const(oid)));
                        (test, Expr::Const(value::text(name)))
                    })
                    .collect();
                let otherwise = Expr::Cast(Box::new(of), Type::Text);
                Ok(Typed {
                    expr: Expr::Case(whens, Box::new(otherwise)),
                    kind: Type::Text,
                })
            }
        }
    }

    fn matches(
        &self,
        pattern: Pattern,
        expr: &Ast,
        written: &Ast,
        escape: Option<char>,
        loose: bool,
        place: &Place<'_>,
    ) -> Result<Typed> {
        let side = |ast: &Ast| -> Result<Expr> {
            let typed = self.expr(ast, place)?;
            match typed.kind {
                Type::Text | Type::Label | Type::Unknown => Ok(self.coerced(typed, Type::Text)?.expr),
                other => Err(mismatch(other, "~~", Type::Text)),
            }
        };
        Ok(boolean(Expr::Matches(
            pattern,
            Box::new(side(expr)?),
            Box::new(side(written)?),
            escape,
            loose,
        )))
    }

    fn binary(&self, left: &Ast, op: &ast::BinaryOperator, right: &Ast, place: &Place<'_>) -> Result<Typed> {
        use ast::BinaryOperator as B;
        // `operator(pg_catalog.~)`, as psql writes an operator.
        let named;
        let op = match op {
            B::PGCustomBinaryOperator(parts) => {
                named = match parts.last().map(String::as_str) {
                    Some("~") => B::PGRegexMatch,
                    Some("!~") => B::PGRegexNotMatch,
                    Some("~*") => B::PGRegexIMatch,
                    Some("=") => B::Eq,
                    _ => return Err(unsupported(format!("the operator {op}"))),
                };
                &named
            }
            op => op,
        };
        let compare = match op {
            B::Eq => Some(Compare::Eq),
            B::NotEq => Some(Compare::Ne),
            B::Lt => Some(Compare::Lt),
            B::LtEq => Some(Compare::Le),
            B::Gt => Some(Compare::Gt),
            B::GtEq => Some(Compare::Ge),
            _ => None,
        };
        if let Some(compare) = compare {
            if let (Ast::Tuple(lefts), Ast::Tuple(rights)) = (strip(left), strip(right)) {
                if compare != Compare::Eq || lefts.len() != rights.len() {
                    return Err(unsupported("comparing rows other than for being equal"));
                }
                let tests = lefts.iter().zip(rights).map(|(a, b)| {
                    let (a, b) = (self.expr(a, place)?, self.expr(b, place)?);
                    Ok(self.compared(Compare::Eq, a, b)?.expr)
                });
                return Ok(boolean(Expr::And(tests.collect::<Result<_>>()?)));
            }
            return self.compared(compare, self.expr(left, place)?, self.expr(right, place)?);
        }
        match op {
            B::And | B::Or => {
                let (a, b) = (self.truth(left, place)?, self.truth(right, place)?);
                let mut parts = Vec::new();
                for side in [a, b] {
                    match (op, side) {
                        (B::And, Expr::And(more)) | (B::Or, Expr::Or(more)) => parts.extend(more),
                        (_, side) => parts.push(side),
                    }
                }
                Ok(boolean(if matches!(op, B::And) {
                    Expr::And(parts)
                } else {
                    Expr::Or(parts)
                }))
            }
            B::PGRegexMatch | B::PGRegexIMatch | B::PGRegexNotMatch | B::PGRegexNotIMatch => {
                let loose = matches!(op, B::PGRegexIMatch | B::PGRegexNotIMatch);
                let matches = self.matches(Pattern::Regex, left, right, None, loose, place)?;
                Ok(match op {
                    B::PGRegexNotMatch | B::PGRegexNotIMatch => boolean(Expr::Not(Box::new(matches.expr))),
                    _ => matches,
                })
            }
            B::PGLikeMatch | B::PGILikeMatch | B::PGNotLikeMatch | B::PGNotILikeMatch => {
                let loose = matches!(op, B::PGILikeMatch | B::PGNotILikeMatch);
                let matches = self.matches(Pattern::Like, left, right, Some('\\'), loose, place)?;
                Ok(match op {
                    B::PGNotLikeMatch | B::PGNotILikeMatch => boolean(Expr::Not(Box::new(matches.expr))),
                    _ => matches,
                })
            }
            B::StringConcat | B::Arrow | B::LongArrow => {
                let (a, b) = (self.expr(left, place)?, self.expr(right, place)?);
                let name = match op {
                    B::StringConcat => "||",
                    B::Arrow => "->",
                    _ => "->>",
                };
                let text = |typed: Typed| match typed.kind {
                    Type::Unknown => self.coerced(typed, Type::Text),
                    _ => Ok(typed),
                };
                self.called(name, vec![text(a)?, text(b)?])
            }
            B::PGExp => self.called("power", vec![self.expr(left, place)?, self.expr(right, place)?]),
            B::Modulo => {
                let (a, b) = (self.expr(left, place)?, self.expr(right, place)?);
                let kind = shared(a.kind, b.kind)
                    .filter(|kind| kind.number())
                    .ok_or_else(|| mismatch(a.kind, "%", b.kind))?;
                let (a, b) = (self.coerced(a, kind)?, self.coerced(b, kind)?);
                Ok(Typed {
                    expr: Expr::Remainder(Box::new(a.expr), Box::new(b.expr)),
                    kind,
                })
            }
            B::Plus | B::Minus | B::Multiply | B::Divide => {
                let op = match op {
                    B::Plus => Op::Add,
                    B::Minus => Op::Sub,
                    B::Multiply => Op::Mul,
                    _ => Op::Div,
                };
                self.arithmetic(op, self.expr(left, place)?, self.expr(right, place)?)
            }
            other => Err(unsupported(format!("the operator {other}"))),
        }
    }

    /// A call of the built-in function `name`.
    fn called(&self, name: &str, arguments: Vec<Typed>) -> Result<Typed> {
        // `round(x)` keeps a float, and with places it takes a numeric.
        match function::find(name, arguments.len()) {
            Some(function) => self.built(function, arguments),
            None => Err(fail(
                NO_FUNCTION,
                match function::known(name) {
                    true => format!("function {name}() does not take {} arguments", arguments.len()),
                    false => format!("function {name}() does not exist"),
                },
            )),
        }
    }

    fn built(&self, function: &'static function::Builtin, arguments: Vec<Typed>) -> Result<Typed> {
        let mut first = Type::Unknown;
        let mut second = Type::Unknown;
        let mut exprs = Vec::new();
        for (at, argument) in arguments.into_iter().enumerate() {
            let takes = function.takes[at.min(function.takes.len() - 1)];
            let argument = match takes {
                Takes::Is(Type::Text) if argument.kind != Type::Unknown => argument,
                Takes::Is(kind) => self.coerced(argument, kind).map_err(|_| {
                    fail(
                        NO_FUNCTION,
                        format!("argument {} of {}() is {}", at + 1, function.name, kind.name()),
                    )
                })?,
                Takes::Number if argument.kind == Type::Unknown => self.coerced(argument, Type::Float)?,
                Takes::Number if !argument.kind.number() => {
                    return Err(fail(
                        NO_FUNCTION,
                        format!("function {}({}) does not exist", function.name, argument.kind.name()),
                    ))
                }
                Takes::Moment if argument.kind == Type::Unknown => self.coerced(argument, Type::Timestamp)?,
                Takes::Any if argument.kind == Type::Unknown => self.coerced(argument, Type::Text)?,
                _ => self.settled(argument)?,
            };
            match at {
                0 => first = argument.kind,
                1 => second = argument.kind,
                _ => {}
            }
            exprs.push(argument.expr);
        }
        let kind = match function.gives {
            Gives::Is(kind) => kind,
            Gives::First => first,
            Gives::Real if first == Type::Float => Type::Float,
            Gives::Real => Type::Numeric,
            Gives::Truncated if second == Type::Timestamp => Type::Timestamp,
            Gives::Truncated => Type::Instant,
        };
        Ok(Typed {
            expr: Expr::Call(function, exprs),
            kind,
        })
    }

    fn function(&self, function: &ast::Function, place: &Place<'_>) -> Result<Typed> {
        let (_, name) = split(&function.name)?;
        let mut distinct = false;
        let mut star = false;
        let mut arguments = Vec::new();
        match &function.args {
            ast::FunctionArguments::None => {}
            ast::FunctionArguments::Subquery(_) => return Err(unsupported(format!("{name}(query)"))),
            ast::FunctionArguments::List(list) => {
                distinct = matches!(list.duplicate_treatment, Some(ast::DuplicateTreatment::Distinct));
                if !list.clauses.is_empty() {
                    return Err(unsupported(format!("order by and the like within {name}()")));
                }
                for argument in &list.args {
                    match argument {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(argument)) => arguments.push(argument),
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => star = true,
                        _ => return Err(unsupported(format!("this argument of {name}()"))),
                    }
                }
            }
        }
        if let Some(over) = &function.over {
            return self.windowed(function, &name, &arguments, distinct, over, place);
        }
        if star || aggregate_name(&name) {
            return self.aggregate(function, &name, &arguments, distinct, place);
        }
        match (name.as_str(), &arguments[..]) {
            ("coalesce", items) => {
                let (exprs, kind) = self.branches(self.list_of(items, place)?, "COALESCE")?;
                let mut exprs = exprs.into_iter().rev();
                let last = exprs.next().ok_or_else(|| fail(SYNTAX, "coalesce() needs a value"))?;
                let expr = exprs.fold(last, |rest, value| {
                    let held = Expr::Not(Box::new(Expr::IsNull(Box::new(value.clone()))));
                    Expr::Case(vec![(held, value)], Box::new(rest))
                });
                Ok(Typed { expr, kind })
            }
            ("nullif", [a, b]) => {
                let (a, b) = (self.expr(a, place)?, self.expr(b, place)?);
                let same = self.compared(Compare::Eq, a.clone(), b.clone())?;
                // It is of the type that the two were compared as.
                let a = match (a.kind.number() && b.kind.number(), shared(a.kind, b.kind)) {
                    (true, Some(kind)) => self.coerced(a, kind)?,
                    _ => a,
                };
                Ok(Typed {
                    expr: Expr::Case(vec![(same.expr, null())], Box::new(a.expr)),
                    kind: a.kind,
                })
            }
            ("greatest" | "least", items) => {
                let (exprs, kind) = self.branches(self.list_of(items, place)?, "GREATEST")?;
                let op = if name == "greatest" { Compare::Ge } else { Compare::Le };
                let mut exprs = exprs.into_iter();
                let first = exprs
                    .next()
                    .ok_or_else(|| fail(SYNTAX, format!("{name}() needs a value")))?;
                // A null is passed over, as PostgreSQL does.
                let expr = exprs.fold(first, |best, next| {
                    let better = Expr::Or(vec![
                        Expr::IsNull(Box::new(next.clone())),
                        Expr::Compare(op, Box::new(best.clone()), Box::new(next.clone())),
                    ]);
                    Expr::Case(vec![(better, best)], Box::new(next))
                });
                Ok(Typed { expr, kind })
            }
            ("current_database" | "current_catalog", []) => {
                Ok(constant(value::text(self.tables.database()), Type::Text))
            }
            ("current_user" | "session_user" | "user", []) => Ok(constant(value::text("hawk"), Type::Text)),
            ("current_setting", [setting, ..]) => {
                let setting = self.expr(setting, place)?;
                let Expr::Const(Value::Str(name)) = &setting.expr else {
                    return Err(unsupported("current_setting() of an expression"));
                };
                let shown = super::server::setting(&name.to_lowercase());
                Ok(constant(shown.map_or(Value::Null, value::text), Type::Text))
            }
            ("set_config", [_, value, ..]) => self.expr(value, place),
            (
                "pg_get_indexdef" | "pg_get_constraintdef" | "pg_get_viewdef" | "pg_get_triggerdef" | "pg_get_ruledef",
                [oid, rest @ ..],
            ) => {
                // The definitions are written beside the numbers they are of.
                let oid = self.expr(oid, place)?;
                let (of, column) = match name.as_str() {
                    // The number of a column asks for that alone, and 0 for the whole.
                    "pg_get_indexdef" if rest.first().is_none_or(|column| column.to_string() == "0") => {
                        ("pg_index", "indexdef")
                    }
                    "pg_get_constraintdef" => ("pg_constraint", "condef"),
                    _ => return Ok(constant(Value::Null, Type::Text)),
                };
                let Some(Relation::Rows(columns, rows)) = self.tables.find(Some("pg_catalog"), of) else {
                    return Ok(constant(Value::Null, Type::Text));
                };
                let at = |names: &[&str]| columns.iter().position(|(known, _)| names.contains(&known.as_str()));
                let (number, text) = (at(&["oid", "indexrelid"]), at(&[column]));
                let whens = rows
                    .iter()
                    .map(|row| {
                        let number = Expr::Const(row[number.unwrap_or(0)].clone());
                        let test = Expr::Compare(Compare::Eq, Box::new(oid.expr.clone()), Box::new(number));
                        (test, Expr::Const(row[text.unwrap_or(0)].clone()))
                    })
                    .collect();
                Ok(Typed {
                    expr: Expr::Case(whens, Box::new(null())),
                    kind: Type::Text,
                })
            }
            (name, items) => {
                let arguments = self.list_of(items, place)?;
                let first = arguments.first().map(|argument| argument.kind);
                match name {
                    // With two arguments PostgreSQL has these for a numeric alone.
                    "round" | "trunc" if arguments.len() == 2 && first == Some(Type::Float) => {
                        let mut arguments = arguments.into_iter();
                        let value = arguments.next().expect("there are two");
                        let value = Typed {
                            expr: Expr::Cast(Box::new(value.expr), Type::Numeric),
                            kind: Type::Numeric,
                        };
                        self.called(name, std::iter::once(value).chain(arguments).collect())
                    }
                    _ => self.called(name, arguments),
                }
            }
        }
    }

    fn list_of(&self, items: &[&Ast], place: &Place<'_>) -> Result<Vec<Typed>> {
        items.iter().map(|item| self.expr(item, place)).collect()
    }

    /// Adds `aggregate` to those of the query, and gives what stands for it.
    fn gathered(&self, aggregate: Aggregate, kind: Type, place: &Place<'_>) -> Result<Expr> {
        let Some(gathered) = place.aggregates else {
            return Err(fail(GROUPING, "aggregate functions are not allowed here"));
        };
        let mut gathered = gathered.borrow_mut();
        let written = format!("{aggregate:?}");
        let known = gathered.iter().position(|(known, _)| format!("{known:?}") == written);
        Ok(Expr::Aggregate(known.unwrap_or_else(|| {
            gathered.push((aggregate, kind));
            gathered.len() - 1
        })))
    }

    fn aggregate(
        &self,
        function: &ast::Function,
        name: &str,
        arguments: &[&Ast],
        distinct: bool,
        place: &Place<'_>,
    ) -> Result<Typed> {
        // An aggregate's own argument has no aggregate in it.
        let within = Place::of(place.scope, None);
        let mut arguments = self.list_of(arguments, &within)?;
        if let Some(filter) = &function.filter {
            // Only the rows that pass have a value.
            let test = self.truth(filter, &within)?;
            let one = || constant(Value::Int(1), Type::Int);
            let of = match arguments.is_empty() {
                true => one(),
                false => arguments.remove(0),
            };
            let of = Typed {
                expr: Expr::Case(vec![(test, of.expr)], Box::new(null())),
                kind: of.kind,
            };
            arguments.insert(0, of);
        }
        let mut gather = |kind: Kind, of: Option<Expr>, to: Type| self.gathered(Aggregate { kind, of }, to, place);
        if name.starts_with("percentile_") {
            let [order] = &function.within_group[..] else {
                return Err(fail(SYNTAX, format!("{name}() needs WITHIN GROUP (ORDER BY ...)")));
            };
            let fraction = arguments
                .pop()
                .ok_or_else(|| fail(SYNTAX, format!("{name}() needs a fraction")))?;
            let Expr::Const(fraction) = &fraction.expr else {
                return Err(unsupported("a fraction that is not a constant"));
            };
            let of = self.expr(&order.expr, &within)?;
            if name != "percentile_cont" || !of.kind.number() {
                return Err(unsupported("a percentile other than percentile_cont() of numbers"));
            }
            let mut fraction = value::float(fraction).unwrap_or(0.5);
            if direction(order).descending {
                fraction = 1.0 - fraction;
            }
            let expr = gather(Kind::Percentile(fraction), Some(of.expr), Type::Float)?;
            return Ok(Typed {
                expr,
                kind: Type::Float,
            });
        }
        let of = arguments.first().cloned();
        let of = match (name, of) {
            ("count", None) => {
                return Ok(Typed {
                    expr: gather(Kind::Count, None, Type::Int)?,
                    kind: Type::Int,
                })
            }
            (_, None) => return Err(fail(NO_FUNCTION, format!("function {name}() needs a value"))),
            (_, Some(of)) => of,
        };
        let of = match (name, of.kind) {
            ("count", Type::Unknown) => self.coerced(of, Type::Text)?,
            ("count" | "array_agg", _) => of,
            ("string_agg" | "min" | "max", Type::Unknown) => self.coerced(of, Type::Text)?,
            (_, Type::Unknown) => self.coerced(of, Type::Float)?,
            _ => of,
        };
        if distinct && !matches!(name, "count" | "min" | "max" | "bool_and" | "bool_or" | "every") {
            return Err(unsupported(format!("{name}(distinct ...)")));
        }
        let numbers = |of: &Typed| match of.kind.number() {
            true => Ok(()),
            false => Err(fail(
                NO_FUNCTION,
                format!("function {name}({}) does not exist", of.kind.name()),
            )),
        };
        let count = |gather: &mut dyn FnMut(Kind, Option<Expr>, Type) -> Result<Expr>, of: &Typed| {
            gather(Kind::Count, Some(of.expr.clone()), Type::Int)
        };
        Ok(match name {
            "count" => Typed {
                expr: gather(
                    if distinct { Kind::CountDistinct } else { Kind::Count },
                    Some(of.expr),
                    Type::Int,
                )?,
                kind: Type::Int,
            },
            "sum" => {
                if of.kind != Type::Interval {
                    numbers(&of)?;
                }
                let kind = if of.kind == Type::Int { Type::Numeric } else { of.kind };
                let counted = count(&mut gather, &of)?;
                let sum = gather(Kind::Sum, Some(of.expr), kind)?;
                Typed {
                    expr: unless_none(counted, sum),
                    kind,
                }
            }
            "avg" if of.kind == Type::Float => Typed {
                expr: gather(Kind::Avg, Some(of.expr), Type::Float)?,
                kind: Type::Float,
            },
            "avg" => {
                numbers(&of)?;
                let counted = count(&mut gather, &of)?;
                let sum = gather(Kind::Sum, Some(of.expr), Type::Numeric)?;
                let divide = function::find("/", 2).expect("it is there");
                Typed {
                    expr: unless_none(counted.clone(), Expr::Call(divide, vec![sum, counted])),
                    kind: Type::Numeric,
                }
            }
            "min" | "max" => {
                let of = match of.kind {
                    Type::Label => self.coerced(of, Type::Text)?,
                    _ => of,
                };
                let kind = of.kind;
                let aggregate = if name == "min" { Kind::Min } else { Kind::Max };
                Typed {
                    expr: gather(aggregate, Some(of.expr), kind)?,
                    kind,
                }
            }
            "stddev" | "stddev_samp" | "variance" | "var_samp" => {
                numbers(&of)?;
                let aggregate = if name.starts_with("std") {
                    Kind::Stddev
                } else {
                    Kind::Variance
                };
                Typed {
                    expr: gather(aggregate, Some(of.expr), Type::Float)?,
                    kind: Type::Float,
                }
            }
            "bool_and" | "every" | "bool_or" => {
                let of = self.coerced(of, Type::Bool)?;
                let aggregate = if name == "bool_or" { Kind::Any } else { Kind::All };
                boolean(gather(aggregate, Some(of.expr), Type::Bool)?)
            }
            "string_agg" => {
                let Some(Expr::Const(between)) = arguments.get(1).map(|between| &between.expr) else {
                    return Err(unsupported("string_agg() without a constant to put between"));
                };
                let between = value::shown(between);
                let counted = count(&mut gather, &of)?;
                let joined = gather(Kind::StringAgg(between.into()), Some(of.expr), Type::Text)?;
                Typed {
                    expr: unless_none(counted, joined),
                    kind: Type::Text,
                }
            }
            "array_agg" => {
                let kind = of.kind.list();
                let counted = count(&mut gather, &of)?;
                let list = gather(Kind::Collect, Some(of.expr), kind)?;
                Typed {
                    expr: unless_none(counted, list),
                    kind,
                }
            }
            _ => return Err(unsupported(format!("the aggregate {name}()"))),
        })
    }

    fn windowed(
        &self,
        function: &ast::Function,
        name: &str,
        arguments: &[&Ast],
        distinct: bool,
        over: &ast::WindowType,
        place: &Place<'_>,
    ) -> Result<Typed> {
        let Some(gathered) = place.windows else {
            return Err(fail("42P20", "window functions are not allowed here"));
        };
        if distinct || function.filter.is_some() {
            return Err(unsupported("distinct and filter in a window function"));
        }
        let spec = match over {
            ast::WindowType::WindowSpec(spec) => spec,
            ast::WindowType::NamedWindow(name) => named_window(name, place.named)?,
        };
        let base = match &spec.window_name {
            Some(name) => Some(named_window(name, place.named)?),
            None => None,
        };
        let within = Place {
            windows: None,
            ..*place
        };
        let mut by = Vec::new();
        for item in base
            .iter()
            .flat_map(|base| &base.partition_by)
            .chain(&spec.partition_by)
        {
            by.push(self.expr(item, &within)?.expr);
        }
        let mut order = Vec::new();
        for item in base.iter().flat_map(|base| &base.order_by).chain(&spec.order_by) {
            order.push((self.expr(&item.expr, &within)?.expr, direction(item)));
        }
        let mut items = self.list_of(arguments, &within)?;
        let whole = |typed: Option<&Typed>, default: i64| match typed.map(|typed| &typed.expr) {
            None => Ok(default),
            Some(Expr::Const(Value::Int(count))) => Ok(*count),
            Some(_) => Err(unsupported(format!("a number in {name}() that is not a constant"))),
        };
        let mut default = Value::Null;
        let first = items.first().map_or(Type::Unknown, |item| item.kind);
        let (function, kind, reads) = match name {
            "row_number" => (Over::RowNumber, Type::Int, false),
            "rank" => (Over::Rank, Type::Int, false),
            "dense_rank" => (Over::DenseRank, Type::Int, false),
            "percent_rank" => (Over::PercentRank, Type::Float, false),
            "cume_dist" => (Over::CumeDist, Type::Float, false),
            "ntile" => (Over::Ntile(whole(items.first(), 1)?.max(1) as usize), Type::Int, false),
            "lag" | "lead" => {
                let by = whole(items.get(1), 1)?;
                if let Some(otherwise) = items.get(2).cloned() {
                    default = match self.coerced(otherwise, first)?.expr {
                        Expr::Const(value) => value,
                        _ => return Err(unsupported(format!("a default of {name}() that is not a constant"))),
                    };
                }
                let by = usize::try_from(by).map_err(|_| unsupported("a negative distance"))?;
                let function = if name == "lag" { Over::Lag(by) } else { Over::Lead(by) };
                (function, first, true)
            }
            "first_value" => (Over::Nth(1), first, true),
            "last_value" => (Over::LastValue, first, true),
            "nth_value" => (Over::Nth(whole(items.get(1), 1)?.max(1) as usize), first, true),
            "count" => (Over::Aggregate(Kind::Count), Type::Int, !items.is_empty()),
            "sum" => {
                let kind = if first == Type::Int { Type::Numeric } else { first };
                (Over::Aggregate(Kind::Sum), kind, true)
            }
            "avg" => (Over::Aggregate(Kind::Avg), Type::Float, true),
            "min" => (Over::Aggregate(Kind::Min), first, true),
            "max" => (Over::Aggregate(Kind::Max), first, true),
            other => return Err(unsupported(format!("the window function {other}()"))),
        };
        if matches!(name, "sum" | "avg") && !first.number() {
            return Err(fail(
                NO_FUNCTION,
                format!("function {name}({}) does not exist", first.name()),
            ));
        }
        let of = match (reads, items.is_empty()) {
            (false, _) => None,
            (true, true) => return Err(fail(NO_FUNCTION, format!("function {name}() needs a value"))),
            (true, false) => Some(items.remove(0)),
        };
        let of = match (name, of) {
            // A window's average is a float, whatever it is of.
            ("avg", Some(of)) if of.kind != Type::Float => Some(Expr::Cast(Box::new(of.expr), Type::Float)),
            (_, of) => of.map(|of| of.expr),
        };
        let (unit, start, end) = match spec
            .window_frame
            .as_ref()
            .or(base.and_then(|base| base.window_frame.as_ref()))
        {
            // Without a frame it is everything up to the row and its peers, or without an
            // order the whole partition.
            None if order.is_empty() => (Unit::Rows, None, None),
            None => (Unit::Groups, None, Some(0)),
            Some(frame) => {
                let unit = match frame.units {
                    ast::WindowFrameUnits::Rows => Unit::Rows,
                    ast::WindowFrameUnits::Groups => Unit::Groups,
                    ast::WindowFrameUnits::Range => Unit::Range,
                };
                let end = frame.end_bound.as_ref().unwrap_or(&ast::WindowFrameBound::CurrentRow);
                let peers = |bound: &ast::WindowFrameBound| {
                    matches!(
                        bound,
                        ast::WindowFrameBound::CurrentRow
                            | ast::WindowFrameBound::Preceding(None)
                            | ast::WindowFrameBound::Following(None)
                    )
                };
                let unit = match unit {
                    Unit::Range if peers(&frame.start_bound) && peers(end) => Unit::Groups,
                    unit => unit,
                };
                (unit, self.bound(&frame.start_bound, unit)?, self.bound(end, unit)?)
            }
        };
        let windowed = Windowed {
            function,
            of,
            by,
            order,
            unit,
            start,
            end,
            default,
        };
        let mut gathered = gathered.borrow_mut();
        let mut expr = Expr::Windowed(gathered.len());
        if name == "sum" {
            let count = Windowed {
                function: Over::Aggregate(Kind::Count),
                ..windowed.clone()
            };
            expr = unless_none(Expr::Windowed(gathered.len() + 1), expr);
            gathered.extend([(windowed, kind), (count, Type::Int)]);
        } else {
            gathered.push((windowed, kind));
        }
        Ok(Typed { expr, kind })
    }

    /// An end of a frame as an offset, or `None` for the end of the partition.
    fn bound(&self, bound: &ast::WindowFrameBound, unit: Unit) -> Result<Option<i64>> {
        let (count, sign) = match bound {
            ast::WindowFrameBound::CurrentRow => return Ok(Some(0)),
            ast::WindowFrameBound::Preceding(None) | ast::WindowFrameBound::Following(None) => return Ok(None),
            ast::WindowFrameBound::Preceding(Some(count)) => (count, -1),
            ast::WindowFrameBound::Following(Some(count)) => (count, 1),
        };
        let nowhere = Scope::default();
        let count = self.expr(count, &Place::of(&nowhere, None))?;
        Ok(Some(match (&count.expr, unit) {
            (Expr::Const(Value::Int(count)), Unit::Rows | Unit::Groups) => sign * count,
            (Expr::Const(Value::Str(text)), Unit::Range) if count.kind == Type::Interval => {
                let Interval { months: 0, length } = value::interval(text)? else {
                    return Err(unsupported("a frame of months"));
                };
                sign * (length.as_secs_f64() * RANGE_SCALE) as i64
            }
            (Expr::Const(count), Unit::Range) => {
                let count = value::float(count).ok_or_else(|| unsupported("this end of a frame"))?;
                sign * (count * RANGE_SCALE) as i64
            }
            _ => return Err(unsupported("an end of a frame that is not a constant")),
        }))
    }
}

impl Column {
    fn plain(name: &str, kind: Type) -> Column {
        Column {
            table: None,
            name: name.to_string(),
            kind,
            foreign: false,
            nullable: true,
            hidden: false,
            of: usize::MAX,
            key: false,
        }
    }
}

impl Bound {
    fn plain(plan: Plan, fields: Vec<Field>) -> Bound {
        Bound {
            plan,
            fields,
            links: Vec::new(),
            rest: None,
            empty: null(),
            first: false,
        }
    }
}

impl Windowed {
    /// Replaces each expression of the column with what `f` gives for it.
    fn each(&mut self, f: &mut dyn FnMut(&Expr) -> Result<Expr>) -> Result<()> {
        if let Some(of) = &mut self.of {
            *of = f(of)?;
        }
        for by in &mut self.by {
            *by = f(by)?;
        }
        for (key, _) in &mut self.order {
            *key = f(key)?;
        }
        Ok(())
    }
}

fn named_window<'w>(name: &ast::Ident, named: &'w [ast::NamedWindowDefinition]) -> Result<&'w ast::WindowSpec> {
    let found = named.iter().find(|window| folded(&window.0) == folded(name));
    match found.map(|window| &window.1) {
        Some(ast::NamedWindowExpr::WindowSpec(spec)) => Ok(spec),
        Some(ast::NamedWindowExpr::NamedWindow(other)) => named_window(other, named),
        None => Err(fail("42704", format!("window \"{name}\" does not exist"))),
    }
}

/// `value`, an aggregate that hawk gives 0 or empty text for where there are no values, as
/// null there, which `count` tells.
fn unless_none(count: Expr, value: Expr) -> Expr {
    let none = Expr::Compare(Compare::Eq, Box::new(count), Box::new(Expr::Const(Value::Int(0))));
    Expr::Case(vec![(none, null())], Box::new(value))
}

/// Whether `error` is about what hawk does not know, as against what is wrong.
fn unknown(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<SqlError>(), Some(error) if [UNSUPPORTED, NO_FUNCTION, NO_COLUMN, NO_TABLE].contains(&error.code))
}

fn strip(ast: &Ast) -> &Ast {
    match ast {
        Ast::Nested(inner) => strip(inner),
        other => other,
    }
}

fn named(scope: &Scope) -> Vec<Field> {
    let columns = scope.columns.iter();
    columns
        .map(|column| Field {
            name: column.name.clone(),
            kind: column.kind,
        })
        .collect()
}

/// Whether `columns` are the first `width` of the rows under them, as they are where the
/// columns that only a sort needed are cut off.
fn trims(columns: &[Expr], width: usize) -> bool {
    columns.len() == width
        && columns
            .iter()
            .enumerate()
            .all(|(at, column)| matches!(column, Expr::Column(from) if *from == at))
}

fn direction(item: &ast::OrderByExpr) -> Direction {
    let descending = matches!(item.options.sort, Some(ast::OrderBySort::Desc));
    Direction {
        descending,
        // A null counts as larger than any value.
        nulls_first: item.options.nulls_first.unwrap_or(descending),
    }
}

/// The name of a column without `as`.
fn name_of(ast: &Ast) -> String {
    let last = |name: &ast::ObjectName| split(name).map_or_else(|_| "?column?".to_string(), |(_, name)| name);
    match ast {
        Ast::Identifier(ident) => folded(ident),
        Ast::CompoundIdentifier(parts) => parts.last().map(folded).unwrap_or_default(),
        Ast::Nested(inner) | Ast::Collate { expr: inner, .. } => name_of(inner),
        Ast::Function(function) => last(&function.name),
        Ast::Cast { expr, data_type, .. } => match name_of(expr) {
            name if name == "?column?" => type_of(data_type).map_or(name, |kind| match kind {
                Type::Int if matches!(data_type, ast::DataType::Int(_) | ast::DataType::Integer(_)) => {
                    "int4".to_string()
                }
                Type::Int => "int8".to_string(),
                Type::Float => "float8".to_string(),
                Type::Bool => "bool".to_string(),
                Type::Timestamp => "timestamp".to_string(),
                Type::Instant => "timestamptz".to_string(),
                kind => kind.name().to_string(),
            }),
            name => name,
        },
        Ast::Case { .. } => "case".to_string(),
        Ast::Extract { .. } => "extract".to_string(),
        Ast::Exists { .. } => "exists".to_string(),
        Ast::Ceil { .. } => "ceil".to_string(),
        Ast::Floor { .. } => "floor".to_string(),
        Ast::Substring { .. } => "substring".to_string(),
        Ast::Position { .. } => "position".to_string(),
        Ast::Trim { .. } => "btrim".to_string(),
        Ast::Subquery(query) => match &*query.body {
            SetExpr::Select(select) => match &select.projection[..] {
                [ast::SelectItem::UnnamedExpr(ast)] => name_of(ast),
                [ast::SelectItem::ExprWithAlias { alias, .. }] => folded(alias),
                _ => "?column?".to_string(),
            },
            _ => "?column?".to_string(),
        },
        _ => "?column?".to_string(),
    }
}

fn type_of(to: &ast::DataType) -> Result<Type> {
    use ast::DataType as D;
    Ok(match to {
        D::Character(_)
        | D::Char(_)
        | D::CharacterVarying(_)
        | D::CharVarying(_)
        | D::Varchar(_)
        | D::Text
        | D::String(_) => Type::Text,
        D::Numeric(_) | D::Decimal(_) | D::Dec(_) => Type::Numeric,
        D::SmallInt(_) | D::Int2(_) | D::Int(_) | D::Int4(_) | D::Int8(_) | D::Integer(_) | D::BigInt(_) => Type::Int,
        D::Float(_) | D::Real | D::Float4 | D::Float8 | D::Double(_) | D::DoublePrecision => Type::Float,
        D::Bool | D::Boolean => Type::Bool,
        D::Date => Type::Date,
        D::Time(..) => Type::Time,
        D::Timestamp(_, ast::TimezoneInfo::None | ast::TimezoneInfo::WithoutTimeZone) | D::Datetime(_) => {
            Type::Timestamp
        }
        D::Timestamp(..) => Type::Instant,
        D::Interval { .. } => Type::Interval,
        D::Uuid => Type::Uuid,
        D::Bytea => Type::Bytes,
        D::JSON | D::JSONB => Type::Json,
        D::Array(
            ast::ArrayElemTypeDef::AngleBracket(of)
            | ast::ArrayElemTypeDef::SquareBracket(of, _)
            | ast::ArrayElemTypeDef::Parenthesis(of),
        ) => type_of(of)?.list(),
        D::Custom(name, _) => match split(name)?.1.as_str() {
            "text" | "varchar" | "name" | "bpchar" | "citext" | "char" => Type::Text,
            "bool" => Type::Bool,
            "int2" | "int4" | "int8" => Type::Int,
            "float4" | "float8" => Type::Float,
            "numeric" => Type::Numeric,
            "date" => Type::Date,
            "time" => Type::Time,
            "timestamp" => Type::Timestamp,
            "timestamptz" => Type::Instant,
            "interval" => Type::Interval,
            "uuid" => Type::Uuid,
            "bytea" => Type::Bytes,
            "json" | "jsonb" => Type::Json,
            other => return Err(fail("42704", format!("type \"{other}\" does not exist"))),
        },
        other => return Err(unsupported(format!("the type {other}"))),
    })
}

fn aggregate_name(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "stddev"
            | "stddev_samp"
            | "variance"
            | "var_samp"
            | "bool_and"
            | "bool_or"
            | "every"
            | "string_agg"
            | "array_agg"
            | "percentile_cont"
            | "percentile_disc"
            | "json_agg"
            | "jsonb_agg"
    )
}

/// `expr` with each part that `f` gives something for replaced by it.
fn replaced(expr: &Expr, f: &dyn Fn(&Expr) -> Option<Expr>) -> Expr {
    match f(expr) {
        Some(other) => other,
        None => expr
            .mapped(&mut |part| Ok(replaced(part, f)))
            .expect("replacing parts does not fail"),
    }
}

fn outers_of(expr: &Expr, outers: &mut Vec<usize>) {
    let found = RefCell::new(Vec::new());
    expr.any(&|part| {
        if let Expr::Outer(at) = part {
            found.borrow_mut().push(*at);
        }
        false
    });
    for at in found.into_inner() {
        if !outers.contains(&at) {
            outers.push(at);
        }
    }
}

/// `expr` over the rows of a group, whose first columns are `keys`. `left` decides about
/// a column that is not part of a key, and may add one.
fn over(
    expr: &Expr,
    keys: &mut Vec<Expr>,
    left: &mut dyn FnMut(usize, &mut Vec<Expr>) -> Result<Expr>,
) -> Result<Expr> {
    if !matches!(expr, Expr::Const(_) | Expr::Aggregate(_)) {
        let written = same(expr);
        if let Some(at) = keys.iter().position(|key| same(key) == written) {
            return Ok(Expr::Column(at));
        }
    }
    match expr {
        Expr::Column(at) => left(*at, keys),
        _ => expr.mapped(&mut |part| over(part, keys, left)),
    }
}

/// What the column `expr` of a group is where there are no rows.
fn emptied(expr: &Expr, aggregates: &[(Aggregate, Type)]) -> Result<Expr> {
    Ok(replaced(expr, &|part| match part {
        Expr::Aggregate(number) => Some(Expr::Const(match aggregates[*number].0.kind {
            Kind::Count | Kind::CountDistinct => Value::Int(0),
            _ => Value::Null,
        })),
        Expr::Column(_) => Some(null()),
        _ => None,
    }))
}

/// The tests of `tests`, and those that follow from them: where `a = 5` and `a = b`, also
/// `b = 5`, by which an index on `b` can be used.
fn implied(mut tests: Vec<Expr>) -> Vec<Expr> {
    let mut known: HashMap<usize, Expr> = HashMap::new();
    let mut pairs = Vec::new();
    for test in &tests {
        if let Expr::Compare(Compare::Eq, a, b) = test {
            match (&**a, &**b) {
                (Expr::Column(a), Expr::Column(b)) => pairs.push((*a, *b)),
                (Expr::Column(at), other) | (other, Expr::Column(at)) if other.fixed() => {
                    known.insert(*at, other.clone());
                }
                _ => {}
            }
        }
    }
    loop {
        let mut added = false;
        for (a, b) in &pairs {
            for (from, to) in [(a, b), (b, a)] {
                if let (Some(value), false) = (known.get(from).cloned(), known.contains_key(to)) {
                    tests.push(Expr::Compare(
                        Compare::Eq,
                        Box::new(Expr::Column(*to)),
                        Box::new(value.clone()),
                    ));
                    known.insert(*to, value);
                    added = true;
                }
            }
        }
        if !added {
            return tests;
        }
    }
}

/// The test of the columns `within` that follows from an `or` of tests of others too, e.g.
/// `a = 1 or a = 2` from `(a = 1 and b = 3) or (a = 2 and b = 4)`. It leaves out rows before
/// a join that the `or` would after it.
fn narrowed(test: &Expr, within: &dyn Fn(usize) -> bool) -> Option<Expr> {
    let Expr::Or(branches) = test else {
        return None;
    };
    let reads = |test: &Expr| {
        let mut columns = Vec::new();
        test.columns(&mut columns);
        columns
    };
    if reads(test).into_iter().all(within) {
        return None;
    }
    let own = |branch: &Expr| {
        let mut tests = branch.clone().conjuncts();
        tests.retain(|test| {
            let columns = reads(test);
            let sub = test.any(&|part| matches!(part, Expr::Sub(..)));
            !sub && !columns.is_empty() && columns.into_iter().all(within)
        });
        Expr::joined(tests)
    };
    Some(Expr::Or(branches.iter().map(own).collect::<Option<_>>()?))
}

/// Joins `units`, each of which has its first column at the place given with it, by the
/// equalities among `tests`. The columns of the result are in the order of their places.
fn joined(units: Vec<(Plan, usize)>, tests: Vec<Expr>, width: usize) -> Plan {
    joined_from(units, tests, 0, width)
}

/// `joined()` of units whose places start at `start`.
fn joined_from(units: Vec<(Plan, usize)>, tests: Vec<Expr>, start: usize, end: usize) -> Plan {
    let mut tests: Vec<Option<Expr>> = implied(tests).into_iter().map(Some).collect();
    let mut units: Vec<Option<(Plan, usize, usize)>> = units
        .into_iter()
        .map(|(plan, at)| {
            let width = plan.width();
            Some((plan, at, width))
        })
        .collect();
    if units.len() > 1 {
        for (_, at, width) in units.iter().flatten() {
            let within = |column: usize| (*at..*at + *width).contains(&column);
            let found: Vec<_> = tests
                .iter()
                .flatten()
                .filter_map(|test| narrowed(test, &within))
                .collect();
            tests.extend(found.into_iter().map(Some));
        }
    }
    // A sub paired by more than one value costs more than a join does, so it is tested once
    // the joins have left out what they do.
    let alone = units.len() < 2;
    let late = |test: &Expr| !alone && test.any(&|part| matches!(part, Expr::Sub(_, parts) if parts.len() > 1));
    // Each test that reads one unit is made before that is joined.
    let reads = |test: &Expr| {
        let mut columns = Vec::new();
        test.columns(&mut columns);
        columns
    };
    for unit in units.iter_mut().flatten() {
        let (at, width) = (unit.1, unit.2);
        let mut own = Vec::new();
        for test in &mut tests {
            let within = test.as_ref().filter(|test| !late(test)).is_some_and(|test| {
                let columns = reads(test);
                !columns.is_empty() && columns.iter().all(|column| (at..at + width).contains(column))
            });
            if within {
                own.extend(test.take().map(|test| test.moved(&|column| column - at)));
            }
        }
        if let Some(test) = Expr::joined(own) {
            let plan = std::mem::replace(&mut unit.0, Plan::Values(Vec::new()));
            unit.0 = filtered(plan, test);
        }
    }
    let Some(Some((mut plan, at, size))) = units.first_mut().map(Option::take) else {
        // Without a table there is one row, of no columns.
        let plan = Plan::Values(vec![Vec::new()]);
        return match Expr::joined(tests.into_iter().flatten().collect()) {
            Some(test) => Plan::Filter(Box::new(plan), test),
            None => plan,
        };
    };
    // The place of each column of `plan`.
    let mut placed: Vec<usize> = (at..at + size).collect();
    while units.iter().any(Option::is_some) {
        // The next unit that an equality joins to those before it, or else the next.
        let link = |test: &Expr, at: usize, width: usize| -> Option<(Expr, Expr)> {
            let Expr::Compare(Compare::Eq, a, b) = test else {
                return None;
            };
            let of = |side: &Expr| {
                let columns = reads(side);
                let here = !columns.is_empty() && columns.iter().all(|column| (at..at + width).contains(column));
                let there = !columns.is_empty() && columns.iter().all(|column| placed.contains(column));
                (here, there)
            };
            match (of(a), of(b)) {
                ((true, _), (_, true)) => Some(((**b).clone(), (**a).clone())),
                ((_, true), (true, _)) => Some(((**a).clone(), (**b).clone())),
                _ => None,
            }
        };
        let linked = units.iter().position(|unit| {
            let Some((_, at, width)) = unit else { return false };
            tests.iter().flatten().any(|test| link(test, *at, *width).is_some())
        });
        let next = linked
            .or_else(|| units.iter().position(Option::is_some))
            .expect("there is one");
        let (right, at, width) = units[next].take().expect("it is there");
        let place = |column: usize| placed.iter().position(|known| *known == column).expect("it is placed");
        let mut on = Vec::new();
        for test in &mut tests {
            if let Some((left, right)) = test.as_ref().and_then(|test| link(test, at, width)) {
                on.push((left.moved(&place), right.moved(&|column| column - at)));
                *test = None;
            }
        }
        plan = Plan::Join {
            left: Box::new(plan),
            right: Box::new(right),
            kind: if on.is_empty() {
                JoinKind::Cross
            } else {
                JoinKind::Inner
            },
            on,
            rest: None,
        };
        placed.extend(at..at + width);
        // What can be tested now is, so that no more pairs are kept than have to be.
        let mut now = Vec::new();
        for test in &mut tests {
            if test
                .as_ref()
                .is_some_and(|test| !late(test) && reads(test).iter().all(|column| placed.contains(column)))
            {
                now.extend(test.take());
            }
        }
        if let Some(test) = Expr::joined(now) {
            let place = |column: usize| placed.iter().position(|known| *known == column).expect("it is placed");
            plan = Plan::Filter(Box::new(plan), test.moved(&place));
        }
    }
    let order: Vec<usize> = (start..end)
        .map(|column| placed.iter().position(|known| *known == column).expect("it is placed"))
        .collect();
    if !order.iter().enumerate().all(|(at, from)| at == *from) {
        plan = Plan::Project(Box::new(plan), order.into_iter().map(Expr::Column).collect());
    }
    match Expr::joined(tests.into_iter().flatten().collect()) {
        Some(test) => Plan::Filter(Box::new(plan), test.moved(&|column| column - start)),
        None => plan,
    }
}

/// `plan` with only the rows that pass `test`, which is made as early as it can be.
fn filtered(plan: Plan, test: Expr) -> Plan {
    match plan {
        Plan::Join {
            left,
            right,
            kind,
            on,
            rest,
        } if matches!(kind, JoinKind::Left | JoinKind::Right) => {
            // A test of the side whose rows are all kept can be made before the join.
            let width = left.width();
            let (before, after): (Vec<_>, Vec<_>) = test.conjuncts().into_iter().partition(|test| {
                let mut columns = Vec::new();
                test.columns(&mut columns);
                !columns.is_empty() && columns.iter().all(|at| (*at < width) == (kind == JoinKind::Left))
            });
            let (mut left, mut right) = (left, right);
            if let Some(before) = Expr::joined(before) {
                match kind {
                    JoinKind::Left => left = Box::new(filtered(*left, before)),
                    _ => right = Box::new(filtered(*right, before.moved(&|at| at - width))),
                }
            }
            let joined = Plan::Join {
                left,
                right,
                kind,
                on,
                rest,
            };
            match Expr::joined(after) {
                Some(after) => Plan::Filter(Box::new(joined), after),
                None => joined,
            }
        }
        Plan::Filter(input, first) => {
            let mut tests = first.conjuncts();
            tests.extend(test.conjuncts());
            filtered(*input, Expr::joined(tests).expect("there are two"))
        }
        // A subquery's own columns are tested before they are worked out, where they are
        // columns of what is under it.
        Plan::Project(input, columns) if columns.iter().all(|column| matches!(column, Expr::Column(_))) => {
            let test = test.moved(&|at| match &columns[at] {
                Expr::Column(from) => *from,
                _ => at,
            });
            Plan::Project(Box::new(filtered(*input, test)), columns)
        }
        plan => Plan::Filter(Box::new(plan), test),
    }
}

/// Joins two sides, of which `on` tests the pairs, and a row of the side that is kept
/// with no pair has nulls for the other.
fn outer_join(left: Plan, right: Plan, kind: JoinKind, on: Vec<Expr>, start: usize, middle: usize) -> Plan {
    let (mut keys, mut rest) = (Vec::new(), Vec::new());
    let (mut lefts, mut rights) = (Vec::new(), Vec::new());
    for test in on {
        let mut columns = Vec::new();
        test.columns(&mut columns);
        let side = |expr: &Expr| {
            let mut columns = Vec::new();
            expr.columns(&mut columns);
            (
                !columns.is_empty() && columns.iter().all(|at| *at < middle),
                !columns.is_empty() && columns.iter().all(|at| *at >= middle),
            )
        };
        if let Expr::Compare(Compare::Eq, a, b) = &test {
            match (side(a), side(b)) {
                ((true, _), (_, true)) => {
                    keys.push((a.moved(&|at| at - start), b.moved(&|at| at - middle)));
                    continue;
                }
                ((_, true), (true, _)) => {
                    keys.push((b.moved(&|at| at - start), a.moved(&|at| at - middle)));
                    continue;
                }
                _ => {}
            }
        }
        // A row of the side that is not kept is as good as gone if it fails a test of its
        // own.
        match side(&test) {
            (_, true) if kind == JoinKind::Left => rights.push(test.moved(&|at| at - middle)),
            (true, _) if kind == JoinKind::Right => lefts.push(test.moved(&|at| at - start)),
            _ => rest.push(test.moved(&|at| at - start)),
        }
    }
    let narrowed = |plan: Plan, tests: Vec<Expr>| match Expr::joined(tests) {
        Some(test) => filtered(plan, test),
        None => plan,
    };
    Plan::Join {
        left: Box::new(narrowed(left, lefts)),
        right: Box::new(narrowed(right, rights)),
        kind,
        on: keys,
        rest: Expr::joined(rest),
    }
}

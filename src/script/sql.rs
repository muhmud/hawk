//! `serve("postgres://:5432"):store("shop", shop)`: runs the SQL of clients on the nodes
//! of `plan`, on the program's thread or on one of `reading`. `sql::bind` gives the plans, and
//! `sql::server` is the network side.
//!
//! Glossary:
//!   lowered   a plan as nodes, with the place of each of its columns in their rows
//!   place     the name, the position and the kind of a column in the rows of a node. A
//!             column that nothing reads has none
//!   point     a query or a write of the one row whose whole key its `where` gives, which
//!             is read without nodes
//!   part      the messages of a batch that are one transaction: up to a `commit` or a
//!             `rollback`, or to the end of the batch
//!   block     what `begin` opens, which may outlast its batch and can then only read
//!
//! NOTE: `serve::run()` sends a reply once its commits are synced, and confirmed if the
//! store asks for that, so nothing here waits for either.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use mlua::{AnyUserData, Table as LuaOptions, Value as LuaValue};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

use super::code::{Closure, Code};
use super::model::{Limits, Watch, CANCELLED};
use super::plan::{Frame, Generator, Node, SelectColumn, SelectExpr, Session};
use super::store::{Fitting, LuaStore, LuaTable};
use crate::blocks::Blocks;
use crate::format::{Format, Look, Source};
use crate::group::{Kind, Sets};
use crate::io::Output;
use crate::native;
use crate::pair::JoinKind;
use crate::readers::Shown;
use crate::record::{Record, Row};
use crate::scalar::Op;
use crate::sql::bind::{self, Action, Conflict, Plan, Relation, Statement, Sub, SubKind, Tables};
use crate::sql::catalog::{self, Described};
use crate::sql::connection::{lock, Block, Connection, Portal, Rows, Text};
use crate::sql::expr::{self, Compare, Context, Expr, Found, Known, Numbers};
use crate::sql::server::{Batch, Ending, Mark, Message, Reply, Shape};
use crate::sql::{self, fail, value, SqlError, Type, OUT_OF_RANGE, SYNTAX, UNSUPPORTED};
use crate::store::plan::{Choice, Plan as Way};
use crate::store::{self, Put, Store};
use crate::value::Value;
use crate::window::{Exclude, Function};
use crate::wire::server::Token;

/// A server of SQL.
pub(super) struct Serving {
    pub token: Token,
    /// The stores it offers, by the name of the database that clients connect to.
    pub stores: HashMap<String, Rc<Offered>>,
}

impl Serving {
    pub fn new(token: Option<String>) -> Serving {
        Serving {
            token: Arc::new(Mutex::new(token)),
            stores: HashMap::new(),
        }
    }
}

/// A store that clients use, with the limits of a batch.
pub(super) struct Offered {
    name: String,
    pub store: Arc<Store>,
    limits: Limits,
    /// The store as the threads that read have it.
    pub shown: Arc<Shown>,
    /// The statements bound before, by their text and the types of their parameters, with
    /// the bytes of those texts.
    bound: RefCell<(Cache, usize)>,
}

type Cache = HashMap<Arc<Text>, Rc<Bound>>;

/// The bytes of text at which the bound statements of a store are all dropped.
const MOST_BOUND: usize = 1 << 20;

/// The statements of a text.
struct Bound {
    statements: Vec<Statement>,
    /// The tables they read, by which `Offered::fresh()` tells whether they still fit.
    tables: Vec<(String, Option<Arc<store::Table>>)>,
}

/// What a statement did: the rows it answers with, and the rows it wrote.
struct Outcome {
    rows: Option<Rows>,
    count: usize,
}

/// The reply to a batch, which is not sent yet.
pub(super) struct Answer {
    reply: Reply,
    start: Mark,
    connection: Arc<Mutex<Connection>>,
    ending: Ending,
}

impl Answer {
    /// Says that the commits that the reply shows were undone, in place of all it says.
    pub fn undone(mut self, error: &anyhow::Error) -> Answer {
        self.reply.cut(self.start);
        self.reply.fail("40000", &super::message(error));
        let mut connection = lock(&self.connection);
        if connection.block == Block::Open {
            connection.block = Block::Failed;
        }
        match self.ending {
            Ending::Flush => connection.skipping = true,
            _ => self.reply.ready(connection.status()),
        }
        drop(connection);
        self
    }

    pub fn send(self) {
        self.reply.send();
    }
}

/// The tables of a store, and those of its catalog, as `bind` looks for them.
struct Offering<'s> {
    offered: &'s Offered,
    used: RefCell<Vec<(String, Option<Arc<store::Table>>)>>,
    described: OnceCell<Vec<Described>>,
}

impl Tables for Offering<'_> {
    fn find(&self, schema: Option<&str>, name: &str) -> Option<Relation> {
        let store = &self.offered.store;
        if matches!(schema, None | Some("public")) {
            let found = store.find(name).or_else(|| {
                // A name without quotes is in lower case, whatever the table's is.
                let mut tables = store.declared().into_iter();
                tables.find(|table| table.name.to_lowercase() == name)
            });
            if let Some(table) = found.filter(|table| !store::hidden(&table.name)) {
                self.used.borrow_mut().push((table.name.clone(), Some(table.clone())));
                return Some(Relation::Table(table));
            }
            if let Some(table) = store.column_table(name) {
                return Some(Relation::Columns(table));
            }
        }
        if schema == Some("public") {
            return None;
        }
        let described = self.described.get_or_init(|| {
            let tables = store.declared().into_iter().filter(|table| !store::hidden(&table.name));
            let mut described: Vec<Described> = tables
                .map(|table| Described {
                    name: table.name.clone(),
                    schema: table.schema.clone(),
                })
                .collect();
            described.extend(store.column_tables().into_iter().map(|table| Described {
                name: table.name.clone(),
                schema: table.schema.clone(),
            }));
            described
        });
        catalog::find(schema, name, &self.offered.name, described)
    }

    fn database(&self) -> &str {
        &self.offered.name
    }
}

/// The code and the message that a client is told of `error`.
fn explained(error: &anyhow::Error, watch: &Option<Watch>) -> (String, String) {
    if let Some(stopped) = watch.as_ref().and_then(Watch::stopped) {
        return ("57014".to_string(), stopped);
    }
    if let Some(SqlError { code, message }) = error.downcast_ref::<SqlError>() {
        return (code.to_string(), message.clone());
    }
    if let Some(invalid) = crate::schema::invalid(error) {
        return ("23514".to_string(), invalid.to_string());
    }
    let message = super::message(error);
    let message = message.strip_prefix("runtime error: ").unwrap_or(&message).to_string();
    let code = [
        ("has this key", "23505"),
        ("is unique", "23505"),
        ("is a mirror", "25006"),
        ("prepared transaction", "40001"),
    ]
    .iter()
    .find(|(text, _)| message.contains(text))
    .map_or("XX000", |(_, code)| code);
    (code.to_string(), message)
}

/// What ends a part.
#[derive(PartialEq)]
enum Flow {
    Next,
    Commit,
    Rollback,
}

/// Ends the transaction of a part that is rolled back, whose replies stand.
#[derive(Debug)]
struct RolledBack;

impl std::fmt::Display for RolledBack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("rolled back")
    }
}

impl std::error::Error for RolledBack {}

/// One step of a batch: a message, or a statement of a simple query.
enum Step {
    Message(Message),
    Statement(Rc<Bound>, usize),
}

/// Answers a hello, or a batch for a store that is not `offered`.
pub(super) fn greet(offered: bool, mut batch: Batch) {
    match offered {
        true => batch.reply.ready(b'I'),
        false => {
            let message = format!("database \"{}\" does not exist", batch.database);
            batch.reply.fail("3D000", &message);
        }
    }
    batch.reply.send();
}

impl Offered {
    /// `server:store(name, store, { timeout, memory })`.
    pub fn new(name: &str, store: &AnyUserData, options: Option<LuaOptions>) -> mlua::Result<Offered> {
        let store = match store.borrow::<LuaStore>() {
            Ok(store) => store.store.clone(),
            Err(_) => return Err(mlua::Error::runtime("store: expected a store, as store() makes")),
        };
        let mut limits = Limits::default();
        for pair in options.iter().flat_map(|options| options.pairs::<String, LuaValue>()) {
            let (name, value) = pair?;
            let known = limits
                .set(&name, &value)
                .map_err(|error| mlua::Error::runtime(format!("store: {error}")))?;
            if !known {
                return Err(mlua::Error::runtime(format!(
                    "store: unknown option \"{name}\"; it takes timeout and memory"
                )));
            }
        }
        Ok(Offered::of(name, store, limits))
    }

    pub fn of(name: &str, store: Arc<Store>, limits: Limits) -> Offered {
        Offered {
            name: name.to_string(),
            shown: Shown::new(name, limits.timeout, limits.memory),
            store,
            limits,
            bound: RefCell::default(),
        }
    }

    /// Whether a thread that has only some of the store's tables, and may not write, can
    /// answer `batch`. One that does not bind here may still bind on the program's thread,
    /// which has every table.
    pub fn reads(&self, batch: &Batch) -> bool {
        let fits = |text: &Arc<Text>| {
            self.bound(text).is_ok_and(|bound| {
                let mut statements = bound.statements.iter();
                statements.all(|statement| !statement.writes() && !statement.fleeting)
            })
        };
        let connection = lock(&batch.connection);
        let mut made: HashMap<&str, bool> = HashMap::new();
        batch.messages.iter().all(|message| match message {
            Message::Query(sql) => fits(&Text::new(sql, &[])),
            Message::Parse { name, sql, types } => {
                let fits = fits(&Text::new(sql, types));
                made.insert(name, fits);
                fits
            }
            Message::Bind { statement: name, .. } | Message::DescribeStatement(name) => {
                made.contains_key(&**name) || connection.statements.get(name).is_none_or(fits)
            }
            Message::Execute(name, _) | Message::DescribePortal(name) => {
                connection.portals.get(name).is_none_or(|portal| fits(&portal.text))
            }
            Message::CloseStatement(_) | Message::ClosePortal(_) => true,
        })
    }

    /// Whether `bound` still fits the tables there are.
    fn fresh(&self, bound: &Bound) -> bool {
        !bound.statements.iter().any(|statement| statement.fleeting)
            && bound.tables.iter().all(|(name, table)| {
                let found = self.store.find(name);
                match (found, table) {
                    (Some(found), Some(table)) => Arc::ptr_eq(&found, table),
                    (None, None) => true,
                    _ => false,
                }
            })
    }

    /// The statements of `text`.
    fn bound(&self, text: &Arc<Text>) -> Result<Rc<Bound>> {
        if let Some(bound) = self.bound.borrow().0.get(text) {
            if self.fresh(bound) {
                return Ok(bound.clone());
            }
        }
        let parsed = Parser::parse_sql(&PostgreSqlDialect {}, &text.sql)
            .map_err(|error| fail(SYNTAX, error.to_string().replace("sql parser error: ", "")))?;
        let tables = Offering {
            offered: self,
            used: RefCell::default(),
            described: OnceCell::new(),
        };
        let kinds: Vec<Type> = text.types.iter().map(|oid| Type::of_oid(*oid)).collect();
        let statements = parsed
            .iter()
            .map(|statement| bind::bind(statement, &kinds, &tables))
            .collect::<Result<Vec<_>>>()?;
        let bound = Rc::new(Bound {
            statements,
            tables: tables.used.into_inner(),
        });
        if !bound.statements.iter().any(|statement| statement.fleeting) {
            let mut cache = self.bound.borrow_mut();
            let (known, bytes) = &mut *cache;
            *bytes += text.sql.len();
            if *bytes > MOST_BOUND {
                known.clear();
                *bytes = text.sql.len();
            }
            known.insert(text.clone(), bound.clone());
        }
        Ok(bound)
    }

    /// Answers `batch`, each part of which is a transaction.
    pub fn answer(&self, session: &Rc<Session>, batch: Batch) -> Answer {
        let Batch {
            connection,
            messages,
            ending,
            mut reply,
            ..
        } = batch;
        let start = reply.mark();
        let watch = RefCell::new(None);
        let mut steps: VecDeque<Step> = messages.into_iter().map(Step::Message).collect();
        {
            let mut state = lock(&connection);
            if state.skipping {
                steps.clear();
            }
            while !steps.is_empty() {
                let part = reply.mark();
                let before = state.block;
                let mut raised = None;
                let ran = self.store.undispatched(|| {
                    self.store.transaction(|| {
                        let mut wrote = false;
                        while let Some(step) = steps.pop_front() {
                            let flow = self
                                .step(session, &mut state, step, &mut steps, &mut reply, &watch, &mut wrote)
                                .inspect_err(|error| raised = Some(explained(error, &watch.borrow())))?;
                            match flow {
                                Flow::Next => {}
                                Flow::Commit => return Ok(()),
                                Flow::Rollback => return Err(RolledBack.into()),
                            }
                        }
                        if wrote && state.block == Block::Open {
                            reply.cut(part);
                            let refused = fail(
                                UNSUPPORTED,
                                "a transaction that writes has to be sent whole: hawk keeps none open between round \
                                 trips. Use autocommit, or send begin, the statements and commit together",
                            );
                            raised = Some(explained(&refused, &None));
                            return Err(refused);
                        }
                        Ok(())
                    })
                });
                let Err(error) = ran else { continue };
                if error.is::<RolledBack>() {
                    continue;
                }
                let (code, message) = raised.unwrap_or_else(|| {
                    // The commit failed, so what the part says is not so.
                    reply.cut(part);
                    explained(&error, &watch.borrow())
                });
                reply.fail(&code, &message);
                state.block = match (before, state.block) {
                    (Block::None, Block::None) => Block::None,
                    _ => Block::Failed,
                };
                state.skipping = true;
                steps.clear();
            }
            if ending != Ending::Flush {
                state.skipping = false;
                if state.block == Block::None {
                    state.portals.clear();
                }
                reply.ready(state.status());
            }
        }
        Answer {
            reply,
            start,
            connection,
            ending,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &self,
        session: &Rc<Session>,
        state: &mut Connection,
        step: Step,
        steps: &mut VecDeque<Step>,
        reply: &mut Reply,
        watch: &RefCell<Option<Watch>>,
        wrote: &mut bool,
    ) -> Result<Flow> {
        let no_portal = |name: &str| fail("34000", format!("portal \"{name}\" does not exist"));
        let no_statement = |name: &str| fail("26000", format!("prepared statement \"{name}\" does not exist"));
        match step {
            Step::Message(Message::Query(sql)) => {
                let bound = self.bound(&Text::new(&sql, &[]))?;
                if bound.statements.is_empty() {
                    reply.empty();
                }
                for at in (0..bound.statements.len()).rev() {
                    steps.push_front(Step::Statement(bound.clone(), at));
                }
            }
            Step::Statement(bound, at) => {
                let statement = &bound.statements[at];
                allowed(state, &statement.action)?;
                if !statement.params.is_empty() {
                    return Err(fail("42P02", "a simple query has no parameters"));
                }
                let shape = shape(statement, &[])?;
                let outcome = self.run(session, statement, Vec::new(), reply, watch, wrote)?;
                if let Some(rows) = &outcome.rows {
                    reply.columns(&statement.fields, &shape);
                    rows.write(reply, 0, rows.len(), &shape)?;
                }
                let count = outcome.rows.as_ref().map_or(0, Rows::len);
                return Ok(completed(state, &statement.action, outcome.count.max(count), reply));
            }
            Step::Message(Message::Parse { name, sql, types }) => {
                let text = Text::new(&sql, &types);
                let bound = self.bound(&text)?;
                if bound.statements.len() > 1 {
                    return Err(fail(
                        SYNTAX,
                        "cannot insert multiple commands into a prepared statement",
                    ));
                }
                if !name.is_empty() && state.statements.contains_key(&name) {
                    return Err(fail("42P05", format!("prepared statement \"{name}\" already exists")));
                }
                state.statements.insert(name, text);
                reply.parsed();
            }
            Step::Message(Message::Bind {
                portal,
                statement,
                binary,
                values,
                results,
            }) => {
                let text = state
                    .statements
                    .get(&statement)
                    .cloned()
                    .ok_or_else(|| no_statement(&statement))?;
                let bound = self.bound(&text)?;
                let (mut params, mut kinds) = (Vec::new(), &[][..]);
                let mut formats: Shape = Arc::new([]);
                if let Some(statement) = bound.statements.first() {
                    kinds = &statement.params;
                    formats = shape(statement, &results)?;
                }
                if values.len() != kinds.len() {
                    let message = format!("the statement has {} parameters, not {}", kinds.len(), values.len());
                    return Err(fail("08P01", message));
                }
                for (at, (bytes, kind)) in values.into_iter().zip(kinds).enumerate() {
                    let binary = match &binary[..] {
                        [] => false,
                        [all] => *all,
                        each => each.get(at).copied().unwrap_or(false),
                    };
                    params.push(match bytes {
                        None => Value::Null,
                        Some(bytes) => value::parameter(&bytes, *kind, binary)?,
                    });
                }
                let made = Portal {
                    text,
                    params,
                    shape: formats,
                    ran: None,
                };
                state.portals.insert(portal, made);
                reply.bound();
            }
            Step::Message(Message::DescribeStatement(name)) => {
                let bound = self.bound(state.statements.get(&name).ok_or_else(|| no_statement(&name))?)?;
                let statement = bound.statements.first();
                reply.parameters(statement.map_or(&[], |statement| &statement.params));
                match statement.filter(|statement| statement.rows()) {
                    Some(statement) => reply.columns(&statement.fields, &shape(statement, &[])?),
                    None => reply.no_rows(),
                }
            }
            Step::Message(Message::DescribePortal(name)) => {
                let portal = state.portals.get(&name).ok_or_else(|| no_portal(&name))?;
                match self
                    .bound(&portal.text)?
                    .statements
                    .first()
                    .filter(|statement| statement.rows())
                {
                    Some(statement) => reply.columns(&statement.fields, &portal.shape),
                    None => reply.no_rows(),
                }
            }
            Step::Message(Message::Execute(name, most)) => {
                let mut portal = state.portals.remove(&name).ok_or_else(|| no_portal(&name))?;
                let bound = self.bound(&portal.text)?;
                let Some(statement) = bound.statements.first() else {
                    reply.empty();
                    state.portals.insert(name, portal);
                    return Ok(Flow::Next);
                };
                if statement.fields.len() != portal.shape.len() {
                    return Err(fail(UNSUPPORTED, "a table of the statement changed since it was bound"));
                }
                allowed(state, &statement.action)?;
                let mut count = 0;
                if portal.ran.is_none() {
                    let params = std::mem::take(&mut portal.params);
                    let outcome = self.run(session, statement, params, reply, watch, wrote)?;
                    count = outcome.count;
                    portal.ran = outcome.rows.map(|rows| (rows, 0));
                }
                if let Some((rows, sent)) = &mut portal.ran {
                    let left = rows.len() - *sent;
                    let now = if most == 0 { left } else { left.min(most) };
                    rows.write(reply, *sent, now, &portal.shape)?;
                    *sent += now;
                    if most > 0 && now == most && now < left {
                        reply.suspended();
                        state.portals.insert(name, portal);
                        return Ok(Flow::Next);
                    }
                    count = count.max(now);
                }
                state.portals.insert(name, portal);
                return Ok(completed(state, &statement.action, count, reply));
            }
            Step::Message(Message::CloseStatement(name)) => {
                state.statements.remove(&name);
                reply.closed();
            }
            Step::Message(Message::ClosePortal(name)) => {
                state.portals.remove(&name);
                reply.closed();
            }
        }
        Ok(Flow::Next)
    }

    /// Runs `statement` with the values of its parameters.
    fn run(
        &self,
        session: &Rc<Session>,
        statement: &Statement,
        params: Vec<Value<'static>>,
        reply: &Reply,
        watch: &RefCell<Option<Watch>>,
        wrote: &mut bool,
    ) -> Result<Outcome> {
        if reply.cancel.cancelled() {
            return Err(fail("57014", CANCELLED));
        }
        let running = Running {
            offered: self,
            session,
            subs: &statement.subs,
            context: Context {
                params,
                found: statement.subs.iter().map(|_| Default::default()).collect(),
            },
            names: Cell::new(0),
            watched: Box::new(|| {
                let mut watch = watch.borrow_mut();
                if watch.is_none() {
                    let made = Watch::new(self.limits.timeout);
                    reply.cancel.stops(made.canceller());
                    *watch = Some(made);
                }
            }),
        };
        // The subs of a write see nothing that it writes.
        if statement.writes() {
            (0..statement.subs.len()).try_for_each(|number| running.run_sub(number))?;
        }
        *wrote |= statement.writes();
        let written = |count, rows: Option<Vec<_>>| Outcome {
            count,
            rows: rows.map(Rows::Few),
        };
        Ok(match &statement.action {
            Action::Query(plan) => Outcome {
                rows: Some(running.query(plan)?),
                count: 0,
            },
            Action::Insert {
                into,
                columns,
                rows,
                conflict,
                returning,
            } => {
                let (count, rows) = running.insert(into, columns, rows, conflict, returning.as_deref())?;
                written(count, rows)
            }
            Action::Update {
                table,
                test,
                set,
                returning,
            } => {
                let (count, rows) = running.update(table, test.as_ref(), set, returning.as_deref())?;
                written(count, rows)
            }
            Action::Delete { table, test, returning } => {
                let (count, rows) = running.delete(table, test.as_ref(), returning.as_deref())?;
                written(count, rows)
            }
            _ => written(0, None),
        })
    }
}

/// Fails if `action` cannot run as the connection is.
fn allowed(state: &Connection, action: &Action) -> Result<()> {
    match (state.block, action) {
        (Block::Failed, Action::Commit | Action::Rollback) => Ok(()),
        (Block::Failed, _) => Err(fail(
            "25P02",
            "current transaction is aborted, commands ignored until end of transaction block",
        )),
        _ => Ok(()),
    }
}

/// Ends the answer to a statement that has run, and opens or closes the block.
fn completed(state: &mut Connection, action: &Action, count: usize, reply: &mut Reply) -> Flow {
    let before = state.block;
    let (tag, flow) = match action {
        Action::Query(_) => (format!("SELECT {count}"), Flow::Next),
        Action::Insert { .. } => (format!("INSERT 0 {count}"), Flow::Next),
        Action::Update { .. } => (format!("UPDATE {count}"), Flow::Next),
        Action::Delete { .. } => (format!("DELETE {count}"), Flow::Next),
        Action::Begin => {
            if before == Block::Open {
                reply.warn("25001", "there is already a transaction in progress");
            }
            state.block = Block::Open;
            ("BEGIN".to_string(), Flow::Next)
        }
        Action::Commit | Action::Rollback => {
            if before == Block::None {
                reply.warn("25P01", "there is no transaction in progress");
            }
            state.block = Block::None;
            match (before, action) {
                (Block::None | Block::Open, Action::Commit) => ("COMMIT".to_string(), Flow::Commit),
                _ => ("ROLLBACK".to_string(), Flow::Rollback),
            }
        }
        Action::Nothing(tag) => (tag.to_string(), Flow::Next),
        Action::Empty => {
            reply.empty();
            return Flow::Next;
        }
    };
    reply.complete(&tag);
    flow
}

/// The type of each column of the rows of `statement`, and whether `results`, which a
/// client asked for, has it in its binary form.
fn shape(statement: &Statement, results: &[bool]) -> Result<Shape> {
    let fields = &statement.fields;
    if results.len() > 1 && results.len() != fields.len() {
        let message = format!("the statement has {} columns, not {}", fields.len(), results.len());
        return Err(fail("08P01", message));
    }
    let binary = |at: usize| match results {
        [] => false,
        [all] => *all,
        each => each[at],
    };
    Ok(fields
        .iter()
        .enumerate()
        .map(|(at, field)| (field.kind, binary(at)))
        .collect())
}

/// A statement that runs.
struct Running<'r> {
    offered: &'r Offered,
    session: &'r Rc<Session>,
    subs: &'r [Sub],
    context: Context,
    /// How many names `fresh()` gave.
    names: Cell<usize>,
    /// Starts the limit on time, which only a statement that is more than a point has.
    watched: Box<dyn Fn() + 'r>,
}

/// See `place` in the glossary.
#[derive(Clone)]
struct Place {
    name: String,
    at: usize,
    /// The numbers it has, if arithmetic on them is native.
    numbers: Option<Numbers>,
}

struct Lowered {
    node: Rc<Node>,
    places: Vec<Option<Place>>,
    /// The table whose rows these are, in the order of its key, and the tests they pass,
    /// where they are not changed since.
    ordered: Option<(Arc<store::Table>, Vec<native::Expr>)>,
}

impl Lowered {
    fn place(&self, at: usize) -> &Place {
        self.places[at].as_ref().expect("a column that is read has a place")
    }

    fn column(&self, at: usize) -> SelectExpr {
        let place = self.place(at);
        // A name with a dot would be a path into a column.
        match place.name.contains('.') {
            true => SelectExpr::Position(place.at),
            false => SelectExpr::Name(place.name.clone()),
        }
    }

    /// `expr`, which is resolved, over the rows of the node.
    fn expr(&self, expr: &Expr) -> SelectExpr {
        if let Expr::Column(at) = expr {
            return self.column(*at);
        }
        let names = |at: usize| self.place(at).name.clone();
        let native = expr.native_value(&names, &|at| self.place(at).numbers);
        let expr = expr.moved(&|at| self.place(at).at);
        let compute = Box::new(move |row: Row<'_>| Ok(expr.value(row.record)?.owned()));
        SelectExpr::Compute(Code::Rust(Rc::new(match native {
            Some((native, _)) => Closure::Worked(compute, native),
            None => Closure::Compute(compute),
        })))
    }

    fn numbers(&self, expr: &Expr) -> Option<Numbers> {
        let native = expr.native_value(&|at| self.place(at).name.clone(), &|at| self.place(at).numbers);
        native.map(|(_, numbers)| numbers)
    }
}

/// `input` without the rows for which `test`, which is resolved, is not true.
fn filtered(mut input: Lowered, test: Expr) -> Lowered {
    let names = |at: usize| input.place(at).name.clone();
    // What hawk works out a column at a time goes first, and may find the rows
    // by an index.
    let (mut quick, mut slow, mut natives) = (Vec::new(), Vec::new(), Vec::new());
    for part in test.conjuncts() {
        let mut columns = Vec::new();
        part.columns(&mut columns);
        let plain = columns.iter().all(|at| !input.place(*at).name.contains('.'));
        match part.native_test(&names).filter(|_| plain) {
            Some(native) => {
                natives.push(native);
                quick.push(part);
            }
            None => slow.push(part),
        }
    }
    let moved = |tests: Vec<Expr>| {
        let test = Expr::joined(tests)?;
        let test = test.moved(&|at| input.place(at).at);
        Some(move |row: Row<'_>| Ok(test.truth(row.record)? == Some(true)))
    };
    let (quick, slow) = (moved(quick), moved(slow));
    if let Some((_, tests)) = &mut input.ordered {
        tests.extend(natives.iter().cloned());
    }
    let joined = natives
        .into_iter()
        .reduce(|all, native| native::Expr::Binary(native::Op::And, Box::new(all), Box::new(native)));
    if let (Some(test), Some(native)) = (quick, joined) {
        input.node = Rc::new(Node::Where {
            parent: input.node,
            test: Code::Rust(Rc::new(Closure::Exact(Box::new(test), native))),
        });
    }
    if let Some(test) = slow {
        input.node = Rc::new(Node::Where {
            parent: input.node,
            test: Code::Rust(Rc::new(Closure::Test(Box::new(test)))),
        });
    }
    input
}

/// A test of a sub as a join of the rows tested with those of the sub.
struct Pairing<'t> {
    /// `Semi` or `Anti`.
    kind: JoinKind,
    /// The place of the sub in the statement.
    sub: usize,
    /// What the rows tested are paired by. For `in` the value comes last.
    keys: &'t [Expr],
    /// The columns that `rest` of `SubKind::Exists` reads besides those of the sub.
    more: &'t [Expr],
}

/// Whether the rows of `plan` may come in the order of a table's key, which ends a read early
/// for a `limit` and which a join would not keep.
fn keyed(plan: &Plan) -> bool {
    match plan {
        Plan::Table(_) => true,
        Plan::Filter(input, _) | Plan::Project(input, _) => keyed(input),
        _ => false,
    }
}

/// Whether `plan` reads all its rows before it gives one.
fn gathers(plan: &Plan) -> bool {
    match plan {
        Plan::Filter(input, _) | Plan::Project(input, _) => gathers(input),
        Plan::Join { left, right, .. } => gathers(left) || gathers(right),
        Plan::Table(_) | Plan::Columns(_) | Plan::Rows(..) | Plan::Values(_) | Plan::Series(_) => false,
        _ => true,
    }
}

/// How a point reads: the table, the expression of each field of its key, the whole test,
/// and what is done to its row.
struct Point<'p> {
    table: &'p Arc<store::Table>,
    key: Vec<&'p Expr>,
    test: &'p Expr,
    steps: Vec<PointStep<'p>>,
}

enum PointStep<'p> {
    Filter(&'p Expr),
    Project(&'p [Expr]),
}

/// The expressions that `test` gives the whole key of `table`.
fn key_of<'p>(table: &store::Table, test: &'p Expr) -> Option<Vec<&'p Expr>> {
    let parts = match test {
        Expr::And(parts) => &parts[..],
        one => std::slice::from_ref(one),
    };
    let fields = &table.schema.fields;
    let key = table.schema.key.iter().map(|name| {
        let at = fields.iter().position(|(field, _)| field == name)?;
        parts.iter().find_map(|part| match part {
            Expr::Compare(Compare::Eq, a, b) => match (&**a, &**b) {
                (Expr::Column(column), other) | (other, Expr::Column(column)) if *column == at && other.fixed() => {
                    Some(other)
                }
                _ => None,
            },
            _ => None,
        })
    });
    key.collect()
}

fn point(mut plan: &Plan) -> Option<Point<'_>> {
    let mut steps = Vec::new();
    loop {
        plan = match plan {
            Plan::Project(input, columns) => {
                steps.push(PointStep::Project(columns));
                input
            }
            // One row is in order.
            Plan::Sort(input, _) => input,
            Plan::Limit(input, None | Some(Expr::Const(Value::Int(1..))), None) => input,
            Plan::Filter(input, test) => match &**input {
                Plan::Table(table) => {
                    return Some(Point {
                        table,
                        key: key_of(table, test)?,
                        test,
                        steps,
                    })
                }
                _ => {
                    steps.push(PointStep::Filter(test));
                    input
                }
            },
            _ => return None,
        };
    }
}

impl Running<'_> {
    fn store(&self) -> &Arc<Store> {
        &self.offered.store
    }

    /// `expr` for this run, once the subs in it have run.
    fn resolved(&self, expr: &Expr) -> Result<Expr> {
        let numbers = RefCell::new(Vec::new());
        expr.any(&|part| {
            if let Expr::Sub(number, _) = part {
                numbers.borrow_mut().push(*number);
            }
            false
        });
        numbers.take().into_iter().try_for_each(|number| self.run_sub(number))?;
        expr.resolved(&self.context)
    }

    /// Runs a sub, unless it has run.
    fn run_sub(&self, number: usize) -> Result<()> {
        if self.context.found[number].get().is_none() {
            let found = self.found(&self.subs[number])?;
            let _ = self.context.found[number].set(Rc::new(found));
        }
        Ok(())
    }

    fn all_resolved(&self, exprs: &[Expr]) -> Result<Vec<Expr>> {
        exprs.iter().map(|expr| self.resolved(expr)).collect()
    }

    /// The value of an expression that reads no row.
    fn constant(&self, expr: &Expr) -> Result<Value<'static>> {
        match self.resolved(expr)? {
            Expr::Const(value) => Ok(value),
            other => Ok(other.value(&Vec::<Value<'_>>::new())?.owned()),
        }
    }

    fn fresh(&self) -> String {
        let number = self.names.get();
        self.names.set(number + 1);
        format!(":{number}")
    }

    fn table(&self, table: &Arc<store::Table>) -> LuaTable {
        LuaTable::new(self.store(), table.clone(), self.session)
    }

    /// The row whose key is `key`, if it passes `test`. `None` if the key cannot be looked
    /// up as it is, such as `5.5` for a field of whole numbers.
    #[allow(clippy::type_complexity)]
    fn looked_up(
        &self,
        table: &Arc<store::Table>,
        key: &[&Expr],
        test: &Expr,
    ) -> Result<Option<Option<(Vec<u8>, store::Row)>>> {
        let mut values = Vec::with_capacity(key.len());
        for part in key {
            match self.constant(part)? {
                Value::Null => return Ok(Some(None)),
                value => values.push(value),
            }
        }
        let names = &table.schema.key;
        let Ok(key) = self.table(table).key_of(Value::Array(values.into()), names) else {
            return Ok(None);
        };
        let Some(row) = self.store().get(table, &key)? else {
            return Ok(Some(None));
        };
        let passes = self.resolved(test)?.truth(&row)? == Some(true);
        Ok(Some(passes.then_some((key, row))))
    }

    /// The rows of a query.
    fn query(&self, plan: &Plan) -> Result<Rows> {
        if let Some(point) = point(plan) {
            if let Some(found) = self.looked_up(point.table, &point.key, point.test)? {
                let Some((_, row)) = found else {
                    return Ok(Rows::Few(Vec::new()));
                };
                let mut row: Vec<Value<'static>> = row.iter().cloned().collect();
                for step in point.steps.iter().rev() {
                    match step {
                        PointStep::Filter(test) if self.resolved(test)?.truth(&row)? != Some(true) => {
                            return Ok(Rows::Few(Vec::new()));
                        }
                        PointStep::Filter(_) => {}
                        PointStep::Project(columns) => {
                            let made = columns.iter().map(|column| match column {
                                Expr::Column(at) => Ok(row[*at].clone()),
                                column => Ok(self.resolved(column)?.value(&row)?.owned()),
                            });
                            row = made.collect::<Result<_>>()?;
                        }
                    }
                }
                return Ok(Rows::Few(vec![row]));
            }
        }
        if let Plan::Rows(rows, _) = plan {
            return Ok(Rows::Few(rows.to_vec()));
        }
        (self.watched)();
        let most = self.offered.limits.memory;
        let held = Rc::new(RefCell::new(Blocks::default()));
        let holding = held.clone();
        let mut count = 0usize;
        self.each(plan, move |row| {
            let mut blocks = holding.borrow_mut();
            blocks.push(row)?;
            count += 1;
            crate::io::check_at(count)?;
            // A look costs as much as adding a row does.
            match count.is_multiple_of(16) && blocks.bytes() > most {
                true => Err(fail(
                    "53200",
                    format!(
                        "the result is larger than the {} that the server lets a statement use",
                        crate::page::bytes(most)
                    ),
                )),
                false => Ok(()),
            }
        })?;
        let mut blocks = held.take();
        blocks.finish()?;
        Ok(Rows::Many(Arc::new(blocks)))
    }

    /// Runs `plan`, and gives `each` its rows, whose columns are those of the plan.
    fn each(&self, plan: &Plan, mut each: impl FnMut(&dyn Record) -> Result<()> + 'static) -> Result<()> {
        struct Chosen<'r>(&'r dyn Record, &'r [usize]);
        impl Record for Chosen<'_> {
            fn len(&self) -> usize {
                self.1.len()
            }

            fn get(&self, position: usize) -> Value<'_> {
                self.1.get(position).map_or(Value::Null, |at| self.0.get(*at))
            }
        }
        let lowered = self.lower(plan, &vec![true; plan.width()])?;
        let places: Vec<usize> = (0..plan.width()).map(|at| lowered.place(at).at).collect();
        let node = Rc::new(Node::Each {
            parent: lowered.node,
            each: Rc::new(RefCell::new(move |row: Row<'_>| each(&Chosen(row.record, &places)))),
        });
        let run = Session::rust(None);
        let nowhere = crate::io::Shared(Arc::new(Mutex::new(std::io::sink())));
        run.write(node, Output::Writer(nowhere), Some(Format::Json), Look::default());
        run.execute()
    }

    /// The rows of a plan, each as its values.
    fn gathered(&self, plan: &Plan) -> Result<Vec<Vec<Value<'static>>>> {
        if let Plan::Values(rows) = plan {
            let row = |row: &Vec<Expr>| row.iter().map(|value| self.constant(value)).collect();
            return rows.iter().map(row).collect();
        }
        (self.watched)();
        let rows = Rc::new(RefCell::new(Vec::new()));
        let gathering = rows.clone();
        self.each(plan, move |row| {
            let values: Vec<Value<'static>> = (0..row.len()).map(|at| row.get(at).owned()).collect();
            let mut rows = gathering.borrow_mut();
            rows.push(values);
            crate::io::check_at(rows.len())
        })?;
        Ok(rows.take())
    }

    /// What `sub` finds.
    fn found(&self, sub: &Sub) -> Result<Found> {
        let null = |values: &[Value<'_>]| values.iter().any(|value| matches!(value, Value::Null));
        let rows = self.gathered(&sub.plan)?;
        Ok(match &sub.kind {
            SubKind::Scalar { first, empty } => {
                let (mut keys, mut values) = (Known::default(), Vec::new());
                for mut row in rows {
                    if null(&row[1..]) {
                        continue;
                    }
                    let (number, new) = keys.0.number(&row[1..]);
                    match (new, first) {
                        (true, _) => values.push(Some(row.swap_remove(0))),
                        (false, true) => {}
                        (false, false) => values[number] = None,
                    }
                }
                Found::Scalar {
                    keys,
                    values,
                    empty: self.constant(empty)?,
                }
            }
            SubKind::Exists { keys: width, rest } => {
                let (mut keys, mut kept) = (Known::default(), Vec::new());
                for mut row in rows {
                    if null(&row[..*width]) {
                        continue;
                    }
                    let (number, new) = keys.0.number(&row[..*width]);
                    if new {
                        kept.push(Vec::new());
                    }
                    if rest.is_some() {
                        kept[number].push(row.split_off(*width));
                    }
                }
                Found::Exists {
                    keys,
                    width: *width,
                    rows: kept,
                    rest: rest.as_ref().map(|rest| self.resolved(rest)).transpose()?,
                }
            }
            SubKind::In => {
                let (mut pairs, mut nulls, mut any) = (Known::default(), Known::default(), Known::default());
                for mut row in rows {
                    if null(&row[1..]) {
                        continue;
                    }
                    row.rotate_left(1);
                    let (value, key) = row.split_last().expect("it has the value");
                    any.0.number(key);
                    match value {
                        Value::Null => nulls.0.number(key),
                        _ => pairs.0.number(&row),
                    };
                }
                Found::In { pairs, nulls, any }
            }
        })
    }

    // Writes.

    fn insert(
        &self,
        into: &Relation,
        columns: &[usize],
        rows: &Plan,
        conflict: &Conflict,
        returning: Option<&[Expr]>,
    ) -> Result<(usize, Option<Vec<Vec<Value<'static>>>>)> {
        let schema = match into {
            Relation::Table(table) => &table.schema,
            Relation::Columns(table) => &table.schema,
            Relation::Rows(..) => unreachable!("`bind` refuses the catalog"),
        };
        let returning = returning.map(|returning| self.all_resolved(returning)).transpose()?;
        let mut returned = Vec::new();
        let mut count = 0;
        let mut add = |row: &store::Row| -> Result<()> {
            count += 1;
            if let Some(returning) = &returning {
                returned.push(evaluated(returning, row)?);
            }
            Ok(())
        };
        let object = |row: Vec<Value<'static>>| {
            let names = columns.iter().map(|at| schema.fields[*at].0.clone());
            Value::Object(names.zip(row).collect::<Vec<_>>().into())
        };
        let rows = self.gathered(rows)?;
        let table = match into {
            Relation::Table(table) => table,
            Relation::Columns(table) => {
                let fitting = Fitting {
                    name: &table.name,
                    schema,
                };
                let mut adding = table.adding();
                for row in rows {
                    let row = fitting.filled(object(row), None)?;
                    add(&row)?;
                    adding.push(row)?;
                }
                self.store().append(adding)?;
                return Ok((count, returning.is_some().then_some(returned)));
            }
            Relation::Rows(..) => unreachable!("`bind` refuses the catalog"),
        };
        let lua = self.table(table);
        let update = match conflict {
            Conflict::Update(set, test) => {
                let set = set
                    .iter()
                    .map(|(at, value)| Ok((*at, self.resolved(value)?)))
                    .collect::<Result<Vec<_>>>()?;
                Some((set, test.as_ref().map(|test| self.resolved(test)).transpose()?))
            }
            _ => None,
        };
        let _turn = self.store().turn()?;
        // The keys written, where a row may be changed.
        let mut written = std::collections::HashSet::new();
        for row in rows {
            let row = lua.filled(object(row), None)?;
            let key = table.key(&row)?;
            let stored = match conflict {
                Conflict::Fail => None,
                _ => self.store().get(table, &key)?,
            };
            match (stored, &update) {
                (None, _) => {
                    self.store()
                        .put(table, row.clone(), Put::Insert)
                        .map_err(named(&table.name))?;
                    add(&row)?;
                    if update.is_some() {
                        written.insert(key);
                    }
                }
                (Some(_), None) => {}
                (Some(stored), Some((set, test))) => {
                    if written.contains(&key) {
                        return Err(fail(
                            sql::CARDINALITY,
                            "ON CONFLICT DO UPDATE command cannot affect row a second time",
                        ));
                    }
                    let both: Vec<Value<'_>> = stored.iter().chain(row.iter()).map(Value::borrowed).collect();
                    let passes = match test {
                        Some(test) => test.truth(&both)? == Some(true),
                        None => true,
                    };
                    if passes {
                        let row = self.changed(&lua, &stored, set, &both)?;
                        self.store()
                            .put(table, row.clone(), Put::Upsert)
                            .map_err(named(&table.name))?;
                        add(&row)?;
                        written.insert(key);
                    }
                }
            }
        }
        Ok((count, returning.is_some().then_some(returned)))
    }

    /// `stored` with the fields of `set`, whose expressions read `row`.
    fn changed(
        &self,
        table: &LuaTable,
        stored: &store::Row,
        set: &[(usize, Expr)],
        row: &dyn Record,
    ) -> Result<store::Row> {
        let fields = &table.table.schema.fields;
        let values = set
            .iter()
            .map(|(at, value)| Ok((fields[*at].0.clone(), value.value(row)?.owned())))
            .collect::<Result<Vec<_>>>()?;
        let changed = table.filled(Value::Object(values.into()), Some(stored))?;
        match table.table.key(&changed)? == table.table.key(stored)? {
            true => Ok(changed),
            false => Err(sql::unsupported("changing the key of a row")),
        }
    }

    /// The rows of `table` that pass `test`, each with its key.
    fn passing(&self, table: &Arc<store::Table>, test: Option<&Expr>) -> Result<Vec<(Vec<u8>, store::Row)>> {
        if let Some((key, test)) = test.and_then(|test| Some((key_of(table, test)?, test))) {
            if let Some(found) = self.looked_up(table, &key, test)? {
                return Ok(found.into_iter().collect());
            }
        }
        let mut plan = Plan::Table(table.clone());
        if let Some(test) = test {
            plan = Plan::Filter(Box::new(plan), test.clone());
        }
        let rows = self.gathered(&plan)?.into_iter();
        rows.map(|row| {
            let row: store::Row = row.into();
            Ok((table.key(&row)?, row))
        })
        .collect()
    }

    #[allow(clippy::type_complexity)]
    fn update(
        &self,
        table: &Arc<store::Table>,
        test: Option<&Expr>,
        set: &[(usize, Expr)],
        returning: Option<&[Expr]>,
    ) -> Result<(usize, Option<Vec<Vec<Value<'static>>>>)> {
        let lua = self.table(table);
        let set = set
            .iter()
            .map(|(at, value)| Ok((*at, self.resolved(value)?)))
            .collect::<Result<Vec<_>>>()?;
        let _turn = self.store().turn()?;
        let (mut keys, mut rows) = (Vec::new(), Vec::new());
        for (key, stored) in self.passing(table, test)? {
            rows.push(self.changed(&lua, &stored, &set, &stored)?);
            keys.push(key);
        }
        let returned = self.returned(returning, rows.iter())?;
        let count = rows.len();
        match (self.store().versioned(table)?, &rows[..]) {
            // A row read from another version is moved to this one; see `Store::put()`.
            (true, _) => {
                for row in rows {
                    self.store().put(table, row, Put::Upsert).map_err(named(&table.name))?;
                }
            }
            (false, [row]) => {
                let row = row.clone();
                self.store().put(table, row, Put::Update).map_err(named(&table.name))?;
            }
            _ => self
                .store()
                .update_sorted(table, keys, rows)
                .map_err(named(&table.name))?,
        }
        Ok((count, returned))
    }

    #[allow(clippy::type_complexity)]
    fn delete(
        &self,
        table: &Arc<store::Table>,
        test: Option<&Expr>,
        returning: Option<&[Expr]>,
    ) -> Result<(usize, Option<Vec<Vec<Value<'static>>>>)> {
        let _turn = self.store().turn()?;
        let rows = self.passing(table, test)?;
        let returned = self.returned(returning, rows.iter().map(|(_, row)| row))?;
        let keys: Vec<Vec<u8>> = rows.into_iter().map(|(key, _)| key).collect();
        let count = self.store().delete_sorted(table, keys).map_err(named(&table.name))?;
        Ok((count, returned))
    }

    fn returned<'a>(
        &self,
        returning: Option<&[Expr]>,
        rows: impl Iterator<Item = &'a store::Row>,
    ) -> Result<Option<Vec<Vec<Value<'static>>>>> {
        let Some(returning) = returning else { return Ok(None) };
        let returning = self.all_resolved(returning)?;
        rows.map(|row| evaluated(&returning, row))
            .collect::<Result<_>>()
            .map(Some)
    }

    // Plans as nodes.

    /// `plan` as nodes, whose rows have the columns that `needed` says.
    fn lower(&self, plan: &Plan, needed: &[bool]) -> Result<Lowered> {
        let reads = |exprs: &mut dyn Iterator<Item = &Expr>, needed: &mut [bool]| {
            let mut columns = Vec::new();
            exprs.for_each(|expr| expr.columns(&mut columns));
            columns.into_iter().for_each(|at| needed[at] = true);
        };
        match plan {
            Plan::Table(table) => {
                let fields = &table.schema.fields;
                let places = fields.iter().enumerate().map(|(at, (name, field))| {
                    Some(Place {
                        name: name.clone(),
                        at,
                        numbers: Numbers::of(&field.kind),
                    })
                });
                let places = places.collect();
                if self.store().versioned(table)? {
                    let (store, table) = (self.store().clone(), table.clone());
                    let names = table.fields();
                    let rows: Generator =
                        Rc::new(move |give| store.versions_rows(&table, &mut |row| give(row.to_vec())));
                    return Ok(Lowered {
                        node: generated(names, rows),
                        places,
                        ordered: None,
                    });
                }
                Ok(Lowered {
                    node: Rc::new(Node::Stored {
                        parent: nothing(),
                        table: table.clone(),
                        choice: Choice::Auto,
                    }),
                    places,
                    ordered: Some((table.clone(), Vec::new())),
                })
            }
            Plan::Columns(table) => {
                let fields = table.schema.fields.iter().enumerate();
                Ok(Lowered {
                    node: Rc::new(Node::Appended {
                        parent: nothing(),
                        table: table.clone(),
                    }),
                    places: fields
                        .map(|(at, (name, field))| {
                            Some(Place {
                                name: name.clone(),
                                at,
                                numbers: Numbers::of(&field.kind),
                            })
                        })
                        .collect(),
                    ordered: None,
                })
            }
            Plan::Rows(rows, width) => {
                let rows = rows.clone();
                let each: Generator = Rc::new(move |give| {
                    for row in rows.iter() {
                        if !give(row.clone())? {
                            break;
                        }
                    }
                    Ok(())
                });
                Ok(self.source(*width, each))
            }
            Plan::Values(_) => {
                let rows = self.gathered(plan)?;
                let each: Generator = Rc::new(move |give| {
                    for row in &rows {
                        if !give(row.clone())? {
                            break;
                        }
                    }
                    Ok(())
                });
                Ok(self.source(plan.width(), each))
            }
            Plan::Series(parts) => Ok(self.source(1, self.series(parts)?)),
            Plan::Filter(input, test) => {
                let (paired, tests): (Vec<_>, Vec<_>) = test
                    .clone()
                    .conjuncts()
                    .into_iter()
                    .partition(|test| !keyed(input) && self.pairing(test).is_some());
                let test = Expr::joined(tests).map(|test| self.resolved(&test)).transpose()?;
                let mut wanted = needed.to_vec();
                reads(&mut test.iter().chain(&paired), &mut wanted);
                let mut input = self.lower(input, &wanted)?;
                if let Some(test) = test {
                    input = filtered(input, test);
                }
                for test in &paired {
                    let pairing = self.pairing(test).expect("it was one above");
                    input = self.paired(input, &wanted, &pairing)?;
                }
                Ok(input)
            }
            Plan::Project(input, columns) => {
                let columns = columns
                    .iter()
                    .zip(needed)
                    .map(|(column, needed)| needed.then(|| self.resolved(column)).transpose())
                    .collect::<Result<Vec<_>>>()?;
                let mut wanted = vec![false; input.width()];
                reads(&mut columns.iter().flatten(), &mut wanted);
                let input = self.lower(input, &wanted)?;
                let plain = columns.iter().flatten().all(|column| matches!(column, Expr::Column(_)));
                if plain {
                    let place = |column: &Option<Expr>| match column {
                        Some(Expr::Column(at)) => input.places[*at].clone(),
                        _ => None,
                    };
                    return Ok(Lowered {
                        places: columns.iter().map(place).collect(),
                        node: input.node,
                        ordered: input.ordered,
                    });
                }
                Ok(self.selected(input, &columns, None))
            }
            Plan::Join {
                left,
                right,
                kind,
                on,
                rest,
            } => {
                let on = on
                    .iter()
                    .map(|(a, b)| Ok((self.resolved(a)?, self.resolved(b)?)))
                    .collect::<Result<Vec<_>>>()?;
                let rest = rest.as_ref().map(|rest| self.resolved(rest)).transpose()?;
                let mut wanted = needed.to_vec();
                reads(&mut rest.iter(), &mut wanted);
                let middle = left.width();
                let (mut lefts, mut rights) = (wanted[..middle].to_vec(), wanted[middle..].to_vec());
                reads(&mut on.iter().map(|(a, _)| a), &mut lefts);
                reads(&mut on.iter().map(|(_, b)| b), &mut rights);
                let side = |plan: &Plan, wanted: &[bool]| -> Result<Lowered> {
                    let lowered = self.lower(plan, wanted)?;
                    let columns: Vec<Option<Expr>> = wanted
                        .iter()
                        .enumerate()
                        .map(|(at, wanted)| wanted.then_some(Expr::Column(at)))
                        .collect();
                    Ok(self.selected(lowered, &columns, None))
                };
                let (left, right) = (side(left, &lefts)?, side(right, &rights)?);
                // A side that nothing is read of has a column all the same.
                let width = left.places.iter().flatten().count().max(1);
                let mut places = left.places.clone();
                places.extend(right.places.iter().map(|place| {
                    place.as_ref().map(|place| Place {
                        at: place.at + width,
                        ..place.clone()
                    })
                }));
                let mut joined = Lowered {
                    node: left.node.clone(),
                    places,
                    ordered: None,
                };
                let outer = matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full);
                let test = rest.as_ref().filter(|_| outer).map(|rest| {
                    let rest = rest.moved(&|at| joined.place(at).at);
                    Rc::new(move |row: &dyn Record| Ok(rest.truth(row)? == Some(true))) as crate::pair::Rest
                });
                joined.node = Rc::new(Node::Join {
                    by_column: true,
                    parent: left.node.clone(),
                    other: right.node.clone(),
                    kind: *kind,
                    left: on.iter().map(|(a, _)| left.expr(a)).collect(),
                    right: on.iter().map(|(_, b)| right.expr(b)).collect(),
                    shared: Vec::new(),
                    suffix: String::new(),
                    rest: test,
                });
                Ok(match rest.filter(|_| !outer) {
                    Some(rest) => filtered(joined, rest),
                    None => joined,
                })
            }
            Plan::Group {
                input,
                keys,
                aggregates,
                sets,
            } => {
                let keys = self.all_resolved(keys)?;
                let mut of = Vec::new();
                for (at, aggregate) in aggregates.iter().enumerate() {
                    of.push(match (&aggregate.of, needed[keys.len() + at]) {
                        (Some(of), true) => Some(self.resolved(of)?),
                        _ => None,
                    });
                }
                let mut wanted = vec![false; input.width()];
                reads(&mut keys.iter().chain(of.iter().flatten()), &mut wanted);
                let input = self.lower(input, &wanted)?;
                let (mut columns, mut places) = (Vec::new(), Vec::new());
                let mut add = |expr: SelectExpr, numbers: Option<Numbers>| {
                    let place = Place {
                        name: self.fresh(),
                        at: columns.len(),
                        numbers,
                    };
                    columns.push(SelectColumn {
                        name: Some(place.name.clone()),
                        expr,
                    });
                    place
                };
                for key in &keys {
                    places.push(Some(add(input.expr(key), input.numbers(key))));
                }
                let names: Vec<String> = places
                    .iter()
                    .flatten()
                    .map(|place: &Place| place.name.clone())
                    .collect();
                for (at, (aggregate, of)) in aggregates.iter().zip(&of).enumerate() {
                    if !needed[keys.len() + at] {
                        places.push(None);
                        continue;
                    }
                    // A constant that is not null is in every row, so its count is theirs.
                    let of = of.as_ref().filter(|of| {
                        aggregate.kind != Kind::Count
                            || !matches!(of, Expr::Const(value) if !matches!(value, Value::Null))
                    });
                    let numbers = match aggregate.kind {
                        Kind::Avg | Kind::Stddev | Kind::Variance | Kind::Percentile(_) => Some(Numbers::Floats),
                        Kind::Sum | Kind::Min | Kind::Max => of.and_then(|of| input.numbers(of)),
                        _ => None,
                    };
                    let of = of.map(|of| Box::new(input.expr(of)));
                    let function = Function::Aggregate(aggregate.kind.clone());
                    places.push(Some(add(SelectExpr::Aggregate(function, of, None), numbers)));
                }
                if places.iter().all(Option::is_none) {
                    add(
                        SelectExpr::Aggregate(Function::Aggregate(Kind::Count), None, None),
                        None,
                    );
                }
                let sets = match sets {
                    None => Sets::All,
                    Some(sets) => {
                        let named = |set: &Vec<usize>| set.iter().map(|at| names[*at].clone()).collect();
                        Sets::Named(sets.iter().map(named).collect())
                    }
                };
                Ok(Lowered {
                    node: Rc::new(Node::Group {
                        parent: input.node,
                        columns,
                        sets,
                    }),
                    places,
                    ordered: None,
                })
            }
            Plan::Window(input, windowed) => {
                let middle = input.width();
                let mut wanted = needed[..middle].to_vec();
                let mut over = Vec::new();
                for (at, column) in windowed.iter().enumerate() {
                    if !needed[middle + at] {
                        over.push(None);
                        continue;
                    }
                    let mut column = column.clone();
                    if let Some(of) = &mut column.of {
                        *of = self.resolved(of)?;
                    }
                    column.by = self.all_resolved(&column.by)?;
                    for (key, _) in &mut column.order {
                        *key = self.resolved(key)?;
                    }
                    let order = column.order.iter().map(|(key, _)| key);
                    reads(&mut column.of.iter().chain(&column.by).chain(order), &mut wanted);
                    over.push(Some(column));
                }
                let input = self.lower(input, &wanted)?;
                let (mut columns, mut places) = (Vec::new(), Vec::new());
                let mut add = |expr: SelectExpr, numbers: Option<Numbers>| {
                    let place = Place {
                        name: self.fresh(),
                        at: columns.len(),
                        numbers,
                    };
                    columns.push(SelectColumn {
                        name: Some(place.name.clone()),
                        expr,
                    });
                    place
                };
                for (at, needed) in needed[..middle].iter().enumerate() {
                    places.push(needed.then(|| add(input.column(at), input.place(at).numbers)));
                }
                for column in over {
                    places.push(column.map(|column| {
                        let frame = Frame {
                            by: column.by.iter().map(|by| input.expr(by)).collect(),
                            order: column
                                .order
                                .iter()
                                .map(|(key, direction)| (input.expr(key), *direction))
                                .collect(),
                            unit: column.unit,
                            start: column.start,
                            end: column.end,
                            exclude: Exclude::Nothing,
                            ignore_nulls: false,
                            default: column.default,
                        };
                        let of = column.of.as_ref().map(|of| Box::new(input.expr(of)));
                        add(SelectExpr::Aggregate(column.function, of, Some(Box::new(frame))), None)
                    }));
                }
                Ok(Lowered {
                    node: Rc::new(Node::Window {
                        parent: input.node,
                        columns,
                    }),
                    places,
                    ordered: None,
                })
            }
            Plan::Distinct(input, count) => {
                let mut wanted = needed.to_vec();
                wanted[..*count].fill(true);
                let mut input = self.lower(input, &wanted)?;
                input.node = Rc::new(Node::Distinct {
                    columns: (0..*count).map(|at| input.column(at)).collect(),
                    parent: input.node,
                });
                input.ordered = None;
                Ok(input)
            }
            Plan::Sort(input, keys) => {
                let keys = keys
                    .iter()
                    .map(|(key, direction)| Ok((self.resolved(key)?, *direction)))
                    .filter(|key| !matches!(key, Ok((Expr::Const(_), _))))
                    .collect::<Result<Vec<_>>>()?;
                let mut wanted = needed.to_vec();
                reads(&mut keys.iter().map(|(key, _)| key), &mut wanted);
                let mut input = self.lower(input, &wanted)?;
                if keys.is_empty() || sorted(&input, &keys)? {
                    return Ok(input);
                }
                input.node = Rc::new(Node::Sort {
                    keys: keys
                        .iter()
                        .map(|(key, direction)| (input.expr(key), *direction))
                        .collect(),
                    parent: input.node,
                });
                input.ordered = None;
                Ok(input)
            }
            Plan::Limit(input, limit, offset) => {
                let count = |expr: &Option<Expr>, name: &str| -> Result<Option<u64>> {
                    let Some(expr) = expr else { return Ok(None) };
                    match self.constant(expr)? {
                        Value::Null => Ok(None),
                        Value::Int(count) => match u64::try_from(count) {
                            Ok(count) => Ok(Some(count)),
                            Err(_) => Err(fail("2201W", format!("{name} must not be negative"))),
                        },
                        _ => Err(fail(OUT_OF_RANGE, format!("{name} is a whole number"))),
                    }
                };
                let (limit, offset) = (count(limit, "LIMIT")?, count(offset, "OFFSET")?.unwrap_or(0));
                let mut input = self.lower(input, needed)?;
                if let Some(limit) = limit {
                    input.node = Rc::new(Node::Head {
                        parent: input.node,
                        count: limit.saturating_add(offset),
                    });
                }
                if offset > 0 {
                    input.node = Rc::new(Node::Skip {
                        parent: input.node,
                        count: offset,
                    });
                }
                Ok(input)
            }
            Plan::Combine(op, left, right) => {
                // Rows are the same only if all of their columns are, and have one name.
                let every = vec![true; plan.width()];
                let names: Vec<String> = every.iter().map(|_| self.fresh()).collect();
                let side = |plan: &Plan| -> Result<Lowered> {
                    let lowered = self.lower(plan, &every)?;
                    let columns: Vec<Option<Expr>> = (0..every.len()).map(|at| Some(Expr::Column(at))).collect();
                    Ok(self.selected(lowered, &columns, Some(&names)))
                };
                let (left, right) = (side(left)?, side(right)?);
                let others = right.places.iter().flatten().map(|place| place.numbers);
                let places = left.places.iter().flatten().cloned().zip(others);
                Ok(Lowered {
                    node: Rc::new(Node::Combine {
                        parent: left.node.clone(),
                        other: right.node,
                        op: *op,
                    }),
                    places: places
                        .map(|(place, other)| {
                            Some(Place {
                                numbers: place.numbers.filter(|numbers| other == Some(*numbers)),
                                ..place
                            })
                        })
                        .collect(),
                    ordered: None,
                })
            }
        }
    }

    /// The join that gives the rows for which `test` is true, if it is a sub that one can
    /// answer. With no keys a sub has one answer for every row, and `not in` may be null.
    fn pairing<'t>(&self, test: &'t Expr) -> Option<Pairing<'t>> {
        let (kind, test) = match test {
            Expr::Not(test) => (JoinKind::Anti, &**test),
            test => (JoinKind::Semi, test),
        };
        let Expr::Sub(number, parts) = test else {
            return None;
        };
        match &self.subs[*number].kind {
            SubKind::Exists { keys, .. } if *keys > 0 => {
                let plain = parts[*keys..].iter().all(|part| matches!(part, Expr::Column(_)));
                plain.then_some(Pairing {
                    kind,
                    sub: *number,
                    keys: &parts[..*keys],
                    more: &parts[*keys..],
                })
            }
            SubKind::In if kind == JoinKind::Semi => Some(Pairing {
                kind,
                sub: *number,
                keys: parts,
                more: &[],
            }),
            _ => None,
        }
    }

    /// The rows of `input` that `pairing` gives, with the columns that are `wanted`.
    fn paired(&self, input: Lowered, wanted: &[bool], pairing: &Pairing<'_>) -> Result<Lowered> {
        let sub = &self.subs[pairing.sub];
        let columns = |wanted: &[bool]| -> Vec<Option<Expr>> {
            let column = |(at, wanted): (usize, &bool)| wanted.then_some(Expr::Column(at));
            wanted.iter().enumerate().map(column).collect()
        };
        let left = self.selected(input, &columns(wanted), None);
        let all = vec![true; sub.plan.width()];
        // A sub that gathers its rows may give few, which then leave out most of the input as
        // it is read, so it runs first.
        let right = match gathers(&sub.plan) {
            true => {
                let rows = Rc::new(self.gathered(&sub.plan)?);
                self.lower(&Plan::Rows(rows, sub.plan.width()), &all)?
            }
            false => self.selected(self.lower(&sub.plan, &all)?, &columns(&all), None),
        };
        let keys = pairing.keys.len();
        let (key, rest) = match &sub.kind {
            // The value comes before the keys in the plan, and after them in the test.
            SubKind::In => ((1..keys).chain([0]).collect(), None),
            SubKind::Exists { rest, .. } => ((0..keys).collect::<Vec<_>>(), rest.as_ref()),
            SubKind::Scalar { .. } => unreachable!("`pairing()` gives none"),
        };
        let width = left.places.iter().flatten().count().max(1);
        let extras = sub.plan.width() - keys;
        let rest = rest.map(|rest| -> Result<crate::pair::Rest> {
            let rest = self.resolved(rest)?.moved(&|at| match at.checked_sub(extras) {
                None => width + right.place(keys + at).at,
                Some(more) => match &pairing.more[more] {
                    Expr::Column(at) => left.place(*at).at,
                    _ => unreachable!("`pairing()` takes only columns"),
                },
            });
            Ok(Rc::new(move |row: &dyn Record| Ok(rest.truth(row)? == Some(true))))
        });
        let node = Rc::new(Node::Join {
            by_column: true,
            parent: left.node.clone(),
            other: right.node.clone(),
            kind: pairing.kind,
            left: self
                .all_resolved(pairing.keys)?
                .iter()
                .map(|key| left.expr(key))
                .collect(),
            right: key.iter().map(|at| right.expr(&Expr::Column(*at))).collect(),
            shared: Vec::new(),
            suffix: String::new(),
            rest: rest.transpose()?,
        });
        Ok(Lowered { node, ..left })
    }

    /// `input` with a row of `columns`, which are resolved, in place of each of its rows.
    /// They are called `names`, or have names that no other column has.
    fn selected(&self, input: Lowered, columns: &[Option<Expr>], names: Option<&[String]>) -> Lowered {
        let (mut chosen, mut places) = (Vec::new(), Vec::new());
        for (number, column) in columns.iter().enumerate() {
            places.push(column.as_ref().map(|column| {
                let place = Place {
                    name: names.map_or_else(|| self.fresh(), |names| names[number].clone()),
                    at: chosen.len(),
                    numbers: input.numbers(column),
                };
                chosen.push(SelectColumn {
                    name: Some(place.name.clone()),
                    expr: input.expr(column),
                });
                place
            }));
        }
        if chosen.is_empty() {
            chosen.push(SelectColumn {
                name: Some(self.fresh()),
                expr: input.expr(&expr::null()),
            });
        }
        Lowered {
            node: Rc::new(Node::Select {
                parent: input.node,
                columns: chosen,
            }),
            places,
            ordered: None,
        }
    }

    /// Rows of `width` columns that `rows` makes.
    fn source(&self, width: usize, rows: Generator) -> Lowered {
        let names: Vec<String> = (0..width).map(|_| self.fresh()).collect();
        let places = names.iter().enumerate().map(|(at, name)| {
            Some(Place {
                name: name.clone(),
                at,
                numbers: None,
            })
        });
        Lowered {
            places: places.collect(),
            node: generated(names, rows),
            ordered: None,
        }
    }

    /// The values of `generate_series()`.
    fn series(&self, parts: &[Expr]) -> Result<Generator> {
        let start = self.constant(&parts[0])?;
        let end = self.constant(&parts[1])?;
        let step = match parts.get(2) {
            Some(step) => self.constant(step)?,
            None => Value::Int(1),
        };
        let none = matches!(step, Value::Null) || matches!(start, Value::Null) || matches!(end, Value::Null);
        let zero = match &step {
            Value::Int(_) => Value::Int(0),
            _ => value::cast(&value::text("0 seconds"), Type::Interval)?,
        };
        let ascending = match none {
            true => true,
            false => match value::order(&step, &zero)? {
                Some(std::cmp::Ordering::Equal) | None => {
                    return Err(fail("22023", "step size cannot equal zero"));
                }
                Some(order) => order.is_gt(),
            },
        };
        Ok(Rc::new(move |give| {
            if none {
                return Ok(());
            }
            let mut at = start.clone();
            let mut count = 0;
            loop {
                let past = match value::order(&at, &end)? {
                    Some(order) => order != std::cmp::Ordering::Equal && order.is_gt() == ascending,
                    None => true,
                };
                if past || !give(vec![at.clone()])? {
                    break;
                }
                count += 1;
                crate::io::check_at(count)?;
                at = value::arithmetic(Op::Add, &at, &step)?;
            }
            Ok(())
        }))
    }
}

/// `exprs`, which are resolved, for `row`.
fn evaluated(exprs: &[Expr], row: &dyn Record) -> Result<Vec<Value<'static>>> {
    exprs.iter().map(|expr| Ok(expr.value(row)?.owned())).collect()
}

/// Says which table an error of the store is about.
fn named(table: &str) -> impl Fn(anyhow::Error) -> anyhow::Error + '_ {
    move |error| match error.downcast_ref::<SqlError>() {
        Some(_) => error,
        None => anyhow::anyhow!("{table}: {error:#}"),
    }
}

/// Whether the rows of `input` are in the order of `keys` as they come: by the fields of
/// the table's key, of which those that a test makes one value may be passed over.
fn sorted(input: &Lowered, keys: &[(Expr, crate::sort::Direction)]) -> Result<bool> {
    let Some((table, tests)) = &input.ordered else {
        return Ok(false);
    };
    if matches!(table.plan(tests, &Choice::Auto)?, Way::Index(_)) {
        return Ok(false);
    }
    let mut fixed = Vec::new();
    for test in tests {
        if let native::Expr::Binary(native::Op::Eq, a, b) = test {
            match (&**a, &**b) {
                (native::Expr::Column(_), native::Expr::Column(_)) => {}
                (native::Expr::Column(name), other) | (other, native::Expr::Column(name))
                    if *other != native::Expr::Nil =>
                {
                    fixed.push(name)
                }
                _ => {}
            }
        }
    }
    let mut key = table.schema.key.iter();
    for (wanted, direction) in keys {
        let Expr::Column(at) = wanted else { return Ok(false) };
        let wanted = &input.place(*at).name;
        if fixed.contains(&wanted) {
            continue;
        }
        loop {
            match key.next() {
                Some(name) if name == wanted && !direction.descending => break,
                Some(name) if fixed.contains(&name) => {}
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

/// The source of nodes that read none, as `Node::Stored` describes.
fn nothing() -> Rc<Node> {
    Rc::new(Node::Source(Source {
        format: Some(Format::Json),
        ..Default::default()
    }))
}

fn generated(fields: Vec<String>, rows: Generator) -> Rc<Node> {
    Rc::new(Node::Generated {
        parent: nothing(),
        fields,
        rows,
    })
}

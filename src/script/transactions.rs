//! `transactions(shop, { billing = ..., ledger = ... })`: a manager of transactions that
//! several stores and databases take part in, where all of it commits or none does.
//!
//! Glossary:
//!   manager      what `transactions()` gives. Its store, `shop`, holds its decisions
//!   participant  a store or database that takes part: an object with the methods
//!                `prepare(id, work, ...)`, `commit(id)`, `rollback(id)` and `prepared()`, as
//!                a store and what `connect()` gives are. The last two can be called again
//!   branch       the part of a transaction in one participant, prepared there by an id that
//!                begins with the id of the manager's store
//!   decision     the rows of `DECISIONS` in the store, one for each branch to commit. They
//!                are in the same commit as what the transaction wrote to the store
//!
//! A transaction prepares its branches, commits the store with its decision, and then commits
//! the branches. A branch that is prepared with no decision is to be rolled back, as the
//! transaction never committed. `recover()` finishes what a crash or a lost connection left.
//!
//! NOTE: each step must be on disk, and confirmed by mirrors, before the next. A commit
//! within a server is neither when it returns, so `settled()` goes between them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use mlua::{
    AnyUserData, FromLuaMulti, Function, IntoLuaMulti, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods,
    Value,
};

use super::database::LuaDatabase;
use super::peer;
use super::remote::plain;
use super::store::{dispatched, failed, LuaStore};
use crate::schema::{Kind, Schema, Type};
use crate::store::{self, Put, Store};
use crate::value::Value as Field;

/// The table of decisions. Nobody but the manager is shown it; see `store::hidden()`.
const DECISIONS: &str = ":transactions";

struct Manager {
    store: Arc<Store>,
    participants: BTreeMap<String, Value>,
    /// The branches that are committed, whose decisions the next commit removes.
    done: RefCell<BTreeSet<String>>,
    running: Cell<bool>,
}

impl Drop for Manager {
    fn drop(&mut self) {
        if !self.done.borrow().is_empty() && !self.store.is_mirror() {
            // Decisions that stay are removed by the next `recover()`.
            let _ = self.store.transaction(|| self.clean());
        }
    }
}

/// What `run()` gives its function.
#[derive(Clone)]
struct Running {
    manager: Rc<Manager>,
    id: String,
    branches: Rc<RefCell<Vec<Branch>>>,
    open: Rc<Cell<bool>>,
    /// The first failure to prepare a branch, after which the transaction cannot commit.
    failed: Rc<RefCell<Option<mlua::Error>>>,
}

#[derive(Clone)]
struct Branch {
    id: String,
    participant: String,
}

/// What `recover()` did.
#[derive(Default)]
struct Recovered {
    committed: usize,
    rolled_back: usize,
    /// What failed, by the participant.
    errors: BTreeMap<String, String>,
}

/// The first line of `error`, without the stack trace of a Lua function.
fn first_line(error: &mlua::Error) -> String {
    plain(error).lines().next().unwrap_or_default().to_string()
}

/// Returns once every commit so far is on disk, and confirmed if it waits for mirrors.
fn settled() -> Result<()> {
    store::log::sync_pending().context("cannot sync a store's log")?;
    store::mirror::settle()
}

impl Manager {
    fn call<R: FromLuaMulti>(&self, participant: &str, method: &str, arguments: impl IntoLuaMulti) -> mlua::Result<R> {
        match self.participants.get(participant) {
            Some(Value::UserData(object)) => object.call_method(method, arguments),
            Some(Value::Table(object)) => object.call_method(method, arguments),
            _ => Err(mlua::Error::runtime(format!(
                "no participant is called \"{participant}\""
            ))),
        }
    }

    fn table(&self) -> Result<Arc<store::Table>> {
        if let Some(table) = self.store.find(DECISIONS).filter(|table| !self.store.is_bare(table)) {
            return Ok(table);
        }
        let schema = Schema {
            fields: vec![
                ("branch".to_string(), Type::new(Kind::Text)),
                ("participant".to_string(), Type::new(Kind::Text)),
            ],
            key: vec!["branch".to_string()],
            ..Schema::default()
        };
        self.store.table(DECISIONS, Arc::new(schema))
    }

    /// The branches to commit.
    fn decided(&self) -> Result<Vec<Branch>> {
        let mut decided = Vec::new();
        self.table()?.scan(|_, row| {
            let [Field::Str(id), Field::Str(participant)] = row else {
                bail!("a decision is two texts");
            };
            decided.push(Branch {
                id: id.to_string(),
                participant: participant.to_string(),
            });
            Ok(true)
        })?;
        let done = self.done.borrow();
        decided.retain(|branch| !done.contains(&branch.id));
        Ok(decided)
    }

    /// Removes the decisions of the branches that are committed.
    fn clean(&self) -> Result<()> {
        let table = self.table()?;
        for id in self.done.borrow().iter() {
            let key = table.key(&[Field::Str(id.as_str().into()), Field::Null])?;
            self.store.delete(&table, key)?;
        }
        Ok(())
    }

    /// Commits `branches`, whose decision stands, and gives what failed by participant.
    fn commit(&self, branches: Vec<Branch>) -> (usize, BTreeMap<String, String>) {
        let mut errors = BTreeMap::new();
        let mut committed = Vec::new();
        for Branch { id, participant } in branches {
            match self.call::<Value>(&participant, "commit", id.as_str()) {
                Ok(_) => committed.push(id),
                Err(error) => {
                    errors.insert(participant, first_line(&error));
                }
            }
        }
        let count = committed.len();
        match settled() {
            Ok(()) => self.done.borrow_mut().extend(committed),
            Err(error) if count > 0 => {
                errors.insert("a commit".to_string(), format!("{error:#}"));
                return (0, errors);
            }
            Err(_) => {}
        }
        (count, errors)
    }

    /// `tm:run(fn)`: calls `fn` with a `Running` as one transaction of the store and of each
    /// participant it uses, and gives what it gives.
    fn run(self: &Rc<Manager>, body: &Function) -> mlua::Result<MultiValue> {
        let failed = failed("run");
        let begin = || -> Result<()> {
            ensure!(!self.running.get(), "a transaction of this manager is running already");
            ensure!(!self.store.is_mirror(), "the store is a mirror, which takes no writes");
            ensure!(
                !self.store.in_transaction(),
                "a transaction with participants cannot run within another transaction"
            );
            self.table()?;
            // NOTE: nothing of the store may wait to be confirmed while the transaction
            // runs, as `settled()` within it could then undo commits before it.
            settled()
        };
        begin().map_err(&failed)?;
        let tx = Running {
            manager: self.clone(),
            id: format!("{:032x}-{:016x}", self.store.id(), store::new_id() as u64),
            branches: Rc::default(),
            open: Rc::new(Cell::new(true)),
            failed: Rc::default(),
        };
        self.running.set(true);
        let mut decided = false;
        let mut raised = None;
        let outcome = self.store.transaction(|| {
            let body = || -> mlua::Result<MultiValue> {
                let values = body.call::<MultiValue>(tx.clone())?;
                match tx.failed.borrow_mut().take() {
                    Some(error) => Err(error),
                    None => Ok(values),
                }
            };
            let values = body().map_err(|error| {
                raised = Some(error);
                anyhow!("the transaction failed")
            })?;
            settled()?;
            self.clean()?;
            let table = self.table()?;
            for Branch { id, participant } in tx.branches.borrow().iter() {
                let row = vec![Field::Str(id.clone().into()), Field::Str(participant.clone().into())];
                self.store.put(&table, row.into(), Put::Insert)?;
            }
            decided = true;
            Ok(values)
        });
        tx.open.set(false);
        self.running.set(false);
        let branches = tx.branches.take();
        let outcome = outcome.and_then(|values| {
            store::log::sync_pending().context("cannot sync the store's log")?;
            self.store.settle()?;
            Ok(values)
        });
        match outcome {
            Ok(values) => {
                self.done.borrow_mut().clear();
                let (_, errors) = self.commit(branches);
                for (participant, error) in errors {
                    eprintln!(
                        "hawk: warning: the transaction {} is committed, and {participant} has yet to commit \
                         its part, which recover() tries again: {error}",
                        tx.id
                    );
                }
                dispatched(&self.store, Ok(values))
            }
            Err(error) => {
                if decided {
                    // The log may hold the decision, so `recover()` finds out what stands.
                    if let Err(error) = self.recover() {
                        eprintln!("hawk: warning: the transaction {} is to be recovered: {error:#}", tx.id);
                    }
                } else {
                    for Branch { id, participant } in branches {
                        // One that cannot be reached is left to `recover()`.
                        let _ = self.call::<Value>(&participant, "rollback", id);
                    }
                }
                Err(raised.unwrap_or_else(|| failed(error)))
            }
        }
    }

    /// Commits the branches that were decided on, and rolls back the others that this
    /// manager prepared.
    fn recover(&self) -> Result<Recovered> {
        ensure!(!self.running.get(), "a transaction of this manager is running");
        let mut recovered = Recovered::default();
        if self.store.is_mirror() {
            return Ok(recovered);
        }
        settled()?;
        let decided = self.decided()?;
        let kept: BTreeSet<String> = decided.iter().map(|branch| branch.id.clone()).collect();
        (recovered.committed, recovered.errors) = self.commit(decided);
        let ours = format!("{:032x}-", self.store.id());
        let mut orphans = Vec::new();
        for participant in self.participants.keys() {
            match self.call::<Vec<Table>>(participant, "prepared", ()) {
                Ok(prepared) => {
                    for prepared in prepared {
                        let id: String = prepared.get("id").map_err(|error| anyhow!("{participant}: {error}"))?;
                        if id.starts_with(&ours) && !kept.contains(&id) {
                            orphans.push((participant, id));
                        }
                    }
                }
                Err(error) => {
                    recovered.errors.insert(participant.clone(), first_line(&error));
                }
            }
        }
        if !self.done.borrow().is_empty() {
            self.store.transaction(|| self.clean())?;
            self.done.borrow_mut().clear();
        }
        if orphans.is_empty() {
            return Ok(recovered);
        }
        // A mirror may have a decision that was undone here. Once enough mirrors have a later
        // commit, none that has the decision can be promoted, so it can no longer stand.
        self.store.seek(DECISIONS, self.store.lsn());
        self.store.save()?;
        settled()?;
        for (participant, id) in orphans {
            match self.call::<Value>(participant, "rollback", id) {
                Ok(_) => recovered.rolled_back += 1,
                Err(error) => {
                    recovered.errors.insert(participant.clone(), first_line(&error));
                }
            }
        }
        Ok(recovered)
    }
}

impl UserData for Running {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `tx:with("billing", function() ... end, ...)`: prepares the function's writes in the
        // participant, and gives what it returns. What follows the function is passed on. If
        // it fails, so does the transaction, also when the program catches the error.
        methods.add_method("with", |lua, this, (name, work, rest): (String, Value, MultiValue)| {
            if !this.open.get() {
                return Err(mlua::Error::runtime("with: the transaction has ended"));
            }
            let id = format!("{}-{}", this.id, this.branches.borrow().len() + 1);
            if this.manager.participants.contains_key(&name) {
                // It may be prepared also if the call fails, e.g. as the reply is lost.
                this.branches.borrow_mut().push(Branch {
                    id: id.clone(),
                    participant: name.clone(),
                });
            }
            let mut arguments = (id, work).into_lua_multi(lua)?;
            arguments.extend(rest);
            let prepared = this.manager.call::<MultiValue>(&name, "prepare", arguments);
            if let Err(error) = &prepared {
                this.failed.borrow_mut().get_or_insert_with(|| error.clone());
            }
            prepared
        });
    }
}

/// What `transactions()` gives.
struct LuaManager(Rc<Manager>);

impl UserData for LuaManager {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("run", |_, this, body: Function| this.0.run(&body));
        // `tm:recover()`: finishes what earlier transactions left. Gives how many branches it
        // `committed` and `rolled_back`, and `errors`, the failures by participant.
        methods.add_method("recover", |lua, this, ()| {
            let recovered = this.0.recover().map_err(failed("recover"))?;
            let result = lua.create_table()?;
            result.set("committed", recovered.committed)?;
            result.set("rolled_back", recovered.rolled_back)?;
            result.set("errors", recovered.errors)?;
            dispatched(&this.0.store, Ok(result))
        });
        // `tm:pending()`: the branches that are decided on and not yet known to be committed,
        // each with its `id` and `participant`.
        methods.add_method("pending", |lua, this, ()| {
            let list = lua.create_table()?;
            if this.0.store.is_mirror() {
                return Ok(list);
            }
            for branch in this.0.decided().map_err(failed("pending"))? {
                let item = lua.create_table()?;
                item.set("id", branch.id)?;
                item.set("participant", branch.participant)?;
                list.push(item)?;
            }
            Ok(list)
        });
    }
}

/// Fails if `participant` cannot take part in the transactions of `store`.
fn fits(store: &Arc<Store>, name: &str, participant: &Value) -> mlua::Result<()> {
    let refused = |why: &str| Err(mlua::Error::runtime(format!("transactions: {name} {why}")));
    match participant {
        Value::UserData(object) => {
            if let Ok(other) = object.borrow::<LuaStore>() {
                if Arc::ptr_eq(&other.store, store) {
                    return refused("is the store that holds the decisions, which the function writes to directly");
                }
                return Ok(());
            }
            if object.is::<LuaDatabase>() {
                return Ok(());
            }
            match peer::pipelined(object) {
                Some(false) => Ok(()),
                Some(true) => refused("is pipelined, and each step has to wait for the one before"),
                None => refused("is not a store, nor what connect() gives"),
            }
        }
        Value::Table(object) => {
            for method in ["prepare", "commit", "rollback", "prepared"] {
                if !object.get::<Value>(method)?.is_function() {
                    return refused(&format!("has no function called {method}"));
                }
            }
            Ok(())
        }
        _ => refused("is not a store, what connect() gives, nor a table of functions"),
    }
}

/// Gives the program `transactions()`.
pub(super) fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    env.set(
        "transactions",
        lua.create_function(|_, (shop, given): (AnyUserData, Table)| {
            let store = match shop.borrow::<LuaStore>() {
                Ok(shop) => shop.store.clone(),
                Err(_) => return Err(mlua::Error::runtime("transactions: expected a store, as store() makes")),
            };
            let mut participants = BTreeMap::new();
            for pair in given.pairs::<String, Value>() {
                let (name, participant) = pair?;
                fits(&store, &name, &participant)?;
                participants.insert(name, participant);
            }
            let manager = Rc::new(Manager {
                store,
                participants,
                done: RefCell::default(),
                running: Cell::new(false),
            });
            let recovered = manager.recover().map_err(failed("transactions"))?;
            for (participant, error) in recovered.errors {
                eprintln!("hawk: warning: transactions: {participant} cannot be recovered yet: {error}");
            }
            Ok(LuaManager(manager))
        })?,
    )
}

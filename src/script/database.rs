//! `connect("postgres://ann:secret@db/shop")` and `connect("mysql://...")` in Lua; see
//! `database`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use mlua::{Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value, Variadic};

use super::plan::Session;
use super::row::from_lua;
use super::store::failed;
use super::stream::Stream;
use crate::database::{Answer, Database};
use crate::record::Layout;
use crate::value::Value as Field;

/// What `connect()` gives for a database.
pub(super) struct LuaDatabase {
    database: RefCell<Database>,
    session: Rc<Session>,
}

impl LuaDatabase {
    pub fn connect(session: &Rc<Session>, url: &str, options: Option<Table>) -> mlua::Result<LuaDatabase> {
        let mut timeout = crate::wire::client::TIMEOUT;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            match pair? {
                (name, value) if name == "timeout" => {
                    timeout = crate::server::interval(&value.to_string()?).map_err(failed("connect"))?
                }
                (name, _) => {
                    return Err(mlua::Error::runtime(format!(
                        "connect: no option for a database is called \"{name}\""
                    )))
                }
            }
        }
        let database = Database::connect(url, timeout.max(Duration::from_millis(1))).map_err(failed("connect"))?;
        Ok(LuaDatabase {
            database: RefCell::new(database),
            session: session.clone(),
        })
    }

    fn run(&self, method: &str, sql: &str, params: Variadic<Value>) -> mlua::Result<Answer> {
        let params = params
            .into_iter()
            .map(|value| from_lua(value, 0))
            .collect::<anyhow::Result<Vec<Field<'static>>>>()
            .map_err(failed(method))?;
        self.database.borrow_mut().run(sql, &params).map_err(failed(method))
    }
}

impl UserData for LuaDatabase {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `db:query("select * from orders where qty > $1", 5)`: the rows as a stream, which is
        // read whole. MySQL writes a parameter as `?`.
        methods.add_method("query", |_, this, (sql, params): (String, Variadic<Value>)| {
            let answer = this.run("query", &sql, params)?;
            match answer.columns {
                Some(columns) => Ok(Stream::held(&this.session, Layout::named(columns), answer.rows)),
                None => Err(mlua::Error::runtime(
                    "query: the statement gives no rows; execute() runs one that does not",
                )),
            }
        });
        // `db:execute("delete from orders where id = $1", 5)`: how many rows it changed.
        methods.add_method("execute", |_, this, (sql, params): (String, Variadic<Value>)| {
            this.run("execute", &sql, params).map(|answer| answer.changed)
        });
        // `db:transaction(fn)`: calls `fn`, whose statements commit if it returns and are
        // rolled back if it fails. Gives what `fn` gives.
        methods.add_method("transaction", |_, this, body: Function| {
            let failed = failed("transaction");
            this.database.borrow_mut().begin().map_err(&failed)?;
            let outcome = body.call::<MultiValue>(()).and_then(|values| {
                this.database.borrow_mut().commit().map_err(&failed)?;
                Ok(values)
            });
            if outcome.is_err() {
                this.database.borrow_mut().rollback();
            }
            outcome
        });
        // `db:prepare(id, fn, ...)`, `commit(id)`, `rollback(id)` and `prepared()`, as a store
        // has, so that a database takes part in `transactions()`.
        methods.add_method(
            "prepare",
            |_, this, (id, body, rest): (String, Function, MultiValue)| {
                let failed = failed("prepare");
                this.database.borrow_mut().begin_prepared(&id).map_err(&failed)?;
                let outcome = body.call::<MultiValue>(rest).and_then(|values| {
                    this.database.borrow_mut().prepare(&id).map_err(&failed)?;
                    Ok(values)
                });
                if outcome.is_err() {
                    this.database.borrow_mut().abandon(&id);
                }
                outcome
            },
        );
        for (method, commit) in [("commit", true), ("rollback", false)] {
            methods.add_method(method, move |_, this, id: String| {
                this.database.borrow_mut().settle(&id, commit).map_err(failed(method))
            });
        }
        methods.add_method("prepared", |lua, this, ()| {
            let list = lua.create_table()?;
            for id in this.database.borrow_mut().prepared().map_err(failed("prepared"))? {
                list.push(prepared(lua, id)?)?;
            }
            Ok(list)
        });
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(this.database.borrow().name())
        });
    }
}

fn prepared(lua: &Lua, id: String) -> mlua::Result<Table> {
    let item = lua.create_table()?;
    item.set("id", id)?;
    Ok(item)
}

//! `server:crud()`: the routes that serve the rows of a store's table over HTTP.
//!
//! Glossary:
//!   base     the path given to `crud()`, which lists and adds rows, e.g. `/orders`
//!   keyed    the base followed by one segment for each key field, e.g. `/orders/5`
//!   prefer   a preference of the `Prefer` header, e.g. `return=minimal`
//!   tag      a row's `ETag`, which changes whenever the row does; see `store::tag()`
//!
//! | route         | does                                                          |
//! | ------------- | ------------------------------------------------------------- |
//! | `GET base`    | the rows, paged by `limit` and `offset`                       |
//! | `GET keyed`   | the row, or 404                                               |
//! | `POST base`   | adds the row or rows of the body in one transaction: 201, 409 |
//! | `PUT keyed`   | adds or replaces the row                                      |
//! | `PATCH keyed` | changes the fields the body gives, or 404                     |
//! | `DELETE keyed`| removes the row: 204, or 404                                  |
//!
//! The prefers taken are `return=representation|minimal|headers-only`, `count=exact`
//! on `GET base`, and `tx=rollback`, which answers a write as if it were made but
//! undoes it. `Preference-Applied` lists those a response honours. A row that does
//! not fit the schema is answered with 422, as any handler's is.

use std::cell::RefCell;
use std::sync::Arc;

use mlua::{AnyUserData, Function, Lua, ObjectLike, Table, Value};

use super::serve::{content_range, counted, preferences, refused, respond};
use super::store::{failed, incoming, LuaTable, LuaView};
use super::stream::Stream;
use crate::native::{Expr, Op};
use crate::schema::Schema;
use crate::store::{self, Put, Row};
use crate::value::Value as Field;

/// A route: its method, whether its path is keyed, and its handler.
pub(super) type Route = (&'static str, bool, Function);

/// What `routes()` gives: the table's name, its schema, the names of its key fields
/// in the order the keyed path has them, and the routes.
pub(super) struct Routes {
    pub name: String,
    pub schema: Arc<Schema>,
    pub key: Vec<String>,
    pub routes: Vec<Route>,
}

/// The error that a write's transaction fails with when a key is taken.
const CONFLICT: &str = "hawk: a row has this key";

/// The start of the error that a write's transaction fails with when a unique index's
/// values are taken. `Taken` follows it, which names the index's fields.
const TAKEN: &str = "hawk: taken: ";

/// The error of a write to the table `name`, which keeps a unique index's `Taken` for
/// `conflicted()`.
fn write_failed(name: &str) -> impl Fn(anyhow::Error) -> mlua::Error + '_ {
    move |error| match error.downcast_ref::<store::Taken>() {
        Some(taken) => mlua::Error::runtime(format!("{TAKEN}{taken}")),
        None => failed(name)(error),
    }
}

/// `written`, where a write refused as a key or a unique index's values are taken is
/// answered with 409.
fn conflicted(lua: &Lua, written: mlua::Result<Value>) -> mlua::Result<Value> {
    match written {
        Err(mlua::Error::RuntimeError(message)) if message == CONFLICT => refused(lua, 409, "a row has this key"),
        Err(mlua::Error::RuntimeError(message)) if message.starts_with(TAKEN) => {
            refused(lua, 409, &message[TAKEN.len()..])
        }
        written => written,
    }
}

/// The error that undoes the transaction of a write made with `tx=rollback`.
const ROLLBACK: &str = "hawk: rolled back as the request preferred";

/// What a request's headers ask of a response.
struct Asked {
    returning: Option<String>,
    count: bool,
    rollback: bool,
    if_match: Option<String>,
    if_none_match: Option<String>,
}

impl Asked {
    fn of(req: &Table) -> mlua::Result<Asked> {
        let headers: Table = req.get("headers")?;
        let mut asked = Asked {
            returning: None,
            count: false,
            rollback: false,
            if_match: headers.get("if-match")?,
            if_none_match: headers.get("if-none-match")?,
        };
        for (name, value) in preferences(headers.get::<Option<String>>("prefer")?.as_deref()) {
            match (name.as_str(), value.as_str()) {
                ("return", "representation" | "minimal" | "headers-only") => asked.returning = Some(value),
                ("count", "exact") => asked.count = true,
                ("tx", "rollback") => asked.rollback = true,
                _ => {}
            }
        }
        Ok(asked)
    }

    /// The `Preference-Applied` header for the prefers a write honours.
    fn applied(&self) -> Vec<(String, String)> {
        let mut applied = Vec::new();
        if let Some(returning) = &self.returning {
            applied.push(format!("return={returning}"));
        }
        if self.rollback {
            applied.push("tx=rollback".to_string());
        }
        match applied.is_empty() {
            true => Vec::new(),
            false => vec![("preference-applied".to_string(), applied.join(", "))],
        }
    }

    /// Whether the response leaves out the rows.
    fn minimal(&self) -> bool {
        matches!(self.returning.as_deref(), Some("minimal" | "headers-only"))
    }
}

/// Whether `header`, an `If-Match` or `If-None-Match`, names `tag`.
fn names(header: &str, tag: &str) -> bool {
    header
        .split(',')
        .map(str::trim)
        .any(|given| given == "*" || given == tag || given.strip_prefix("W/") == Some(tag))
}

/// The path of `row`: `base` and the text of each key field, percent-encoded.
fn location(base: &str, table: &store::Table, row: &Row) -> String {
    let mut path = base.trim_end_matches('/').to_string();
    for name in &table.schema.key {
        let at = table.schema.fields.iter().position(|(field, _)| field == name);
        let text = at.map(|at| row[at].text().into_owned()).unwrap_or_default();
        path.push('/');
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => path.push(byte as char),
                _ => path.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    path
}

/// Runs `body` in a transaction of the table's store, which `rollback` undoes once
/// `body` has given its response.
fn writing(this: &LuaTable, rollback: bool, body: impl FnOnce() -> mlua::Result<Value>) -> mlua::Result<Value> {
    let kept = RefCell::new(None);
    let result = this.atomically(|| {
        let value = body()?;
        if !rollback {
            return Ok(value);
        }
        *kept.borrow_mut() = Some(value);
        Err(mlua::Error::runtime(ROLLBACK))
    });
    match result {
        Err(mlua::Error::RuntimeError(message)) if message == ROLLBACK => {
            Ok(kept.into_inner().expect("the body gave a response"))
        }
        result => result,
    }
}

/// `count` from the query string's `name`, or `None` if it has none.
fn count(query: &Table, name: &str) -> std::result::Result<Option<u64>, String> {
    let wrong = || format!("{name} is a count, e.g. {name}=10");
    match query.get::<Value>(name).map_err(|_| wrong())? {
        Value::Nil => Ok(None),
        Value::Integer(count) if count >= 0 => Ok(Some(count as u64)),
        Value::String(text) => text
            .to_str()
            .ok()
            .and_then(|text| text.parse().ok())
            .map(Some)
            .ok_or_else(wrong),
        _ => Err(wrong()),
    }
}

/// A test that passes the rows whose field `name` is `value`, a value of the query
/// string converted to the field's type, and the native expression the test agrees
/// with, where there is one; see `Closure::Exact`. Gives why, as text, if `name` is
/// not a field of `schema` or `value` does not fit it.
#[allow(clippy::type_complexity)]
fn equal(
    schema: &Schema,
    name: &str,
    value: Value,
) -> std::result::Result<
    (
        Box<dyn Fn(crate::record::Row<'_>) -> anyhow::Result<bool>>,
        Option<Expr>,
    ),
    String,
> {
    let Some(at) = schema.fields.iter().position(|(field, _)| field == name) else {
        return Err(format!(
            "a table's rows take limit, offset and their fields, not \"{name}\""
        ));
    };
    let given = super::row::from_lua(value, 1).map_err(|error| format!("{name}: {error}"))?;
    let value = schema.fields[at]
        .1
        .converted(given)
        .map_err(|message| format!("{name} {message}"))?;
    // Values are equal where their indexed forms are, as an integer and a float of the
    // same value are. A decimal, such as the query's 6.0, is compared as the nearest
    // float.
    let float = |value: Field<'static>| match crate::scalar::float(&value) {
        Some(float) => Field::Float(float),
        None => value,
    };
    let value = float(value);
    let mut wanted = Vec::new();
    store::codec::indexed(&mut wanted, &value).map_err(|error| format!("{name}: {error}"))?;
    let constant = match &value {
        Field::Null => Some(Expr::Nil),
        Field::Bool(bool) => Some(Expr::Bool(*bool)),
        Field::Int(int) => Some(Expr::Int(*int)),
        Field::Float(float) => Some(Expr::Float(*float)),
        Field::Str(text) | Field::Text(text) => Some(Expr::Text(text.to_string())),
        _ => None,
    };
    let expr =
        constant.map(|constant| Expr::Binary(Op::Eq, Box::new(Expr::Column(name.to_string())), Box::new(constant)));
    let test = move |row: crate::record::Row<'_>| {
        let mut held = Vec::new();
        Ok(store::codec::indexed(&mut held, &float(row.at(at).owned())).is_ok() && held == wanted)
    };
    Ok((Box::new(test), expr))
}

/// The rows of `whole` that `req`'s query asks for, paged by `limit` and `offset`,
/// with `filter` giving the stream that a query field's value keeps, or why it cannot.
fn listed(
    lua: &Lua,
    req: &Table,
    mut whole: Stream,
    filter: &dyn Fn(Stream, &str, Value) -> Result<Stream, String>,
) -> mlua::Result<Value> {
    let asked = Asked::of(req)?;
    let query: Table = req.get("query")?;
    for pair in query.pairs::<String, Value>() {
        let (name, value) = pair?;
        if name == "limit" || name == "offset" {
            continue;
        }
        match filter(whole, &name, value) {
            Ok(kept) => whole = kept,
            Err(message) => return refused(lua, 400, &message),
        }
    }
    let (limit, offset) = match (count(&query, "limit"), count(&query, "offset")) {
        (Ok(limit), Ok(offset)) => (limit, offset.unwrap_or(0)),
        (Err(message), _) | (_, Err(message)) => return refused(lua, 400, &message),
    };
    let mut stream = whole.skip(offset);
    if let Some(limit) = limit {
        stream = stream.head(limit);
    }
    let mut headers = Vec::new();
    if asked.count {
        let total = counted(&whole)?;
        headers.push(("content-range".to_string(), content_range(offset, limit, total)));
        headers.push(("preference-applied".to_string(), "count=exact".to_string()));
    }
    respond(lua, 200, headers, Value::UserData(lua.create_userdata(stream)?))
}

/// The routes that `server:crud(base, view)` adds for a view: `GET base` alone, as a
/// view is read only. A view is filtered by its function, so a query field other than
/// `limit` and `offset` is answered with 400.
fn view_routes(lua: &Lua, view: &AnyUserData) -> mlua::Result<Routes> {
    let name = view.borrow::<LuaView>()?.name.clone();
    let this = view.clone();
    let list = lua.create_function(move |lua, req: Table| {
        let this = this.borrow::<LuaView>()?;
        let whole = this.stream()?.borrow::<Stream>()?.clone();
        let refuse = |_: Stream, field: &str, _: Value| -> Result<Stream, String> {
            Err(format!(
                "{}: a view is filtered by its function, not by {field}",
                this.name
            ))
        };
        listed(lua, &req, whole, &refuse)
    })?;
    Ok(Routes {
        name,
        schema: Arc::new(Schema::default()),
        key: Vec::new(),
        routes: vec![("GET", false, list)],
    })
}

/// The routes that `server:crud(base, table)` adds; see the module's table.
pub(super) fn routes(lua: &Lua, table: &AnyUserData, base: &str) -> mlua::Result<Routes> {
    if table.is::<LuaView>() {
        return view_routes(lua, table);
    }
    let (name, schema) = {
        let this = table
            .borrow::<LuaTable>()
            .map_err(|_| mlua::Error::runtime("crud: expected a table of a store, as shop:table() makes"))?;
        (this.table.name.clone(), this.table.schema.clone())
    };
    let key = schema.key.clone();
    let mut routes: Vec<Route> = Vec::new();

    let this = table.clone();
    routes.push((
        "GET",
        false,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let whole = this.stream(crate::store::plan::Choice::Auto)?;
            let schema = this.table.schema.clone();
            let filter = move |whole: Stream, name: &str, value: Value| -> Result<Stream, String> {
                let (test, expr) = equal(&schema, name, value)?;
                Ok(whole.tested(test, expr))
            };
            listed(lua, &req, whole, &filter)
        })?,
    ));

    let this = table.clone();
    routes.push((
        "GET",
        true,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let asked = Asked::of(&req)?;
            let key = this.key(Value::Table(req.get("params")?))?;
            let Some(row) = this.store.get(&this.table, &key).map_err(failed(&this.table.name))? else {
                return refused(lua, 404, "no row has this key");
            };
            let tag = store::tag(&row);
            let headers = vec![("etag".to_string(), tag.clone())];
            if asked.if_none_match.is_some_and(|given| names(&given, &tag)) {
                return respond(lua, 304, headers, Value::Nil);
            }
            respond(lua, 200, headers, this.object(lua, &row)?)
        })?,
    ));

    let this = table.clone();
    let path = base.to_string();
    routes.push((
        "POST",
        false,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let asked = Asked::of(&req)?;
            let body: mlua::LuaString = req.get("body")?;
            let one = body.as_bytes().iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{');
            let rows = incoming(req.call_method("rows", ())?)?;
            let written = writing(&this, asked.rollback, || {
                let mut made = Vec::with_capacity(rows.len());
                for row in rows {
                    let row = this.filled(row, None)?;
                    let key = this.table.key(&row).map_err(failed(&this.table.name))?;
                    if this
                        .store
                        .get(&this.table, &key)
                        .map_err(failed(&this.table.name))?
                        .is_some()
                    {
                        return Err(mlua::Error::runtime(CONFLICT));
                    }
                    this.store
                        .put(&this.table, row.clone(), Put::Insert)
                        .map_err(write_failed(&this.table.name))?;
                    made.push(row);
                }
                let mut headers = asked.applied();
                if let [row] = made.as_slice() {
                    headers.push(("location".to_string(), location(&path, &this.table, row)));
                    headers.push(("etag".to_string(), store::tag(row)));
                }
                if asked.minimal() {
                    return respond(lua, 201, headers, Value::Nil);
                }
                let objects: Vec<Value> = made
                    .iter()
                    .map(|row| this.object(lua, row))
                    .collect::<mlua::Result<_>>()?;
                let body = match one {
                    true => objects.into_iter().next().unwrap_or(Value::Nil),
                    false => Value::Table(lua.create_sequence_from(objects)?),
                };
                respond(lua, 201, headers, body)
            });
            conflicted(lua, written)
        })?,
    ));

    for (method, put) in [("PUT", Put::Upsert), ("PATCH", Put::Update)] {
        let this = table.clone();
        routes.push((
            method,
            true,
            lua.create_function(move |lua, req: Table| {
                let this = this.borrow::<LuaTable>()?;
                let asked = Asked::of(&req)?;
                let params: Table = req.get("params")?;
                let key = this.key(Value::Table(params.clone()))?;
                let rows = incoming(req.call_method("rows", ())?)?;
                let [given] = <[Field<'static>; 1]>::try_from(rows)
                    .map_err(|_| mlua::Error::runtime(format!("{method}: the body is one row")))?;
                let Field::Object(mut fields) = given else {
                    return Err(mlua::Error::runtime(format!("{method}: the body is an object")));
                };
                let named = this
                    .table
                    .schema
                    .key
                    .iter()
                    .all(|name| fields.iter().any(|(field, _)| field == name));
                if named && this.key_of(Field::Object(fields.clone()), &this.table.schema.key)? != key {
                    return refused(lua, 400, "the body's key differs from the path's");
                }
                for name in &this.table.schema.key {
                    let value: String = params.get(name.as_str())?;
                    let fields = fields.to_mut();
                    fields.retain(|(field, _)| field != name);
                    fields.push((name.clone(), Field::Text(value.into())));
                }
                let written = writing(&this, asked.rollback, || {
                    let stored = this.store.get(&this.table, &key).map_err(failed(&this.table.name))?;
                    if let Some(given) = &asked.if_match {
                        if !stored.as_ref().is_some_and(|row| names(given, &store::tag(row))) {
                            return refused(lua, 412, "the row is not the one If-Match names");
                        }
                    }
                    let row = match (put, &stored) {
                        (Put::Update, None) => return refused(lua, 404, "no row has this key"),
                        (Put::Update, Some(stored)) => this.filled(Field::Object(fields), Some(stored))?,
                        _ => this.filled(Field::Object(fields), None)?,
                    };
                    this.store
                        .put(&this.table, row.clone(), Put::Upsert)
                        .map_err(write_failed(&this.table.name))?;
                    let mut headers = asked.applied();
                    headers.push(("etag".to_string(), store::tag(&row)));
                    match asked.minimal() {
                        true => respond(lua, 204, headers, Value::Nil),
                        false => respond(lua, 200, headers, this.object(lua, &row)?),
                    }
                });
                conflicted(lua, written)
            })?,
        ));
    }

    let this = table.clone();
    routes.push((
        "DELETE",
        true,
        lua.create_function(move |lua, req: Table| {
            let this = this.borrow::<LuaTable>()?;
            let asked = Asked::of(&req)?;
            let key = this.key(Value::Table(req.get("params")?))?;
            writing(&this, asked.rollback, || {
                let Some(row) = this.store.get(&this.table, &key).map_err(failed(&this.table.name))? else {
                    return refused(lua, 404, "no row has this key");
                };
                if asked
                    .if_match
                    .as_ref()
                    .is_some_and(|given| !names(given, &store::tag(&row)))
                {
                    return refused(lua, 412, "the row is not the one If-Match names");
                }
                this.store
                    .delete(&this.table, key.clone())
                    .map_err(failed(&this.table.name))?;
                let headers = asked.applied();
                match asked.returning.as_deref() {
                    Some("representation") => respond(lua, 200, headers, this.object(lua, &row)?),
                    _ => respond(lua, 204, headers, Value::Nil),
                }
            })
        })?,
    ));

    Ok(Routes {
        name,
        schema,
        key,
        routes,
    })
}

//! `types` and `schema()` in Lua, e.g.
//! `schema { id = types.integer, qty = types.integer { min = 1 } }`; see
//! `crate::schema`.
//!
//! Glossary:
//!   types    the global that holds each kind, e.g. `types.date`. A name it lacks is an
//!            error, so that a misspelt type fails where it is written
//!   refine   to call a type with options, which gives a narrower one, e.g.
//!            `types.text { max = 80 }`
//!   bare     a function a schema calls with nothing, as a default is
//!   scoped   a lambda without parameters, e.g. `|qty > 1|`, which a schema calls with
//!            the row's fields as its names, as `where` does

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use mlua::{AnyUserData, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};
use regex::Regex;

use super::row::{from_lua, to_lua};
use crate::scalar;
use crate::schema::{Callback, Check, Fill, Index, Kind, Schema, Type};

/// A type as a Lua value, which can be refined.
#[derive(Clone)]
pub(super) struct LuaType(Type);

/// A schema as a Lua value, which can also be the type of a nested object.
#[derive(Clone)]
pub(super) struct LuaSchema(pub Rc<Schema>);

/// The global `types`.
struct Types;

/// The kind that `types` names `name`, for those that are not hawk's scalar kinds.
fn plain(name: &str) -> Option<Kind> {
    Some(match name {
        "integer" => Kind::Integer,
        "number" => Kind::Number,
        "text" => Kind::Text,
        "boolean" => Kind::Boolean,
        "any" => Kind::Any,
        _ => return None,
    })
}

/// The names of `plain()`, in the order an error lists them. NOTE: keep it in step
/// with `plain()`.
const PLAIN: [&str; 5] = ["integer", "number", "text", "boolean", "any"];

/// Gives `env` the globals `types` and `schema`.
pub(super) fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    env.set("types", Types)?;
    env.set(
        "schema",
        lua.create_function(|lua, (fields, options): (Table, Option<Table>)| schema(lua, fields, options))?,
    )
}

/// `schema(fields [, options])`, checked when it is called.
fn schema(lua: &Lua, fields: Table, options: Option<Table>) -> mlua::Result<LuaSchema> {
    let failed = |message: String| mlua::Error::runtime(format!("schema: {message}"));
    let mut schema = Schema::default();
    for pair in fields.pairs::<Value, Value>() {
        let (name, value) = pair?;
        let Value::String(name) = name else {
            return Err(failed(format!(
                "fields are named, e.g. {{ id = types.integer }}, not {}",
                name.to_string()?
            )));
        };
        let name = name.to_str()?.to_string();
        let kind = typed(value).map_err(|message| failed(format!("{name}: {message}")))?;
        schema.fields.push((name, kind));
    }
    if schema.fields.is_empty() {
        return Err(failed("a schema has at least one field".to_string()));
    }
    for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
        match pair? {
            (key, Value::Boolean(strict)) if key == "strict" => schema.strict = strict,
            (key, _) if key == "strict" => return Err(failed("strict is true or false".to_string())),
            (key, value) if key == "check" => schema.checks.extend(checks(lua, value).map_err(failed)?),
            (key, Value::String(text)) if key == "description" => schema.description = Some(text.to_str()?.to_string()),
            (key, Value::String(name)) if key == "key" => schema.key = vec![name.to_str()?.to_string()],
            (key, Value::Table(names)) if key == "key" => {
                schema.key = names.sequence_values::<String>().collect::<mlua::Result<_>>()?
            }
            (key, value) if key == "description" || key == "key" => {
                return Err(failed(format!("bad value for {key}: {}", value.type_name())))
            }
            (key, value) if key == "unique" || key == "index" => {
                let unique = key == "unique";
                schema
                    .indexes
                    .extend(indexes(lua, value, unique).map_err(|message| failed(format!("{key}: {message}")))?)
            }
            (key, _) => {
                return Err(failed(format!(
                    "unknown option \"{key}\"; it takes strict, check, key, unique, index and description"
                )))
            }
        }
    }
    for name in &schema.key {
        if !schema.fields.iter().any(|(field, _)| field == name) {
            return Err(failed(format!("the key \"{name}\" is not a field")));
        }
    }
    for index in &schema.indexes {
        let kind = if index.unique { "unique" } else { "index" };
        let fail = |message: String| failed(format!("{kind} {{ {} }}: {message}", index.name()));
        for name in &index.fields {
            let Some((_, field)) = schema.fields.iter().find(|(field, _)| field == name) else {
                return Err(fail(format!("\"{name}\" is not a field")));
            };
            if matches!(field.kind, Kind::List(_) | Kind::Object(_)) {
                return Err(fail(format!(
                    "\"{name}\" is a {}, which cannot be indexed",
                    field.name()
                )));
            }
        }
        for name in index.filter.iter().flat_map(crate::native::columns) {
            if !schema.fields.iter().any(|(field, _)| *field == name) {
                return Err(fail(format!("its test reads \"{name}\", which is not a field")));
            }
        }
    }
    let mut names: Vec<String> = schema.indexes.iter().map(|index| index.name()).collect();
    names.sort();
    if let Some(name) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(failed(format!("two indexes are on {}", name[0])));
    }
    Ok(LuaSchema(Rc::new(schema)))
}

/// The indexes that a schema's `unique` or `index` option lists. The option is a
/// field, or a list whose items are fields or lists of fields, or one list of fields
/// with `where`, e.g.
/// `{ "customer", { "customer", "day" }, { "email", where = |email ~= nil| } }`.
fn indexes(lua: &Lua, value: Value, unique: bool) -> Result<Vec<Index>, String> {
    let bad = || {
        "expected a field, or a list of fields or of lists, e.g. { \"customer\", { \"customer\", \"day\" } }"
            .to_string()
    };
    let failed = |error: mlua::Error| error.to_string();
    let one = |table: &Table| -> Result<Index, String> {
        let mut index = Index {
            fields: Vec::new(),
            unique,
            filter: None,
        };
        for pair in table.pairs::<Value, Value>() {
            match pair.map_err(failed)? {
                (Value::Integer(_), Value::String(name)) => {
                    index.fields.push(name.to_str().map_err(failed)?.to_string())
                }
                (Value::String(key), Value::Function(function)) if key.as_bytes() == b"where" => {
                    let test = super::row::RowFunction::new(lua, function).map_err(failed)?;
                    let filter = test.native().ok_or_else(|| {
                        "where is a lambda that hawk works out itself, e.g. |email ~= nil|".to_string()
                    })?;
                    // NOTE: the catalog keeps the text of `filter`, which `native::parse()`
                    // must read back.
                    if let Some(scalar) = filter.scalar() {
                        return Err(format!(
                            "where reads a local of the kind {}, and takes only numbers, text, booleans and nil",
                            scalar.kind().name()
                        ));
                    }
                    index.filter = Some(filter);
                }
                (Value::String(key), _) if key.as_bytes() == b"where" => {
                    return Err("where is a lambda, e.g. |email ~= nil|".to_string())
                }
                _ => return Err(bad()),
            }
        }
        match index.fields.is_empty() {
            true => Err(bad()),
            false => Ok(index),
        }
    };
    match value {
        Value::String(name) => Ok(vec![Index {
            fields: vec![name.to_str().map_err(failed)?.to_string()],
            unique,
            filter: None,
        }]),
        Value::Table(list) => {
            // A list with `where` is one index. Otherwise each item is one, so
            // `unique = { "region", "id" }` is two indexes and
            // `unique = { { "region", "id" } }` is one.
            if list.contains_key("where").map_err(failed)? {
                return Ok(vec![one(&list)?]);
            }
            let mut found = Vec::new();
            for item in list.sequence_values::<Value>() {
                match item.map_err(failed)? {
                    Value::String(name) => found.push(Index {
                        fields: vec![name.to_str().map_err(failed)?.to_string()],
                        unique,
                        filter: None,
                    }),
                    Value::Table(fields) => found.push(one(&fields)?),
                    _ => return Err(bad()),
                }
            }
            Ok(found)
        }
        _ => Err(bad()),
    }
}

/// A function of the program that a schema calls; see the glossary.
struct LuaCall {
    function: mlua::Function,
    lua: mlua::WeakLua,
    /// Whether it is called with nothing.
    bare: bool,
    /// Whether it is a lambda without parameters.
    scoped: bool,
    /// The names a scoped lambda sees besides the row's fields: those of the program,
    /// or of the query, that made it.
    globals: Table,
}

impl fmt::Debug for LuaCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("function")
    }
}

impl LuaCall {
    fn shared(lua: &Lua, function: mlua::Function, bare: bool) -> mlua::Result<Rc<dyn Callback>> {
        Ok(Rc::new(LuaCall {
            scoped: super::row::scoped(lua, &function)?,
            function,
            lua: lua.weak(),
            bare,
            globals: lua.named_registry_value(super::row::GLOBALS)?,
        }))
    }
}

impl Callback for LuaCall {
    /// A scoped lambda is called with the row's fields as its names. Any other function
    /// is called with the field's value, which is nil for a check of the row, and the
    /// row.
    fn call(
        &self,
        value: Option<&crate::value::Value<'_>>,
        row: &[(String, crate::value::Value<'static>)],
    ) -> anyhow::Result<crate::value::Value<'static>> {
        let lua = self.lua.upgrade();
        let returned: Value = match (self.bare, self.scoped) {
            (true, _) => self.function.call(())?,
            (false, true) => {
                let names = lua.create_table()?;
                for (name, value) in row {
                    names.raw_set(name.as_str(), to_lua(&lua, value.borrowed())?)?;
                }
                let meta = lua.create_table()?;
                meta.set("__index", &self.globals)?;
                names.set_metatable(Some(meta))?;
                self.function.call(names)?
            }
            (false, false) => {
                let value = match value {
                    Some(value) => to_lua(&lua, value.borrowed())?,
                    None => Value::Nil,
                };
                let row = to_lua(&lua, crate::value::Value::Object(row.into()))?;
                self.function.call((value, row))?
            }
        };
        from_lua(returned, 0)
    }
}

/// The checks that `value` gives: a function, or a table of them, each named by its key
/// or unnamed in the list part.
fn checks(lua: &Lua, value: Value) -> Result<Vec<Check>, String> {
    let bad = || "check is a function, or a table of functions, e.g. { even = |v => v % 2 == 0| }".to_string();
    let failed = |error: mlua::Error| error.to_string();
    match value {
        Value::Function(function) => Ok(vec![(None, LuaCall::shared(lua, function, false).map_err(failed)?)]),
        Value::Table(table) => {
            let mut checks = Vec::new();
            for pair in table.pairs::<Value, Value>() {
                match pair.map_err(failed)? {
                    (Value::String(name), Value::Function(function)) => checks.push((
                        Some(name.to_str().map_err(failed)?.to_string()),
                        LuaCall::shared(lua, function, false).map_err(failed)?,
                    )),
                    (Value::Integer(_), Value::Function(function)) => {
                        checks.push((None, LuaCall::shared(lua, function, false).map_err(failed)?))
                    }
                    _ => return Err(bad()),
                }
            }
            Ok(checks)
        }
        _ => Err(bad()),
    }
}

/// The type that `value` is, which is a type or a schema, or why it is neither.
fn typed(value: Value) -> Result<Type, String> {
    match &value {
        Value::UserData(data) if data.is::<LuaType>() => {
            Ok(data.borrow::<LuaType>().map_err(|e| e.to_string())?.0.clone())
        }
        Value::UserData(data) if data.is::<LuaSchema>() => {
            let schema = data.borrow::<LuaSchema>().map_err(|e| e.to_string())?.0.clone();
            Ok(Type::new(Kind::Object(schema)))
        }
        value => Err(format!(
            "expected a type such as types.integer, or a schema, got {}",
            value.type_name()
        )),
    }
}

/// `kind` with the options of `options`, e.g. `{ min = 1 }`.
fn refined(lua: &Lua, kind: &Type, options: Table) -> mlua::Result<Type> {
    let failed = |message: String| mlua::Error::runtime(format!("types.{}: {message}", kind.name()));
    let mut refined = kind.clone();
    let mut default = None;
    for pair in options.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let key = match &key {
            Value::String(key) => key.to_str()?.to_string(),
            key => return Err(failed(format!("options are named, not {}", key.to_string()?))),
        };
        match (key.as_str(), value) {
            ("min" | "max", _) if !kind.bounded() => {
                return Err(failed(format!(
                    "takes no {key}; min and max are for integer, number, text and list"
                )))
            }
            ("min", Value::Integer(min)) => refined.min = Some(min as f64),
            ("min", Value::Number(min)) => refined.min = Some(min),
            ("max", Value::Integer(max)) => refined.max = Some(max as f64),
            ("max", Value::Number(max)) => refined.max = Some(max),
            ("min" | "max", value) => return Err(failed(format!("{key} is a number, not {}", value.type_name()))),
            ("matches", _) if !matches!(kind.kind, Kind::Text) => {
                return Err(failed("takes no matches; it is for text".to_string()))
            }
            ("matches", Value::String(pattern)) => {
                let pattern = pattern.to_str()?;
                refined.matches = Some(Regex::new(&pattern).map_err(|error| failed(error.to_string()))?);
            }
            ("matches", value) => return Err(failed(format!("matches is text, not {}", value.type_name()))),
            ("places", _) if !matches!(kind.kind, Kind::Scalar(scalar::Kind::Decimal)) => {
                return Err(failed("takes no places; it is for decimal".to_string()))
            }
            ("places", Value::Integer(places)) if (0..=255).contains(&places) => refined.places = Some(places as u8),
            ("places", value) => return Err(failed(format!("places is a whole number, not {}", value.to_string()?))),
            ("default", Value::Function(function)) => {
                refined.default = Some(Fill::Function(LuaCall::shared(lua, function, true)?))
            }
            ("default", value) => default = Some(value),
            ("serial", _) if !matches!(kind.kind, Kind::Integer) => {
                return Err(failed("takes no serial; it is for integer".to_string()))
            }
            ("serial", Value::Boolean(true)) => refined.default = Some(Fill::Serial(Rc::new(Cell::new(1)))),
            ("serial", Value::Boolean(false)) => {}
            ("serial", value) => return Err(failed(format!("serial is true or false, not {}", value.type_name()))),
            ("generated", Value::Function(function)) => {
                refined.generated = Some(LuaCall::shared(lua, function, false)?)
            }
            ("generated", value) => return Err(failed(format!("generated is a function, not {}", value.type_name()))),
            ("check", value) => refined.checks.extend(checks(lua, value).map_err(failed)?),
            ("description", Value::String(text)) => refined.description = Some(text.to_str()?.to_string()),
            ("description", value) => return Err(failed(format!("description is text, not {}", value.type_name()))),
            (key, _) => {
                let mut takes = vec![];
                if kind.bounded() {
                    takes.extend(["min", "max"]);
                }
                match kind.kind {
                    Kind::Text => takes.push("matches"),
                    Kind::Scalar(scalar::Kind::Decimal) => takes.push("places"),
                    Kind::Integer => takes.push("serial"),
                    _ => {}
                }
                takes.extend(["default", "generated", "check", "description"]);
                return Err(failed(format!(
                    "unknown option \"{key}\"; it takes {}",
                    takes.join(", ")
                )));
            }
        }
    }
    if let Some(value) = default {
        let value = from_lua(value, 0).map_err(|error| failed(error.to_string()))?;
        let value = refined
            .converted(value)
            .map_err(|message| failed(format!("default: {message}")))?;
        refined.default = Some(Fill::Value(value));
    }
    if refined.generated.is_some() && refined.default.is_some() {
        return Err(failed("a generated value has no default or serial".to_string()));
    }
    Ok(refined)
}

impl UserData for LuaType {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Call, |lua, this, options: Table| {
            Ok(LuaType(refined(lua, &this.0, options)?))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.to_string()));
    }
}

impl UserData for LuaSchema {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `schema:check(row)` gives the row converted, or nil and a list of problems,
        // each with `field` and `message`.
        methods.add_method("check", |lua, this, row: Value| {
            let row = from_lua(row, 0).map_err(|error| mlua::Error::runtime(format!("check: {error}")))?;
            match this.0.check(&row) {
                Ok(row) => Ok((to_lua(lua, row)?, Value::Nil)),
                Err(problems) => {
                    let list = lua.create_table()?;
                    for problem in problems {
                        let entry = lua.create_table()?;
                        entry.set("field", problem.field)?;
                        entry.set("message", problem.message)?;
                        list.push(entry)?;
                    }
                    Ok((Value::Nil, Value::Table(list)))
                }
            }
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.to_string()));
    }
}

impl UserData for Types {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, _, name: String| {
            if let Some(kind) = plain(&name) {
                return lua.create_userdata(LuaType(Type::new(kind))).map(Value::UserData);
            }
            if let Some(kind) = scalar::Kind::ALL.iter().find(|kind| kind.name() == name) {
                return lua
                    .create_userdata(LuaType(Type::new(Kind::Scalar(*kind))))
                    .map(Value::UserData);
            }
            let function = match name.as_str() {
                "optional" => lua.create_function(|_, value: Value| {
                    let kind = typed(value).map_err(|message| mlua::Error::runtime(format!("types.optional: {message}")))?;
                    Ok(LuaType(Type {
                        optional: true,
                        ..kind
                    }))
                })?,
                "list" => lua.create_function(|_, value: Value| {
                    let item = typed(value).map_err(|message| mlua::Error::runtime(format!("types.list: {message}")))?;
                    Ok(LuaType(Type::new(Kind::List(Box::new(item)))))
                })?,
                "enum" => lua.create_function(|_, labels: Vec<String>| {
                    let mut unique = labels.clone();
                    unique.sort();
                    unique.dedup();
                    if labels.is_empty() || unique.len() != labels.len() {
                        return Err(mlua::Error::runtime(
                            "types.enum: takes a list of labels, each given once, e.g. types.enum { \"new\", \"paid\" }",
                        ));
                    }
                    Ok(LuaType(Type::new(Kind::Enum(Arc::new(labels)))))
                })?,
                _ => {
                    let mut known: Vec<&str> = PLAIN.to_vec();
                    known.extend(scalar::Kind::ALL.iter().map(|kind| kind.name()));
                    known.extend(["optional", "list", "enum"]);
                    return Err(mlua::Error::runtime(format!(
                        "types has no \"{name}\"; it has {}",
                        known.join(", ")
                    )));
                }
            };
            Ok(Value::Function(function))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (name, _): (String, Value)| -> mlua::Result<()> {
                Err(mlua::Error::runtime(format!(
                    "types cannot be changed, as by types.{name} = ..."
                )))
            },
        );
    }
}

/// The schema that `value` holds, if `schema()` made it.
pub(super) fn schema_of(value: &AnyUserData) -> Option<Rc<Schema>> {
    value.borrow::<LuaSchema>().ok().map(|schema| schema.0.clone())
}

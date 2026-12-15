//! `types` and `schema()` in Lua, e.g.
//! `schema { id = types.integer, qty = types.integer { min = 1 } }`; see
//! `crate::schema`.
//!
//! Glossary:
//!   types    the global that holds each kind, e.g. `types.date`. A name it lacks is an
//!            error, so that a misspelt type fails where it is written
//!   refine   to call a type with options, which gives a narrower one, e.g.
//!            `types.text { max = 80 }`

use std::sync::Arc;

use mlua::{AnyUserData, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};
use regex::Regex;

use super::row::{from_lua, to_lua};
use crate::scalar;
use crate::schema::{Kind, Schema, Type};

/// A type as a Lua value, which can be refined.
#[derive(Clone)]
pub(super) struct LuaType(Type);

/// A schema as a Lua value, which can also be the type of a nested object.
#[derive(Clone)]
pub(super) struct LuaSchema(pub Arc<Schema>);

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
        lua.create_function(|_, (fields, options): (Table, Option<Table>)| schema(fields, options))?,
    )
}

/// `schema(fields [, options])`, checked when it is called.
fn schema(fields: Table, options: Option<Table>) -> mlua::Result<LuaSchema> {
    let failed = |message: String| mlua::Error::runtime(format!("schema: {message}"));
    let mut schema = Schema {
        fields: Vec::new(),
        strict: false,
    };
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
            (key, _) => return Err(failed(format!("unknown option \"{key}\"; it takes strict"))),
        }
    }
    Ok(LuaSchema(Arc::new(schema)))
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
fn refined(kind: &Type, options: Table) -> mlua::Result<Type> {
    let failed = |message: String| mlua::Error::runtime(format!("types.{}: {message}", kind.name()));
    let mut refined = kind.clone();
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
            (key, _) => {
                let takes = match kind.bounded() {
                    true if matches!(kind.kind, Kind::Text) => "min, max and matches",
                    true => "min and max",
                    false => "no options",
                };
                return Err(failed(format!("unknown option \"{key}\"; it takes {takes}")));
            }
        }
    }
    Ok(refined)
}

impl UserData for LuaType {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Call, |_, this, options: Table| {
            Ok(LuaType(refined(&this.0, options)?))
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
pub(super) fn schema_of(value: &AnyUserData) -> Option<Arc<Schema>> {
    value.borrow::<LuaSchema>().ok().map(|schema| schema.0.clone())
}

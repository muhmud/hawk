//! A table's shape: what of its schema the store keeps, to tell whether a declaration
//! fits the rows it holds, and to give log readers the schema at each LSN.
//!
//! Glossary:
//!   shape      a schema's fields and key as JSON, with each field's kind and the
//!              constraints that have values, e.g.
//!              `{ "fields": [{ "name": "qty", "kind": "integer", "min": 1 }], "key": ["id"] }`.
//!              A field with a default or generated has `"filled": true`, and a table
//!              in partitions `"partition": { "field": "id", "count": 16 }`. Checks,
//!              defaults and generated fields are functions of the program, so a
//!              shape holds none of them
//!   filled     a field added with a default or generated, which the store fills in
//!              its stored rows
//!   loosened   a change that every stored row still fits, e.g. a field made optional
//!   tightened  a change that a stored row may not fit, e.g. a `min` raised, which
//!              applies once every stored row passes the new schema
//!   refused    a change to what stored rows mean, e.g. a field's kind, which needs a
//!              new version or `migrate`
//!   divided    a change to how the rows are divided into partitions, which moves them
//!
//! A declaration's fields keep the stored order, with the fields it adds after them, so
//! that a stored row reads without being rewritten; see `ordered()`.

use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value as Json};

use crate::schema::{Kind, Partition, Schema, Type};
use crate::value::Value;

/// The shape of `schema`; see the glossary.
pub fn of(schema: &Schema) -> Json {
    let fields: Vec<Json> = schema
        .fields
        .iter()
        .map(|(name, kind)| {
            let mut field = typed(kind);
            field.insert("name".to_string(), json!(name));
            Json::Object(field)
        })
        .collect();
    let mut shape = json!({ "fields": fields, "key": schema.key });
    if let Some(Partition { field, count }) = &schema.partition {
        shape["partition"] = json!({ "field": field, "count": count });
    }
    shape
}

fn typed(kind: &Type) -> Map<String, Json> {
    let mut shape = Map::new();
    let name = match &kind.kind {
        Kind::Integer => json!("integer"),
        Kind::Number => json!("number"),
        Kind::Text => json!("text"),
        Kind::Boolean => json!("boolean"),
        Kind::Any => json!("any"),
        Kind::Scalar(scalar) => json!(scalar.name()),
        Kind::Enum(labels) => json!({ "enum": labels.as_slice() }),
        Kind::List(item) => json!({ "list": typed(item) }),
        Kind::Object(schema) => json!({ "object": of(schema)["fields"] }),
    };
    shape.insert("kind".to_string(), name);
    if kind.optional {
        shape.insert("optional".to_string(), json!(true));
    }
    if kind.default.is_some() || kind.generated.is_some() {
        shape.insert("filled".to_string(), json!(true));
    }
    for (name, bound) in [("min", kind.min), ("max", kind.max)] {
        if let Some(bound) = bound {
            shape.insert(name.to_string(), json!(bound));
        }
    }
    if let Some(pattern) = &kind.matches {
        shape.insert("matches".to_string(), json!(pattern.as_str()));
    }
    if let Some(places) = kind.places {
        shape.insert("places".to_string(), json!(places));
    }
    shape
}

/// The schema that `shape`, the shape of a whole schema, describes, without what a shape
/// does not hold: indexes, checks, defaults and generated fields. A field that a default or
/// a function filled in is optional, as a row stored before it was added lacks it.
pub fn schema(shape: &Json) -> Result<Schema> {
    let key = shape["key"].as_array().context("a shape has a key")?;
    Ok(Schema {
        fields: fields_of(&shape["fields"])?,
        key: key.iter().filter_map(Json::as_str).map(str::to_string).collect(),
        partition: partition(shape),
        ..Schema::default()
    })
}

/// How the rows of a table of `shape` are divided, if they are.
pub fn partition(shape: &Json) -> Option<Partition> {
    let partition = shape.get("partition")?;
    Some(Partition {
        field: partition["field"].as_str()?.to_string(),
        count: partition["count"].as_u64()? as usize,
    })
}

fn fields_of(fields: &Json) -> Result<Vec<(String, Type)>> {
    let fields = fields.as_array().context("a shape has fields")?;
    let field = |field: &Json| {
        let name = field["name"].as_str().context("a field of a shape has a name")?;
        Ok((name.to_string(), type_of(field)?))
    };
    fields.iter().map(field).collect()
}

fn type_of(shape: &Json) -> Result<Type> {
    let kind = match &shape["kind"] {
        Json::String(name) => match name.as_str() {
            "integer" => Kind::Integer,
            "number" => Kind::Number,
            "text" => Kind::Text,
            "boolean" => Kind::Boolean,
            "any" => Kind::Any,
            name => {
                let scalar = crate::scalar::Kind::ALL.into_iter().find(|kind| kind.name() == name);
                Kind::Scalar(scalar.with_context(|| format!("no kind is called {name:?}"))?)
            }
        },
        kind if !kind["enum"].is_null() => {
            let labels = kind["enum"].as_array().into_iter().flatten();
            Kind::Enum(Arc::new(labels.filter_map(Json::as_str).map(str::to_string).collect()))
        }
        kind if !kind["list"].is_null() => Kind::List(Box::new(type_of(&kind["list"])?)),
        kind => Kind::Object(Arc::new(Schema {
            fields: fields_of(&kind["object"])?,
            ..Schema::default()
        })),
    };
    let set = |name: &str| shape[name] == json!(true);
    let matches = shape["matches"].as_str().map(regex::Regex::new).transpose()?;
    Ok(Type {
        optional: set("optional") || set("filled"),
        min: shape["min"].as_f64(),
        max: shape["max"].as_f64(),
        matches,
        places: shape["places"].as_u64().map(|places| places as u8),
        ..Type::new(kind)
    })
}

/// The kind of the field `field` of `schema`, as its shape gives it, or none if it has
/// no such field.
pub fn kind(schema: &Schema, field: &str) -> Option<Json> {
    let (_, found) = schema.fields.iter().find(|(name, _)| name == field)?;
    typed(found).remove("kind")
}

/// How a declaration's shape differs from the stored one; see the glossary.
#[derive(Debug, Default)]
pub struct Difference {
    pub added: Vec<String>,
    pub filled: Vec<String>,
    pub loosened: Vec<String>,
    pub tightened: Vec<String>,
    pub refused: Vec<String>,
    pub divided: bool,
}

impl Difference {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.filled.is_empty()
            && self.loosened.is_empty()
            && self.tightened.is_empty()
            && self.refused.is_empty()
            && !self.divided
    }
}

/// How the shape `new` differs from the stored shape `old`.
pub fn compare(old: &Json, new: &Json) -> Difference {
    let mut difference = Difference {
        divided: partition(old) != partition(new),
        ..Difference::default()
    };
    if old["key"] != new["key"] {
        difference
            .refused
            .push(format!("the key changes from {} to {}", old["key"], new["key"]));
    }
    let fields = |shape: &Json| shape["fields"].as_array().cloned().unwrap_or_default();
    let (old, new) = (fields(old), fields(new));
    let named = |fields: &[Json], name: &Json| fields.iter().find(|field| field["name"] == *name).cloned();
    for field in &old {
        let name = field["name"].as_str().unwrap_or_default();
        match named(&new, &field["name"]) {
            Some(now) => changed(name, field, &now, &mut difference),
            None => difference.refused.push(format!("{name} is dropped")),
        }
    }
    for field in &new {
        if named(&old, &field["name"]).is_some() {
            continue;
        }
        let name = field["name"].as_str().unwrap_or_default();
        if field["optional"] == json!(true) {
            difference.added.push(name.to_string());
        } else if field["filled"] == json!(true) {
            difference.filled.push(name.to_string());
        } else {
            difference.refused.push(format!(
                "{name} is added, required, and has no default, which stored rows lack"
            ));
        }
    }
    difference
}

/// Adds to `difference` how the field `name` changes from `old` to `new`.
fn changed(name: &str, old: &Json, new: &Json, difference: &mut Difference) {
    let (was, now) = (&old["kind"], &new["kind"]);
    if was != now {
        let labels = |kind: &Json| kind["enum"].as_array().cloned();
        match (labels(was), labels(now)) {
            _ if now == "any" => difference.loosened.push(format!("{name} takes any value")),
            (Some(was), Some(now)) if was.iter().all(|label| now.contains(label)) => {
                difference.loosened.push(format!("{name} takes more labels"))
            }
            (Some(_), Some(_)) => difference.tightened.push(format!("{name} takes fewer labels")),
            _ => difference
                .refused
                .push(format!("{name} changes from {} to {}", named(was), named(now))),
        }
    }
    let optional = |field: &Json| field["optional"] == json!(true);
    match (optional(old), optional(new)) {
        (false, true) => difference.loosened.push(format!("{name} is optional")),
        (true, false) => difference.tightened.push(format!("{name} is required")),
        _ => {}
    }
    for (bound, wider) in [("min", -1.0), ("max", 1.0)] {
        let (was, now) = (old[bound].as_f64(), new[bound].as_f64());
        match (was, now) {
            (was, now) if was == now => {}
            (_, None) => difference.loosened.push(format!("{name} has no {bound}")),
            (Some(was), Some(now)) if (now - was) * wider > 0.0 => {
                difference.loosened.push(format!("{name}'s {bound} is {now}"))
            }
            (_, Some(now)) => difference.tightened.push(format!("{name}'s {bound} is {now}")),
        }
    }
    match (&old["matches"], &new["matches"]) {
        (was, now) if was == now => {}
        (_, Json::Null) => difference.loosened.push(format!("{name} matches any text")),
        (_, now) => difference.tightened.push(format!("{name} matches {now}")),
    }
    match (old["places"].as_u64(), new["places"].as_u64()) {
        (was, now) if was == now => {}
        (Some(was), Some(now)) if now > was => difference.loosened.push(format!("{name} has {now} places")),
        (_, None) => difference.loosened.push(format!("{name} has any places")),
        (_, Some(now)) => difference
            .refused
            .push(format!("{name} has {now} places, which rounds stored values")),
    }
}

/// The kind `shape` names, as a schema writes it, e.g. `integer` or `list`.
fn named(shape: &Json) -> String {
    match shape {
        Json::String(name) => name.clone(),
        Json::Object(kind) => kind.keys().next().cloned().unwrap_or_default(),
        other => other.to_string(),
    }
}

/// The fields of the stored shape `stored`, in its order, then those `schema` adds,
/// e.g. stored `[id, v]` and declared `[v, note, id]` give `[id, v, note]`.
pub fn ordered(stored: &Json, schema: &Schema) -> Vec<String> {
    let mut names: Vec<String> = stored["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|field| field["name"].as_str().map(str::to_string))
        .collect();
    for (name, _) in &schema.fields {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// `json` as a value of a program, as log readers see a shape.
pub fn value(json: &Json) -> Value<'static> {
    match json {
        Json::Null => Value::Null,
        Json::Bool(bool) => Value::Bool(*bool),
        Json::Number(number) => match number.as_i64() {
            Some(int) => Value::Int(int),
            None => Value::Float(number.as_f64().unwrap_or(f64::NAN)),
        },
        Json::String(text) => Value::Str(text.clone().into()),
        Json::Array(items) => Value::Array(items.iter().map(value).collect::<Vec<_>>().into()),
        Json::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), value(field)))
                .collect::<Vec<_>>()
                .into(),
        ),
    }
}

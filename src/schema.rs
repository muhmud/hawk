//! Schemas: the fields a row has, the type of each, and the conversion of a row to
//! them, as `schema { qty = types.integer { min = 1 } }` describes.
//!
//! Glossary:
//!   schema   named fields, each with a type, e.g. `{ id = integer, note = optional(text) }`
//!   type     a kind with its constraints, e.g. `integer { min = 1 }`
//!   kind     what a value is: integer, number, text, boolean, any, one of hawk's scalar
//!            kinds such as `date`, an enum, a list or an object
//!   strict   a schema that takes a typed value only as its own kind, so that the JSON
//!            string "5" is not an integer. Untyped text, as CSV gives, is converted
//!            either way
//!   problem  why a value does not fit, and where it is, e.g. `row 3: qty: is below 1`
//!   missing  a field the row lacks, or empty untyped text. A default fills it in. An
//!            explicit null is not missing, as in SQL
//!   check    a function of a field's value and the row, or of the row alone, that
//!            gives false for a row that does not fit, e.g. `|v => v % 2 == 0|`
//!   generated  a field the schema computes from the rest of the row, which a row cannot
//!            give, e.g. `total = |qty * price|`
//!   index    fields that a store's table finds rows by, besides its key, e.g.
//!            `index = { "customer" }`. A unique one holds no two rows with the same
//!            values, and a null is a value, so one row at most has none. A filtered
//!            one holds only the rows that pass its test, e.g.
//!            `unique = { { "email", where = |email ~= nil| } }`

use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use regex::Regex;

use crate::record::{Layout, Record};
use crate::scalar::{self, Scalar};
use crate::stage::{self, Stage};
use crate::value::Value;

#[derive(Clone, Debug)]
pub enum Kind {
    Integer,
    Number,
    Text,
    Boolean,
    /// Any value, kept as it is.
    Any,
    Scalar(scalar::Kind),
    /// One of the labels, as hawk's `enum()` makes.
    Enum(Arc<Vec<String>>),
    List(Box<Type>),
    Object(Arc<Schema>),
}

/// A function of a program that a schema calls, such as a check or a default.
///
/// NOTE: a schema is shared between threads, and a function of Lua fails on any but its own;
/// see `bound`.
pub trait Callback: fmt::Debug + Send + Sync {
    /// Calls it with a field's value, which is `None` for a check of the row and for a
    /// default, and the row as converted so far.
    fn call(&self, value: Option<&Value<'_>>, row: &[(String, Value<'static>)]) -> Result<Value<'static>>;

    /// A hash by which two Luas that declare one table tell whether they give it the same
    /// function. None if it cannot be told.
    fn fingerprint(&self) -> Option<u128> {
        None
    }
}

pub type Function = Arc<dyn Callback>;

/// A check, with its name if it was given one.
pub type Check = (Option<String>, Function);

/// What fills in a missing value.
#[derive(Clone, Debug)]
pub enum Fill {
    Value(Value<'static>),
    /// Called with no field and no row.
    Function(Function),
    /// The next number of a sequence, which starts at 1.
    Serial(Arc<AtomicI64>),
}

#[derive(Clone, Debug)]
pub struct Type {
    pub kind: Kind,
    /// Whether the value may be missing or null.
    pub optional: bool,
    /// Bounds on a number, or on the length of text or a list.
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// A pattern that text must match somewhere.
    pub matches: Option<Regex>,
    /// The decimal places a decimal is rounded to, half away from zero.
    pub places: Option<u8>,
    pub default: Option<Fill>,
    /// Computes the value from the row; see the glossary.
    pub generated: Option<Function>,
    pub checks: Vec<Check>,
    pub description: Option<String>,
}

impl Type {
    pub fn new(kind: Kind) -> Type {
        Type {
            kind,
            optional: false,
            min: None,
            max: None,
            matches: None,
            places: None,
            default: None,
            generated: None,
            checks: Vec::new(),
            description: None,
        }
    }

    /// The type as JSON Schema; see `Schema::json()`.
    pub fn json(&self) -> serde_json::Value {
        use serde_json::json;
        let text = |format: &str| json!({ "type": "string", "format": format });
        let mut json = match &self.kind {
            Kind::Integer | Kind::Scalar(scalar::Kind::Int128) => json!({ "type": "integer" }),
            Kind::Number | Kind::Scalar(scalar::Kind::Decimal) => json!({ "type": "number" }),
            Kind::Text | Kind::Scalar(scalar::Kind::Money | scalar::Kind::Enum) => json!({ "type": "string" }),
            Kind::Boolean => json!({ "type": "boolean" }),
            Kind::Any => json!({}),
            Kind::Scalar(scalar::Kind::Timestamp | scalar::Kind::DateTime) => text("date-time"),
            Kind::Scalar(kind) => text(kind.name()),
            Kind::Enum(labels) => json!({ "type": "string", "enum": labels.as_slice() }),
            Kind::List(item) => json!({ "type": "array", "items": item.json() }),
            Kind::Object(schema) => schema.json(),
        };
        let (least, most) = match &self.kind {
            Kind::Text => ("minLength", "maxLength"),
            Kind::List(_) => ("minItems", "maxItems"),
            _ => ("minimum", "maximum"),
        };
        let bound = |bound: f64| match bound.fract() == 0.0 && bound.abs() < 9e15 {
            true => serde_json::Value::from(bound as i64),
            false => serde_json::Value::from(bound),
        };
        if let Some(min) = self.min {
            json[least] = bound(min);
        }
        if let Some(max) = self.max {
            json[most] = bound(max);
        }
        if let Some(pattern) = &self.matches {
            json["pattern"] = pattern.as_str().into();
        }
        if self.generated.is_some() {
            json["readOnly"] = true.into();
        }
        if let Some(description) = &self.description {
            json["description"] = description.clone().into();
        }
        if self.optional {
            if let Some(kind) = json.get("type").cloned() {
                json["type"] = json!([kind, "null"]);
            }
        }
        json
    }

    /// The name of the kind, e.g. `integer` or `list`.
    pub fn name(&self) -> &'static str {
        match &self.kind {
            Kind::Integer => "integer",
            Kind::Number => "number",
            Kind::Text => "text",
            Kind::Boolean => "boolean",
            Kind::Any => "any",
            Kind::Scalar(kind) => kind.name(),
            Kind::Enum(_) => "enum",
            Kind::List(_) => "list",
            Kind::Object(_) => "object",
        }
    }

    /// Whether `min` and `max` apply to the type.
    pub fn bounded(&self) -> bool {
        matches!(self.kind, Kind::Integer | Kind::Number | Kind::Text | Kind::List(_))
    }

    /// `value` converted to the type, or `None` once the problems with it are in
    /// `problems`. `None` for `value` is a missing value, as is empty untyped text.
    fn convert(
        &self,
        value: Option<Value<'_>>,
        strict: bool,
        path: &str,
        problems: &mut Vec<Problem>,
    ) -> Option<Value<'static>> {
        let value = match value {
            None | Some(Value::Null) => None,
            Some(Value::Text(text)) if text.is_empty() => None,
            Some(value) => Some(value),
        };
        let Some(value) = value else {
            if self.optional {
                return Some(Value::Null);
            }
            noted(problems, path, "is required".to_string());
            return None;
        };
        let converted = match &self.kind {
            Kind::List(item) => {
                let Value::Array(items) = &value else {
                    noted(problems, path, format!("{} is not a list", shown(&value)));
                    return None;
                };
                let before = problems.len();
                let converted: Vec<Value<'static>> = items
                    .iter()
                    .enumerate()
                    .filter_map(|(at, value)| {
                        item.convert(Some(value.borrowed()), strict, &format!("{path}[{}]", at + 1), problems)
                    })
                    .collect();
                if problems.len() > before {
                    return None;
                }
                Value::Array(Cow::Owned(converted))
            }
            Kind::Object(schema) => {
                let Value::Object(fields) = &value else {
                    noted(problems, path, format!("{} is not an object", shown(&value)));
                    return None;
                };
                schema.object(fields, path, problems)?
            }
            _ => match self.cast(&value, strict) {
                Ok(value) => value,
                Err(message) => {
                    noted(problems, path, message);
                    return None;
                }
            },
        };
        let converted = match (self.places, converted) {
            (Some(places), Value::Scalar(Scalar::Decimal(decimal))) => {
                Value::Scalar(Scalar::Decimal(scalar::rounded(&decimal.big(), places).into()))
            }
            (_, converted) => converted,
        };
        match self.outside(&converted) {
            Some(message) => {
                noted(problems, path, message);
                None
            }
            None => Some(converted),
        }
    }

    /// `value` converted to the type as a schema that is not strict converts it, or the
    /// first problem with it.
    pub fn converted(&self, value: Value<'_>) -> Result<Value<'static>, String> {
        let mut problems = Vec::new();
        match self.convert(Some(value), false, "", &mut problems) {
            Some(value) => Ok(value),
            None => Err(problems
                .first()
                .map_or_else(String::new, |problem| problem.message.clone())),
        }
    }

    /// What fills in the value when it is missing, if anything does.
    fn fallback(&self, path: &str, problems: &mut Vec<Problem>) -> Option<Value<'static>> {
        match self.default.as_ref()? {
            Fill::Value(value) => Some(value.clone()),
            Fill::Serial(next) => {
                let number = next.fetch_add(1, Ordering::Relaxed);
                Some(Value::Int(number))
            }
            Fill::Function(function) => match function.call(None, &[]) {
                Ok(value) => Some(value),
                Err(error) => {
                    noted(problems, path, format!("its default failed: {}", first_line(&error)));
                    None
                }
            },
        }
    }

    /// `value` as a value of a kind with no parts, or why it is not one.
    fn cast(&self, value: &Value<'_>, strict: bool) -> Result<Value<'static>, String> {
        let untyped = matches!(value, Value::Text(_));
        let loose = untyped || !strict;
        let not = || format!("{} is not {}", shown(value), described(self));
        Ok(match (&self.kind, value) {
            (Kind::Any, value) => value.owned().infer(),
            (Kind::Integer, Value::Int(int)) => Value::Int(*int),
            (Kind::Integer, Value::Str(text) | Value::Text(text)) if loose => {
                Value::Int(text.trim().parse().map_err(|_| not())?)
            }
            (Kind::Integer, Value::Float(float)) if !strict && float.fract() == 0.0 && float.abs() < 9e15 => {
                Value::Int(*float as i64)
            }
            (Kind::Number, Value::Int(_) | Value::Float(_)) => value.owned(),
            (Kind::Number, Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_))) => value.owned(),
            (Kind::Number, Value::Str(text) | Value::Text(text)) if loose => {
                let text = text.trim();
                crate::value::number(text)
                    .or_else(|| {
                        text.parse::<f64>()
                            .ok()
                            .filter(|float| float.is_finite())
                            .map(Value::Float)
                    })
                    .ok_or_else(not)?
            }
            (Kind::Text, Value::Str(text) | Value::Text(text)) => Value::Str(Cow::Owned(text.to_string())),
            (Kind::Text, Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Scalar(_)) if !strict => {
                Value::Str(Cow::Owned(value.text().into_owned()))
            }
            (Kind::Boolean, Value::Bool(bool)) => Value::Bool(*bool),
            (Kind::Boolean, Value::Str(text) | Value::Text(text)) if loose => {
                match text.trim().to_ascii_lowercase().as_str() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => return Err(not()),
                }
            }
            (Kind::Enum(labels), Value::Str(_) | Value::Text(_) | Value::Scalar(Scalar::Enum(..))) => {
                scalar::enumerate(labels, value).map_err(|error| error.to_string())?
            }
            (Kind::Enum(labels), _) if !strict => {
                scalar::enumerate(labels, value).map_err(|error| error.to_string())?
            }
            (Kind::Scalar(kind), Value::Scalar(scalar)) if scalar.kind() == *kind => value.owned(),
            (Kind::Scalar(kind), Value::Str(_) | Value::Text(_)) => {
                scalar::convert(*kind, value).map_err(|error| error.to_string())?
            }
            (
                Kind::Scalar(kind @ (scalar::Kind::Decimal | scalar::Kind::Int128)),
                Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_)),
            ) => scalar::convert(*kind, value).map_err(|error| error.to_string())?,
            (Kind::Scalar(kind), _) if !strict => scalar::convert(*kind, value).map_err(|error| error.to_string())?,
            _ => return Err(not()),
        })
    }

    /// Why `value`, of this type, is outside its bounds or does not match, if it is.
    fn outside(&self, value: &Value<'_>) -> Option<String> {
        let (size, unit) = match (&self.kind, value) {
            (Kind::Text, Value::Str(text)) => (text.chars().count() as f64, " characters"),
            (Kind::List(_), Value::Array(items)) => (items.len() as f64, " items"),
            (Kind::Integer | Kind::Number, Value::Int(int)) => (*int as f64, ""),
            (Kind::Integer | Kind::Number, Value::Float(float)) => (*float, ""),
            (Kind::Integer | Kind::Number, value) => (scalar::float(value)?, ""),
            _ => return None,
        };
        let (below, above) = match unit {
            "" => ("is below", "is above"),
            _ => ("has fewer than", "has more than"),
        };
        if let Some(min) = self.min.filter(|min| size < *min) {
            return Some(format!("{below} {}{unit}", number(min)));
        }
        if let Some(max) = self.max.filter(|max| size > *max) {
            return Some(format!("{above} {}{unit}", number(max)));
        }
        match (&self.matches, value) {
            (Some(pattern), Value::Str(text)) if !pattern.is_match(text) => {
                Some(format!("does not match {}", pattern.as_str()))
            }
            _ => None,
        }
    }
}

impl fmt::Display for Type {
    /// The type as a program writes it, e.g. `optional(integer { min = 1 })`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = match &self.kind {
            Kind::Enum(labels) => format!("enum {{ {} }}", quoted_list(labels)),
            Kind::List(item) => format!("list({item})"),
            Kind::Object(schema) => schema.to_string(),
            _ => self.name().to_string(),
        };
        let mut options = Vec::new();
        if let Some(min) = self.min {
            options.push(format!("min = {}", number(min)));
        }
        if let Some(max) = self.max {
            options.push(format!("max = {}", number(max)));
        }
        if let Some(pattern) = &self.matches {
            options.push(format!("matches = {:?}", pattern.as_str()));
        }
        if let Some(places) = self.places {
            options.push(format!("places = {places}"));
        }
        match &self.default {
            Some(Fill::Value(value)) => options.push(format!("default = {}", shown(value))),
            Some(Fill::Function(_)) => options.push("default = function".to_string()),
            Some(Fill::Serial(_)) => options.push("serial = true".to_string()),
            None => {}
        }
        if self.generated.is_some() {
            options.push("generated = function".to_string());
        }
        if !self.checks.is_empty() {
            options.push(format!("check = {}", checks(&self.checks)));
        }
        if let Some(description) = &self.description {
            options.push(format!("description = {description:?}"));
        }
        if !options.is_empty() {
            text = format!("{text} {{ {} }}", options.join(", "));
        }
        match self.optional {
            true => write!(formatter, "optional({text})"),
            false => formatter.write_str(&text),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub fields: Vec<(String, Type)>,
    pub strict: bool,
    /// Checks of the whole row, run once its fields have passed theirs.
    pub checks: Vec<Check>,
    /// The fields that name a row, as a primary key does.
    pub key: Vec<String>,
    pub indexes: Vec<Index>,
    pub description: Option<String>,
    pub partition: Option<Partition>,
}

/// How a store divides the rows of a table; see `partition` in `store`.
#[derive(Clone, Debug, PartialEq)]
pub struct Partition {
    /// One of the key's fields.
    pub field: String,
    /// How many partitions there are. 0 asks for as many as the store's other tables have.
    pub count: usize,
}

/// An index of a store's table; see the glossary.
#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub fields: Vec<String>,
    pub unique: bool,
    /// The test a row passes to be held, which hawk works out itself.
    pub filter: Option<crate::native::Expr>,
}

impl Index {
    /// The name of the index, which is its fields, e.g. `customer, day`.
    pub fn name(&self) -> String {
        self.fields.join(", ")
    }
}

impl fmt::Display for Index {
    /// The index as a schema's `index` or `unique` lists it, e.g. `"customer"` or
    /// `{ "email", where = |email ~= nil| }`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.filter, self.fields.as_slice()) {
            (None, [field]) => write!(formatter, "{field:?}"),
            (None, _) => write!(formatter, "{{ {} }}", quoted_list(&self.fields)),
            (Some(filter), _) => write!(formatter, "{{ {}, where = |{filter}| }}", quoted_list(&self.fields)),
        }
    }
}

impl Schema {
    /// What of the schema a program works out, each with its fingerprint, e.g. `the check on
    /// qty`. A default that is a value or a serial is among them.
    pub fn functions(&self) -> Vec<(String, Option<u128>)> {
        let mut functions = Vec::new();
        self.add_functions("", &mut functions);
        functions
    }

    fn add_functions(&self, within: &str, functions: &mut Vec<(String, Option<u128>)>) {
        for (name, check) in named(&self.checks) {
            let of = if within.is_empty() {
                "the row"
            } else {
                within.trim_end_matches('.')
            };
            functions.push((format!("the check {name}on {of}"), check.fingerprint()));
        }
        for (name, kind) in &self.fields {
            kind.add_functions(&format!("{within}{name}"), functions);
        }
    }
}

/// `checks`, each with its name, or its place from the second on, e.g. `"sold" ` or `2 `.
fn named(checks: &[Check]) -> impl Iterator<Item = (String, &Function)> {
    checks.iter().enumerate().map(|(at, (name, check))| {
        let called = match (name, at) {
            (Some(name), _) => format!("{name:?} "),
            (None, 0) => String::new(),
            (None, at) => format!("{} ", at + 1),
        };
        (called, check)
    })
}

/// The hash of `bytes` that a fingerprint is; see `Callback::fingerprint()`.
pub fn hash_of(bytes: &[u8]) -> u128 {
    use std::hash::{DefaultHasher, Hasher};
    let half = |seed: u8| {
        let mut hasher = DefaultHasher::new();
        hasher.write_u8(seed);
        hasher.write(bytes);
        u128::from(hasher.finish())
    };
    half(0) << 64 | half(1)
}

impl Type {
    fn add_functions(&self, name: &str, functions: &mut Vec<(String, Option<u128>)>) {
        for (called, check) in named(&self.checks) {
            functions.push((format!("the check {called}on {name}"), check.fingerprint()));
        }
        if let Some(generated) = &self.generated {
            functions.push((format!("the function of {name}"), generated.fingerprint()));
        }
        if let Some(fill) = &self.default {
            let print = match fill {
                Fill::Value(value) => Some(hash_of(format!("{value:?}").as_bytes())),
                Fill::Function(function) => function.fingerprint(),
                Fill::Serial(_) => Some(hash_of(b"serial")),
            };
            functions.push((format!("the default of {name}"), print));
        }
        match &self.kind {
            Kind::List(item) => item.add_functions(&format!("{name}[]"), functions),
            Kind::Object(schema) => schema.add_functions(&format!("{name}."), functions),
            _ => {}
        }
    }
}

impl Schema {
    /// The schema as JSON Schema, as `server:openapi()` describes rows. A field is
    /// required unless it is optional, has a default or is generated.
    pub fn json(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for (name, kind) in &self.fields {
            properties.insert(name.clone(), kind.json());
            if !kind.optional && kind.default.is_none() && kind.generated.is_none() {
                required.push(name.clone());
            }
        }
        let mut json = serde_json::json!({ "type": "object", "properties": properties, "required": required });
        if let Some(description) = &self.description {
            json["description"] = description.clone().into();
        }
        json
    }

    /// `value`, which has to be an object, converted to the schema; see `convert()`.
    pub fn check(&self, value: &Value<'_>) -> Result<Value<'static>, Vec<Problem>> {
        let mut problems = Vec::new();
        let fields: &[(String, Value<'static>)] = match value {
            Value::Object(fields) => fields,
            Value::Array(items) if items.is_empty() => &[],
            value => {
                return Err(vec![Problem {
                    row: None,
                    field: String::new(),
                    message: format!("{} is not an object", shown(value)),
                }])
            }
        };
        match self.object(fields, "", &mut problems) {
            Some(value) if problems.is_empty() => Ok(value),
            _ => Err(problems),
        }
    }

    /// The object of `fields` converted, or `None` once its problems are in `problems`.
    /// `path` is where the object is, e.g. `customer` or empty for a row.
    fn object(
        &self,
        fields: &[(String, Value<'static>)],
        path: &str,
        problems: &mut Vec<Problem>,
    ) -> Option<Value<'static>> {
        let before = problems.len();
        for (name, _) in fields {
            if !self.fields.iter().any(|(known, _)| known == name) {
                problems.push(Problem {
                    row: None,
                    field: joined(path, name).into_owned(),
                    message: "is not in the schema".to_string(),
                });
            }
        }
        let values = self
            .fields
            .iter()
            .map(|(name, _)| {
                fields
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(_, value)| value.borrowed())
            })
            .collect();
        let row = self.fill(values, path, problems)?;
        (problems.len() == before).then_some(Value::Object(Cow::Owned(row)))
    }

    /// The values of the row whose fields have `values`, in the schema's order,
    /// converted as `fill()` converts them. A schema without generated fields or checks,
    /// which see the row by name, makes no names.
    pub fn values(&self, values: Vec<Option<Value<'_>>>) -> Result<Vec<Value<'static>>, Vec<Problem>> {
        let mut problems = Vec::new();
        let named = !self.checks.is_empty()
            || self
                .fields
                .iter()
                .any(|(_, kind)| kind.generated.is_some() || !kind.checks.is_empty());
        if named {
            return match self.fill(values, "", &mut problems) {
                Some(row) if problems.is_empty() => Ok(row.into_iter().map(|(_, value)| value).collect()),
                _ => Err(problems),
            };
        }
        let mut row = Vec::with_capacity(self.fields.len());
        for ((name, kind), value) in self.fields.iter().zip(values) {
            let value = match value {
                Some(Value::Text(text)) if text.is_empty() => None,
                value => value,
            };
            let value = match value {
                Some(value) => Some(value),
                None => kind.fallback(name, &mut problems),
            };
            if let Some(value) = kind.convert(value, self.strict, name, &mut problems) {
                row.push(value);
            }
        }
        match problems.is_empty() {
            true => Ok(row),
            false => Err(problems),
        }
    }

    /// The row whose fields have `values`, in the schema's order, converted, or `None`
    /// once its problems are in `problems`. In turn: missing values are filled in,
    /// values converted and bounded, generated fields computed, and then the checks of
    /// each field and of the row are run. A check passes a null field, as in SQL.
    pub fn fill(
        &self,
        values: Vec<Option<Value<'_>>>,
        path: &str,
        problems: &mut Vec<Problem>,
    ) -> Option<Vec<(String, Value<'static>)>> {
        let before = problems.len();
        let mut row = Vec::with_capacity(self.fields.len());
        for ((name, kind), value) in self.fields.iter().zip(values) {
            let at = joined(path, name);
            let value = match value {
                None => None,
                Some(Value::Text(text)) if text.is_empty() => None,
                Some(value) => Some(value),
            };
            if kind.generated.is_some() {
                if value.as_ref().is_some_and(|value| !matches!(value, Value::Null)) {
                    noted(problems, &at, "is generated, so a row cannot give it".to_string());
                }
                row.push((name.clone(), Value::Null));
                continue;
            }
            let value = match value {
                Some(value) => Some(value),
                None => kind.fallback(&at, problems),
            };
            if let Some(value) = kind.convert(value, self.strict, &at, problems) {
                row.push((name.clone(), value));
            }
        }
        if problems.len() > before {
            return None;
        }
        for (position, (name, kind)) in self.fields.iter().enumerate() {
            let Some(generated) = &kind.generated else {
                continue;
            };
            let at = joined(path, name);
            match generated.call(None, &row) {
                Ok(value) => {
                    if let Some(value) = kind.convert(Some(value), false, &at, problems) {
                        row[position].1 = value;
                    }
                }
                Err(error) => noted(problems, &at, format!("could not be computed: {}", first_line(&error))),
            }
        }
        if problems.len() > before {
            return None;
        }
        for ((name, kind), (_, value)) in self.fields.iter().zip(&row) {
            if !matches!(value, Value::Null) {
                checked(&kind.checks, Some(value), &row, &joined(path, name), problems);
            }
        }
        if problems.len() == before {
            checked(&self.checks, None, &row, path, problems);
        }
        (problems.len() == before).then_some(row)
    }
}

/// Runs `checks` with `value` and `row`, and notes each that fails at `path`.
fn checked(
    checks: &[Check],
    value: Option<&Value<'_>>,
    row: &[(String, Value<'static>)],
    path: &str,
    problems: &mut Vec<Problem>,
) {
    for (name, check) in checks {
        let named = match name {
            Some(name) => format!("check {name}"),
            None => "its check".to_string(),
        };
        match check.call(value, row) {
            Ok(Value::Null | Value::Bool(false)) => noted(problems, path, format!("fails {named}")),
            Ok(_) => {}
            Err(error) => noted(problems, path, format!("{named} failed: {}", first_line(&error))),
        }
    }
}

/// The checks as a program writes them, e.g. `{ even = function }`.
fn checks(checks: &[Check]) -> String {
    let each: Vec<String> = checks
        .iter()
        .map(|(name, _)| match name {
            Some(name) => format!("{name} = function"),
            None => "function".to_string(),
        })
        .collect();
    format!("{{ {} }}", each.join(", "))
}

/// The first line of the innermost cause of `error`, as a problem shows it.
fn first_line(error: &anyhow::Error) -> String {
    let text = error.root_cause().to_string();
    text.lines().next().unwrap_or_default().to_string()
}

impl fmt::Display for Schema {
    /// The schema as a program writes it, e.g. `schema { id = integer }`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|(name, kind)| format!("{name} = {kind}"))
            .collect();
        let mut options = Vec::new();
        if self.strict {
            options.push("strict = true".to_string());
        }
        if !self.key.is_empty() {
            options.push(format!("key = {{ {} }}", quoted_list(&self.key)));
        }
        for unique in [true, false] {
            let listed: Vec<String> = self
                .indexes
                .iter()
                .filter(|index| index.unique == unique)
                .map(Index::to_string)
                .collect();
            if !listed.is_empty() {
                let name = if unique { "unique" } else { "index" };
                options.push(format!("{name} = {{ {} }}", listed.join(", ")));
            }
        }
        if !self.checks.is_empty() {
            options.push(format!("check = {}", checks(&self.checks)));
        }
        if let Some(description) = &self.description {
            options.push(format!("description = {description:?}"));
        }
        match options.is_empty() {
            true => write!(formatter, "schema {{ {} }}", fields.join(", ")),
            false => write!(
                formatter,
                "schema({{ {} }}, {{ {} }})",
                fields.join(", "),
                options.join(", ")
            ),
        }
    }
}

/// Why a value does not fit a schema. `field` is the path to it, e.g. `lines[2].sku`,
/// and `row` counts from 1 in a stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub row: Option<usize>,
    pub field: String,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(row) = self.row {
            write!(formatter, "row {row}: ")?;
        }
        match self.field.is_empty() {
            true => formatter.write_str(&self.message),
            false => write!(formatter, "{}: {}", self.field, self.message),
        }
    }
}

/// The error of rows that do not fit a schema, with at most `MOST` of their problems.
#[derive(Debug)]
pub struct Invalid(pub Vec<Problem>);

/// The most problems a stream collects before it stops reading.
const MOST: usize = 100;

impl fmt::Display for Invalid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown: Vec<String> = self.0.iter().take(3).map(Problem::to_string).collect();
        write!(formatter, "the rows do not fit the schema: {}", shown.join("; "))?;
        match self.0.len() {
            0..=3 => Ok(()),
            count if count >= MOST => write!(formatter, " (and more)"),
            count => write!(formatter, " (and {} more)", count - 3),
        }
    }
}

impl std::error::Error for Invalid {}

/// The `Invalid` that `error` was caused by, if any, also when it passed through Lua.
pub fn invalid(error: &anyhow::Error) -> Option<&Invalid> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<Invalid>()
            .or_else(|| cause.downcast_ref::<mlua::Error>().and_then(within))
    })
}

/// The `Invalid` that a Lua error holds, looking through the callbacks it was raised in.
/// `mlua::Error::source()` does not reach it, as it stops at a callback.
fn within(error: &mlua::Error) -> Option<&Invalid> {
    match error {
        mlua::Error::ExternalError(inner) => inner.downcast_ref::<Invalid>(),
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => within(cause),
        _ => None,
    }
}

/// Converts each row to a schema, and passes on the rows that fit, with its fields in
/// its order. Once a row does not fit, no more rows are passed on, the rest are
/// checked, and `finish()` fails with the problems of all of them.
pub struct Conform {
    schema: Arc<Schema>,
    read: Read,
    rows: usize,
    problems: Vec<Problem>,
    next: Box<dyn Stage>,
}

/// Where `Conform` finds each field of the schema in a row.
enum Read {
    /// At these positions, from the layout's names. `None` is a field the rows lack.
    Positions(Vec<Option<usize>>),
    /// By name in each record, as for JSON.
    Names,
    /// In the schema's order, as for CSV without a header row.
    Order,
}

impl Conform {
    pub fn new(schema: Arc<Schema>, next: Box<dyn Stage>) -> Self {
        Conform {
            schema,
            read: Read::Order,
            rows: 0,
            problems: Vec::new(),
            next,
        }
    }

    fn found(&mut self, mut problems: Vec<Problem>) {
        for problem in &mut problems {
            problem.row = Some(self.rows);
        }
        self.problems.extend(problems);
        self.problems.truncate(MOST);
    }
}

impl Stage for Conform {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.read = match stage::names(layout) {
            Some(names) => {
                let unknown: Vec<Problem> = names
                    .iter()
                    .filter(|name| !self.schema.fields.iter().any(|(field, _)| field == *name))
                    .map(|name| Problem {
                        row: None,
                        field: name.clone(),
                        message: "is not in the schema".to_string(),
                    })
                    .collect();
                if !unknown.is_empty() {
                    return Err(Invalid(unknown).into());
                }
                let position = |(field, _): &(String, Type)| names.iter().position(|name| name == field);
                Read::Positions(self.schema.fields.iter().map(position).collect())
            }
            None if layout.names_in_records() => Read::Names,
            None => Read::Order,
        };
        self.next
            .start(&Layout::named(self.schema.fields.iter().map(|(name, _)| name.as_str())))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.rows += 1;
        if self.problems.len() >= MOST {
            return Ok(());
        }
        let mut problems = Vec::new();
        let fields = &self.schema.fields;
        let values: Vec<Option<Value>> = match &self.read {
            Read::Positions(positions) => positions
                .iter()
                .map(|position| position.map(|position| record.get(position)))
                .collect(),
            Read::Names if record.named() => {
                for position in 0..record.len() {
                    let name = record.name(position).unwrap_or_default();
                    if !fields.iter().any(|(field, _)| field == name) {
                        problems.push(Problem {
                            row: None,
                            field: name.to_string(),
                            message: "is not in the schema".to_string(),
                        });
                    }
                }
                fields.iter().map(|(name, _)| record.field(name)).collect()
            }
            Read::Names | Read::Order => {
                if record.len() > fields.len() {
                    problems.push(Problem {
                        row: None,
                        field: String::new(),
                        message: format!("has {} fields, and the schema {}", record.len(), fields.len()),
                    });
                }
                (0..fields.len())
                    .map(|position| (position < record.len()).then(|| record.get(position)))
                    .collect()
            }
        };
        let row = self.schema.fill(values, "", &mut problems);
        if !problems.is_empty() {
            self.found(problems);
            return Ok(());
        }
        match (row, self.problems.is_empty()) {
            (Some(row), true) => {
                let values: Vec<Value> = row.into_iter().map(|(_, value)| value).collect();
                self.next.push(&values)
            }
            _ => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        if !self.problems.is_empty() {
            return Err(Invalid(std::mem::take(&mut self.problems)).into());
        }
        self.next.finish()
    }

    /// Once a row does not fit, the rest are read for their problems, up to `MOST`.
    fn done(&self) -> bool {
        match self.problems.is_empty() {
            true => self.next.done(),
            false => self.problems.len() >= MOST,
        }
    }
}

/// `value` as a problem shows it: text in quotes, and other values as they are written.
fn shown(value: &Value<'_>) -> String {
    match value {
        Value::Str(text) | Value::Text(text) => format!("{text:?}"),
        Value::Scalar(Scalar::Enum(..)) => format!("{:?}", value.text()),
        Value::Array(_) => "a list".to_string(),
        Value::Object(_) => "an object".to_string(),
        value => value.text().into_owned(),
    }
}

/// The type with its article, e.g. `an integer`.
fn described(kind: &Type) -> String {
    let name = kind.name();
    let article = match name.as_bytes()[0] {
        b'a' | b'e' | b'i' | b'o' | b'u' => "an",
        _ => "a",
    };
    format!("{article} {name}")
}

/// Adds the problem of the value at `path` to `problems`.
fn noted(problems: &mut Vec<Problem>, path: &str, message: String) {
    problems.push(Problem {
        row: None,
        field: path.to_string(),
        message,
    });
}

fn joined<'a>(path: &str, name: &'a str) -> Cow<'a, str> {
    match path {
        "" => Cow::Borrowed(name),
        path => Cow::Owned(format!("{path}.{name}")),
    }
}

/// `number` without a fraction when it is whole, e.g. `1` and `2.5`.
fn number(number: f64) -> String {
    match number.fract() == 0.0 && number.abs() < 1e15 {
        true => format!("{}", number as i64),
        false => number.to_string(),
    }
}

fn quoted_list(labels: &[String]) -> String {
    labels
        .iter()
        .map(|label| format!("{label:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(fields: &[(&str, Value<'static>)]) -> Value<'static> {
        Value::Object(Cow::Owned(
            fields
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
        ))
    }

    fn text(text: &str) -> Value<'static> {
        Value::Str(Cow::Owned(text.to_string()))
    }

    fn order(strict: bool) -> Schema {
        let qty = Type {
            min: Some(1.0),
            ..Type::new(Kind::Integer)
        };
        let note = Type {
            optional: true,
            ..Type::new(Kind::Text)
        };
        let line = Schema {
            fields: vec![("sku".to_string(), Type::new(Kind::Text))],
            strict,
            ..Schema::default()
        };
        Schema {
            fields: vec![
                ("qty".to_string(), qty),
                ("placed".to_string(), Type::new(Kind::Scalar(scalar::Kind::Date))),
                ("note".to_string(), note),
                (
                    "lines".to_string(),
                    Type::new(Kind::List(Box::new(Type::new(Kind::Object(Arc::new(line)))))),
                ),
            ],
            strict,
            ..Schema::default()
        }
    }

    #[test]
    fn values_are_converted_unless_strict() {
        let row = object(&[
            ("qty", text("5")),
            ("placed", text("2026-12-15")),
            ("lines", Value::Array(Cow::Owned(vec![object(&[("sku", text("a"))])]))),
        ]);
        let converted = order(false).check(&row).unwrap();
        let Value::Object(fields) = &converted else {
            panic!("{converted:?}")
        };
        assert_eq!(fields[0].1, Value::Int(5));
        assert!(matches!(fields[1].1, Value::Scalar(_)));
        assert_eq!(fields[2].1, Value::Null);
        let problems = order(true).check(&row).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].to_string(), "qty: \"5\" is not an integer");
    }

    #[test]
    fn problems_say_where_they_are() {
        let row = object(&[
            ("qty", Value::Int(0)),
            ("extra", Value::Int(1)),
            (
                "lines",
                Value::Array(Cow::Owned(vec![
                    object(&[("sku", text("a"))]),
                    object(&[("n", Value::Int(1))]),
                ])),
            ),
        ]);
        let problems: Vec<String> = order(false)
            .check(&row)
            .unwrap_err()
            .iter()
            .map(Problem::to_string)
            .collect();
        assert_eq!(
            problems,
            [
                "extra: is not in the schema",
                "qty: is below 1",
                "placed: is required",
                "lines[2].n: is not in the schema",
                "lines[2].sku: is required",
            ]
        );
    }

    #[test]
    fn untyped_text_is_converted_even_when_strict() {
        let row = object(&[
            ("qty", Value::Text("7".into())),
            ("placed", Value::Text("2026-01-02".into())),
            ("lines", Value::Array(Cow::Owned(Vec::new()))),
            ("note", Value::Text("".into())),
        ]);
        assert!(order(true).check(&row).is_ok());
    }
}

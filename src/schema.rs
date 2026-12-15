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

use std::borrow::Cow;
use std::fmt;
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
}

impl Type {
    pub fn new(kind: Kind) -> Type {
        Type {
            kind,
            optional: false,
            min: None,
            max: None,
            matches: None,
        }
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
        match self.outside(&converted) {
            Some(message) => {
                noted(problems, path, message);
                None
            }
            None => Some(converted),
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
        if !options.is_empty() {
            text = format!("{text} {{ {} }}", options.join(", "));
        }
        match self.optional {
            true => write!(formatter, "optional({text})"),
            false => formatter.write_str(&text),
        }
    }
}

#[derive(Debug)]
pub struct Schema {
    pub fields: Vec<(String, Type)>,
    pub strict: bool,
}

impl Schema {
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
                    field: joined(path, name),
                    message: "is not in the schema".to_string(),
                });
            }
        }
        let mut converted = Vec::with_capacity(self.fields.len());
        for (name, kind) in &self.fields {
            let value = fields
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.borrowed());
            if let Some(value) = kind.convert(value, self.strict, &joined(path, name), problems) {
                converted.push((name.clone(), value));
            }
        }
        (problems.len() == before).then_some(Value::Object(Cow::Owned(converted)))
    }
}

impl fmt::Display for Schema {
    /// The schema as a program writes it, e.g. `schema { id = integer }`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|(name, kind)| format!("{name} = {kind}"))
            .collect();
        write!(formatter, "schema {{ {} }}", fields.join(", "))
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
        let mut converted = Vec::with_capacity(fields.len());
        for ((name, kind), value) in fields.iter().zip(values) {
            if let Some(value) = kind.convert(value, self.schema.strict, name, &mut problems) {
                converted.push(value);
            }
        }
        if !problems.is_empty() {
            self.found(problems);
            return Ok(());
        }
        match self.problems.is_empty() {
            true => self.next.push(&converted),
            false => Ok(()),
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

fn joined(path: &str, name: &str) -> String {
    match path {
        "" => name.to_string(),
        path => format!("{path}.{name}"),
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

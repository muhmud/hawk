//! `star(olap, { name, from, fact, dimensions })`: a star schema in `olap`, kept from the
//! tables of the store `from` by a follower. `plan()` checks the definition against the
//! source's tables and declares the star's tables, and `star.lua` follows the source
//! into them.
//!
//! Glossary:
//!   source     the table of `from` that a table of the star is kept from
//!   fact       the source table whose rows the star measures, e.g. `order_lines`, and
//!              the keyed column table of `olap`, named as the star, that holds a row for
//!              each of its rows, by the source's key
//!   fact key   a column of the fact that names a row of a dimension: a source field, or
//!              a function of the source row, e.g. `day = |date(at)|`. It is named as the
//!              dimension, and is null where the source gives none
//!   measure    a plain aggregate of the fact, e.g. `sum("qty")` or `sum(|qty * price|)`.
//!              The fact holds the value it aggregates under the measure's name, and a
//!              `count()` holds none
//!   dimension  a table of `olap` named `STAR_DIMENSION`, e.g. `sales_customer`, which
//!              holds the key and the chosen columns of a source table, or is a calendar.
//!              Without history it is a keyed row table, upserted
//!   history    of a dimension, that it keeps each version of a source row: a column
//!              table keyed by the key and `version`, from 1, each valid from
//!              `valid_from` until `valid_to`. The first is valid from the beginning of
//!              time, which is null, and the current one until null. A commit that
//!              changes a chosen column closes the current version at its time, and
//!              starts the next. A fact takes the version valid at its `order`
//!   current    of a dimension with history, the keyed row table `STAR_DIMENSION_current`
//!              of each key's last version, and whether its row is deleted
//!   calendar   a dimension of the dates `from` to `to` by `date`, with `year`, `quarter`,
//!              `month`, `day` and `weekday`, from 1 for Monday. It has no source

use std::sync::Arc;

use mlua::{AnyUserData, Lua, ObjectLike, Table, Value};

use super::plan::SelectExpr;
use super::schema::LuaSchema;
use super::store::LuaStore;
use super::stream::Aggregate;
use crate::scalar::{self, Scalar};
use crate::schema::{Kind, Schema, Type};
use crate::value::Value as Field;
use crate::window::Function as WindowFunction;

const PRELUDE: &str = include_str!("star.lua");

/// The most days a calendar has, about 270 years.
const DAYS: i64 = 100_000;

/// Defines `star()` in `env`, a program's.
pub(super) fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    let plan = lua.create_function(|lua, (olap, spec): (Value, Value)| plan(lua, olap, spec))?;
    lua.load(PRELUDE)
        .set_name("=star")
        .set_environment(env.clone())
        .call::<()>(plan)
}

fn fail<T>(message: impl std::fmt::Display) -> mlua::Result<T> {
    Err(mlua::Error::runtime(format!("star: {message}")))
}

/// The type of a field of the star copied from `source`, without its checks, defaults
/// or functions, which are the source's to apply.
fn plain(source: &Type, optional: bool) -> Type {
    Type {
        optional,
        places: source.places,
        ..Type::new(source.kind.clone())
    }
}

/// Whether values of `a` and of `b` can be equal, so a fact key of one joins a
/// dimension key of the other.
fn joins(a: &Kind, b: &Kind) -> bool {
    match (a, b) {
        (Kind::Scalar(a), Kind::Scalar(b)) => a == b,
        (Kind::Integer | Kind::Number, Kind::Integer | Kind::Number) => true,
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

/// The schema of the source table `name` of `from`.
fn source(from: &crate::store::Store, what: &str, name: &str) -> mlua::Result<Arc<Schema>> {
    match from.schema_of(name) {
        Some(Ok(schema)) => Ok(schema),
        Some(Err(error)) => fail(format!("{what}: {error:#}")),
        None => fail(format!("{what}: the store from has no table called \"{name}\"")),
    }
}

fn field<'a>(schema: &'a Schema, name: &str) -> Option<&'a Type> {
    schema
        .fields
        .iter()
        .find(|(known, _)| known == name)
        .map(|(_, kind)| kind)
}

/// A dimension as `plan()` reads it.
struct Dimension {
    name: String,
    /// The source table and its schema, or none for a calendar.
    source: Option<(String, Arc<Schema>)>,
    /// The key field of the dimension's table.
    key: String,
    key_type: Type,
    columns: Vec<(String, Type)>,
    /// A calendar's first and last dates.
    dates: Option<(jiff::civil::Date, jiff::civil::Date)>,
    /// See the glossary.
    history: bool,
}

/// The fields a dimension with history adds to the key and chosen columns of its source.
const VERSIONED: [&str; 4] = ["version", "valid_from", "valid_to", "deleted"];

/// A date that `value` gives, as text such as `"2020-01-01"` or as a date.
fn date(what: &str, value: Value) -> mlua::Result<jiff::civil::Date> {
    let given = super::row::from_lua(value, 0).map_err(|error| mlua::Error::runtime(error.to_string()));
    match given? {
        Field::Scalar(Scalar::Date(date)) => Ok(date),
        Field::Str(text) | Field::Text(text) => match text.parse() {
            Ok(date) => Ok(date),
            Err(_) => fail(format!("{what} is a date, e.g. \"2020-01-01\", not \"{text}\"")),
        },
        _ => fail(format!("{what} is a date, e.g. \"2020-01-01\"")),
    }
}

fn names(what: &str, value: Value) -> mlua::Result<Vec<String>> {
    match value {
        Value::Table(list) => match list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>() {
            Ok(names) if !names.is_empty() => Ok(names),
            _ => fail(format!("{what} is a list of names of fields, e.g. {{ \"name\" }}")),
        },
        _ => fail(format!("{what} is a list of names of fields, e.g. {{ \"name\" }}")),
    }
}

fn dimension(from: &crate::store::Store, name: &str, spec: Value) -> mlua::Result<Dimension> {
    let what = format!("dimension {name}");
    let Value::Table(spec) = spec else {
        return fail(format!(
            "{what} is a table, e.g. {{ table = \"customers\", key = \"id\", columns = {{ \"name\" }} }}"
        ));
    };
    let (mut table, mut key, mut columns, mut calendar) = (None, None, None, None);
    let mut history = false;
    for pair in spec.pairs::<String, Value>() {
        match pair? {
            (option, Value::String(text)) if option == "table" => table = Some(text.to_str()?.to_string()),
            (option, Value::String(text)) if option == "key" => key = Some(text.to_str()?.to_string()),
            (option, value) if option == "columns" => columns = Some(names(&format!("{what}: columns"), value)?),
            (option, Value::Table(range)) if option == "calendar" => calendar = Some(range),
            (option, Value::Boolean(on)) if option == "history" => history = on,
            (option, _) if option == "history" => return fail(format!("{what}: history is true or false")),
            (option, _) if option == "table" || option == "key" => return fail(format!("{what}: {option} is a name")),
            (option, _) if option == "calendar" => {
                return fail(format!(
                    "{what}: calendar is a table, e.g. {{ from = \"2020-01-01\", to = \"2030-12-31\" }}"
                ))
            }
            (option, _) => {
                return fail(format!(
                    "{what}: no option is called \"{option}\"; there are table, key, columns, history and calendar"
                ))
            }
        }
    }
    if let Some(range) = calendar {
        if table.is_some() || key.is_some() || columns.is_some() || history {
            return fail(format!("{what}: a calendar has no table, key, columns or history"));
        }
        let first = date(&format!("{what}: calendar from"), range.get("from")?)?;
        let last = date(&format!("{what}: calendar to"), range.get("to")?)?;
        let days = first.until(last).map(|span| span.get_days() as i64).unwrap_or(-1);
        if days < 0 {
            return fail(format!("{what}: the calendar's to is before its from"));
        }
        if days >= DAYS {
            return fail(format!("{what}: a calendar has at most {DAYS} days"));
        }
        let integer = |name: &str| (name.to_string(), Type::new(Kind::Integer));
        return Ok(Dimension {
            name: name.to_string(),
            source: None,
            key: "date".to_string(),
            key_type: Type::new(Kind::Scalar(scalar::Kind::Date)),
            columns: ["year", "quarter", "month", "day", "weekday"].map(integer).to_vec(),
            dates: Some((first, last)),
            history: false,
        });
    }
    let Some(table) = table else {
        return fail(format!("{what} names its table, or is a calendar"));
    };
    let schema = source(from, &what, &table)?;
    let key = key.unwrap_or_else(|| schema.key.join(", "));
    if schema.key != [key.clone()] {
        return fail(format!(
            "{what}: the key of \"{table}\" is {}, which a dimension's key has to be, and has to be one field",
            schema.key.join(", ")
        ));
    }
    let key_type = plain(field(&schema, &key).expect("a key is a field"), false);
    let mut chosen = Vec::new();
    for column in columns.unwrap_or_default() {
        let Some(kind) = field(&schema, &column) else {
            return fail(format!("{what}: \"{table}\" has no field called {column}"));
        };
        if column == key || chosen.iter().any(|(name, _)| name == &column) {
            return fail(format!("{what}: columns names {column} twice, or names the key"));
        }
        if history && VERSIONED.contains(&column.as_str()) {
            return fail(format!(
                "{what}: a dimension with history has a field called {column} of its own, so columns cannot name it"
            ));
        }
        chosen.push((column, plain(kind, true)));
    }
    Ok(Dimension {
        name: name.to_string(),
        source: Some((table, schema)),
        key,
        key_type,
        columns: chosen,
        dates: None,
        history,
    })
}

/// The rows of a calendar from `first` to `last`; see the glossary.
fn calendar(lua: &Lua, first: jiff::civil::Date, last: jiff::civil::Date) -> mlua::Result<Table> {
    let rows = lua.create_table()?;
    let mut day = first;
    loop {
        let fields = vec![
            ("date".to_string(), Field::Scalar(Scalar::Date(day))),
            ("year".to_string(), Field::Int(day.year().into())),
            ("quarter".to_string(), Field::Int(((day.month() - 1) / 3 + 1).into())),
            ("month".to_string(), Field::Int(day.month().into())),
            ("day".to_string(), Field::Int(day.day().into())),
            (
                "weekday".to_string(),
                Field::Int(day.weekday().to_monday_one_offset().into()),
            ),
        ];
        rows.raw_push(super::row::to_lua(lua, Field::Object(fields.into()))?)?;
        if day >= last {
            return Ok(rows);
        }
        day = day
            .tomorrow()
            .map_err(|error| mlua::Error::runtime(format!("star: {error}")))?;
    }
}

/// Checks the definition `spec` of a star in `olap`, declares its tables, and gives the
/// plan that `star.lua` follows the source by.
fn plan(lua: &Lua, olap: Value, spec: Value) -> mlua::Result<Table> {
    let Value::UserData(olap) = olap else {
        return fail("the first argument is the store that holds the star, e.g. store(\"olap\")");
    };
    if !olap.is::<LuaStore>() {
        return fail("the first argument is the store that holds the star, e.g. store(\"olap\")");
    }
    let Value::Table(spec) = spec else {
        return fail("the second argument is a table of name, from, fact and dimensions");
    };
    let (mut name, mut from, mut fact, mut dimensions) = (None, None, None, None);
    for pair in spec.pairs::<String, Value>() {
        match pair? {
            (option, Value::String(text)) if option == "name" => name = Some(text.to_str()?.to_string()),
            (option, Value::UserData(store)) if option == "from" && store.is::<LuaStore>() => {
                from = Some(store.borrow::<LuaStore>()?.store.clone())
            }
            (option, Value::Table(table)) if option == "fact" => fact = Some(table),
            (option, Value::Table(table)) if option == "dimensions" => dimensions = Some(table),
            (option, _) if option == "name" => return fail("name is the star's name, e.g. \"sales\""),
            (option, _) if option == "from" => return fail("from is a store of this program, e.g. store(\"shop\")"),
            (option, _) if option == "fact" || option == "dimensions" => return fail(format!("{option} is a table")),
            (option, _) => {
                return fail(format!(
                    "no option is called \"{option}\"; there are name, from, fact and dimensions"
                ))
            }
        }
    }
    let (Some(name), Some(from), Some(fact)) = (name, from, fact) else {
        return fail("a star has a name, from and fact");
    };
    if name.is_empty() || name.starts_with(':') {
        return fail(format!("name \"{name}\" cannot be a table's"));
    }
    let mut read = Vec::new();
    for pair in dimensions.iter().flat_map(|table| table.pairs::<String, Value>()) {
        let (dimension_name, spec) = pair?;
        read.push(dimension(&from, &dimension_name, spec)?);
    }
    let dimensions = read;
    let (mut table, mut order, mut keys, mut measures) = (None, None, None, None);
    for pair in fact.pairs::<String, Value>() {
        match pair? {
            (option, Value::String(text)) if option == "table" => table = Some(text.to_str()?.to_string()),
            (option, Value::String(text)) if option == "order" => order = Some(text.to_str()?.to_string()),
            (option, Value::Table(given)) if option == "keys" => keys = Some(given),
            (option, Value::Table(given)) if option == "measures" => measures = Some(given),
            (option, _) if option == "table" || option == "order" => return fail(format!("fact: {option} is a name")),
            (option, _) if option == "keys" || option == "measures" => {
                return fail(format!("fact: {option} is a table"))
            }
            (option, _) => {
                return fail(format!(
                    "fact: no option is called \"{option}\"; there are table, order, keys and measures"
                ))
            }
        }
    }
    let Some(table) = table else {
        return fail("fact: table names the source table, e.g. \"order_lines\"");
    };
    let schema = source(&from, "fact", &table)?;
    let mut fields: Vec<(String, Type)> = Vec::new();
    let select = lua.create_table()?;
    let mut add = |name: &str, kind: Type, column: Value| -> mlua::Result<()> {
        if fields.iter().any(|(known, _)| known == name) {
            return fail(format!("fact: two of its columns are called {name}"));
        }
        fields.push((name.to_string(), kind));
        select.set(name, column)
    };
    for key in &schema.key {
        let kind = field(&schema, key).expect("a key is a field");
        add(key, plain(kind, false), Value::String(lua.create_string(key)?))?;
    }
    if let Some(order) = &order {
        let Some(kind) = field(&schema, order) else {
            return fail(format!(
                "fact: order names {order}, which \"{table}\" has no field called"
            ));
        };
        if !schema.key.contains(order) {
            add(
                order,
                plain(kind, kind.optional),
                Value::String(lua.create_string(order)?),
            )?;
        }
    }
    let (mut given, mut named) = (Vec::new(), Vec::new());
    for pair in keys.iter().flat_map(|keys| keys.pairs::<String, Value>()) {
        given.push(pair?);
    }
    for (key, column) in given {
        let Some(dimension) = dimensions.iter().find(|dimension| dimension.name == key) else {
            return fail(format!("fact: the key {key} names no dimension"));
        };
        let kind = match &column {
            Value::String(field_name) => {
                let field_name = field_name.to_str()?.to_string();
                let Some(kind) = field(&schema, &field_name) else {
                    return fail(format!(
                        "fact: the key {key} names {field_name}, which \"{table}\" has no field called"
                    ));
                };
                if !joins(&kind.kind, &dimension.key_type.kind) {
                    return fail(format!(
                        "fact: the key {key} is {field_name}, of {}, which cannot equal the dimension's key, of {}",
                        kind.name(),
                        dimension.key_type.name()
                    ));
                }
                plain(kind, true)
            }
            Value::Function(_) => plain(&dimension.key_type, true),
            _ => {
                return fail(format!(
                    "fact: the key {key} is a field's name or a function of the row"
                ))
            }
        };
        add(&key, kind, column)?;
        named.push(key);
    }
    let timestamp = Kind::Scalar(scalar::Kind::Timestamp);
    let timed = order
        .as_ref()
        .and_then(|order| field(&schema, order))
        .is_some_and(|kind| joins(&kind.kind, &timestamp));
    for dimension in &dimensions {
        if !named.contains(&dimension.name) {
            return fail(format!(
                "dimension {}: the fact has no key that names it",
                dimension.name
            ));
        }
        if dimension.history && !timed {
            return fail(format!(
                "dimension {}: a dimension with history needs the fact's order to be a timestamp, by which a fact takes a version",
                dimension.name
            ));
        }
    }
    let kinds = lua.create_table()?;
    let mut given = Vec::new();
    for pair in measures.iter().flat_map(|measures| measures.pairs::<String, Value>()) {
        given.push(pair?);
    }
    let plain_aggregate = |measure: &str| {
        fail::<()>(format!(
            "fact: the measure {measure} is a plain aggregate of the source's fields, e.g. sum(\"qty\") or sum(|qty * price|)"
        ))
    };
    for (measure, aggregate) in given {
        let Value::UserData(data) = &aggregate else {
            plain_aggregate(&measure)?;
            continue;
        };
        let Ok(aggregate) = data.borrow::<Aggregate>() else {
            plain_aggregate(&measure)?;
            continue;
        };
        let SelectExpr::Aggregate(WindowFunction::Aggregate(kind), of, None) = &aggregate.0 else {
            plain_aggregate(&measure)?;
            continue;
        };
        kinds.set(measure.as_str(), kind.name())?;
        match of.as_deref() {
            None => {}
            Some(SelectExpr::Name(column)) => {
                let Some(source_kind) = field(&schema, column) else {
                    return fail(format!(
                        "fact: the measure {measure} reads {column}, which \"{table}\" has no field called"
                    ));
                };
                add(
                    &measure,
                    plain(source_kind, true),
                    Value::String(lua.create_string(column)?),
                )?;
            }
            Some(of @ SelectExpr::Compute(_)) => {
                // `select` takes the expression of an `Aggregate` as it is, so one that
                // wraps the function's expression is a column `select` computes.
                let column = lua.create_userdata(Aggregate(of.clone()))?;
                add(
                    &measure,
                    Type {
                        optional: true,
                        ..Type::new(Kind::Any)
                    },
                    Value::UserData(column),
                )?;
            }
            Some(_) => plain_aggregate(&measure)?,
        }
    }
    let declare = |name: &str, schema: Schema, options: Table| -> mlua::Result<Value> {
        let schema = lua.create_userdata(LuaSchema(Arc::new(schema)))?;
        olap.call_method("table", (name, schema, options))
    };
    let fact_options = lua.create_table()?;
    fact_options.set("engine", "columns")?;
    if let Some(order) = &order {
        fact_options.set("order", order.as_str())?;
    }
    let fact_schema = Schema {
        fields,
        key: schema.key.clone(),
        ..Schema::default()
    };
    let facts = declare(&name, fact_schema, fact_options)?;
    let source_fields = |schema: &Schema| lua.create_sequence_from(schema.fields.iter().map(|(name, _)| name.as_str()));
    let parts = lua.create_table()?;
    let optional = |kind: Kind| Type {
        optional: true,
        ..Type::new(kind)
    };
    for dimension in &dimensions {
        let table_name = format!("{name}_{}", dimension.name);
        let key = (dimension.key.clone(), dimension.key_type.clone());
        let version = ("version".to_string(), Type::new(Kind::Integer));
        let valid_from = ("valid_from".to_string(), optional(timestamp.clone()));
        let (schema, options, current) = match dimension.history {
            false => {
                let mut fields = vec![key];
                fields.extend(dimension.columns.iter().cloned());
                let schema = Schema {
                    fields,
                    key: vec![dimension.key.clone()],
                    ..Schema::default()
                };
                let options = lua.create_table()?;
                if let Some((first, last)) = dimension.dates {
                    options.set("rows", calendar(lua, first, last)?)?;
                }
                (schema, options, None)
            }
            true => {
                let mut fields = vec![key.clone(), version.clone(), valid_from.clone()];
                fields.push(("valid_to".to_string(), optional(timestamp.clone())));
                fields.extend(dimension.columns.iter().cloned());
                let schema = Schema {
                    fields,
                    key: vec![dimension.key.clone(), "version".to_string()],
                    ..Schema::default()
                };
                let options = lua.create_table()?;
                options.set("engine", "columns")?;
                let mut fields = vec![key, version, valid_from];
                fields.push(("deleted".to_string(), Type::new(Kind::Boolean)));
                fields.extend(dimension.columns.iter().cloned());
                let current = Schema {
                    fields,
                    key: vec![dimension.key.clone()],
                    ..Schema::default()
                };
                let current = declare(&format!("{table_name}_current"), current, lua.create_table()?)?;
                (schema, options, Some(current))
            }
        };
        let target = declare(&table_name, schema, options)?;
        let part = lua.create_table()?;
        if let Some(current) = current {
            part.set("current", current)?;
            part.set("time", order.as_deref())?;
        }
        part.set("name", dimension.name.as_str())?;
        if dimension.dates.is_some() {
            part.set("calendar", true)?;
        }
        part.set("target", target)?;
        part.set("key", dimension.key.as_str())?;
        part.set(
            "columns",
            lua.create_sequence_from(dimension.columns.iter().map(|(name, _)| name.as_str()))?,
        )?;
        if let Some((source, schema)) = &dimension.source {
            part.set("source", source.as_str())?;
            part.set("fields", source_fields(schema)?)?;
            let select = lua.create_table()?;
            select.set(dimension.key.as_str(), dimension.key.as_str())?;
            for (column, _) in &dimension.columns {
                select.set(column.as_str(), column.as_str())?;
            }
            part.set("select", select)?;
        }
        parts.raw_push(part)?;
    }
    let plan = lua.create_table()?;
    plan.set("name", name.as_str())?;
    plan.set("reader", format!("star:{name}"))?;
    plan.set("from", spec.get::<AnyUserData>("from")?)?;
    plan.set("into", olap)?;
    let fact_part = lua.create_table()?;
    fact_part.set("source", table.as_str())?;
    fact_part.set("target", facts)?;
    fact_part.set("fields", source_fields(&schema)?)?;
    fact_part.set("key", lua.create_sequence_from(schema.key.iter().map(String::as_str))?)?;
    fact_part.set("select", select)?;
    plan.set("fact", fact_part)?;
    plan.set("measures", kinds)?;
    plan.set("dimensions", parts)?;
    Ok(plan)
}

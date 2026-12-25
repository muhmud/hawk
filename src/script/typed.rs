//! Scalars in Lua: `Typed` is a scalar value, and `Type` is the global that names a kind,
//! e.g. `decimal`, which converts a value when called.

use mlua::{Error, Lua, MetaMethod, UserData, UserDataFields, UserDataMethods};

use super::row::{from_lua, pass, received, to_lua, Passed};
use std::sync::Arc;

use bigdecimal::ToPrimitive;

use crate::native::Maker;
use crate::scalar::{self, Kind, Op, Scalar, Whole};
use crate::temporal;
use crate::value::Value;

/// A scalar as a Lua value. It takes `+`, `-`, `*` and `/` as `scalar::arithmetic()`
/// allows, `//`, `%` and `^` as `scalar::whole()` allows, the comparisons of
/// `scalar::compare()`, `..` and `tostring()`.
///
/// NOTE: `==` with a plain number reaches `__eq` only in hawk's Lua; see
/// `vendor/README.md`.
pub struct Typed(pub Scalar);

/// Any Lua value as an operand of a scalar.
fn operand(value: mlua::Value) -> mlua::Result<Value<'static>> {
    from_lua(value, 0).map_err(|error| Error::runtime(error.to_string()))
}

/// What `operand()` gives, for a value that came as `Passed`.
fn taken(value: Passed) -> mlua::Result<Value<'static>> {
    received(value).map_err(|error| Error::runtime(error.to_string()))
}

fn failed(error: anyhow::Error) -> Error {
    Error::runtime(error.to_string())
}

impl UserData for Typed {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("kind", |_, this| Ok(this.0.kind().name()));
        fields.add_field_method_get("amount", |lua, this| match &this.0 {
            Scalar::Money(amount, ..) => to_lua(lua, Value::Scalar(Scalar::Decimal(amount.clone().into()))),
            _ => Ok(mlua::Value::Nil),
        });
        fields.add_field_method_get("currency", |_, this| match &this.0 {
            Scalar::Money(_, currency, _) => Ok(Some(currency.to_string())),
            _ => Ok(None),
        });
        fields.add_field_method_get("places", |_, this| match &this.0 {
            Scalar::Money(_, _, places) => Ok(places.map(|places| places.count)),
            _ => Ok(None),
        });
        for part in [
            "year", "month", "day", "weekday", "hour", "minute", "second", "unix", "seconds",
        ] {
            fields.add_field_method_get(part, move |lua, this| match temporal::part(&this.0, part) {
                Some(value) => to_lua(lua, value),
                None => Ok(mlua::Value::Nil),
            });
        }
        fields.add_field_method_get("prefix", |_, this| match &this.0 {
            Scalar::Ip(ip) => Ok(ip.prefix()),
            _ => Ok(None),
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for (meta, op) in [
            (MetaMethod::Add, Op::Add),
            (MetaMethod::Sub, Op::Sub),
            (MetaMethod::Mul, Op::Mul),
            (MetaMethod::Div, Op::Div),
        ] {
            methods.add_meta_function(meta, move |lua, (a, b): (Passed, Passed)| {
                pass(lua, scalar::arithmetic(op, &taken(a)?, &taken(b)?).map_err(failed)?)
            });
        }
        for (meta, op) in [
            (MetaMethod::IDiv, Whole::Quotient),
            (MetaMethod::Mod, Whole::Remainder),
            (MetaMethod::Pow, Whole::Power),
        ] {
            methods.add_meta_function(meta, move |lua, (a, b): (Passed, Passed)| {
                pass(lua, scalar::whole(op, &taken(a)?, &taken(b)?).map_err(failed)?)
            });
        }
        // What Lua's own functions take this for when they want a number; see
        // `usertonumber()` in `lapi.c`. A whole number that fits is an integer.
        methods.add_meta_method("__tonumber", |_, this, ()| {
            Ok(match &this.0 {
                Scalar::Int128(value) => match i64::try_from(*value) {
                    Ok(value) => mlua::Value::Integer(value),
                    Err(_) => mlua::Value::Number(*value as f64),
                },
                Scalar::Decimal(value) => {
                    let value = value.big();
                    match value.to_i64().filter(|_| value.is_integer()) {
                        Some(value) => mlua::Value::Integer(value),
                        None => value.to_f64().map_or(mlua::Value::Nil, mlua::Value::Number),
                    }
                }
                _ => mlua::Value::Nil,
            })
        });
        methods.add_meta_method(MetaMethod::Unm, |lua, this, ()| {
            let value = Value::Scalar(this.0.clone());
            to_lua(
                lua,
                scalar::arithmetic(Op::Mul, &value, &Value::Int(-1)).map_err(failed)?,
            )
        });
        methods.add_meta_function(MetaMethod::Eq, |_, (a, b): (Passed, Passed)| {
            let (a, b) = (taken(a)?, taken(b)?);
            let typed = matches!(a, Value::Scalar(_)) && matches!(b, Value::Scalar(_));
            match scalar::compare(&a, &b) {
                Ok(Some(order)) => Ok(order.is_eq()),
                // Two typed values that have no order are simply not equal. A number
                // or a string that cannot be compared is an error, as it would
                // otherwise never match, e.g. `r.day == "2024-03-01"`.
                _ if typed => Ok(false),
                _ => Err(Error::runtime(format!(
                    "cannot compare \"{}\" ({}) and \"{}\" ({}) with ==; convert one to the type of the other",
                    a.text(),
                    a.kind(),
                    b.text(),
                    b.kind()
                ))),
            }
        });
        for (meta, holds) in [
            (
                MetaMethod::Lt,
                std::cmp::Ordering::is_lt as fn(std::cmp::Ordering) -> bool,
            ),
            (MetaMethod::Le, std::cmp::Ordering::is_le),
        ] {
            methods.add_meta_function(meta, move |_, (a, b): (Passed, Passed)| ordered(a, b, holds));
        }
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.to_string()));
        methods.add_meta_function(MetaMethod::Concat, |_, (a, b): (mlua::Value, mlua::Value)| {
            Ok(format!("{}{}", a.to_string()?, b.to_string()?))
        });
        methods.add_meta_method(MetaMethod::Len, |_, this, ()| match &this.0 {
            Scalar::Bytes(bytes) => Ok(bytes.len()),
            other => Err(Error::runtime(format!("{} has no length", other.kind().name()))),
        });
        methods.add_method("within", |_, this, network: mlua::Value| {
            let network = scalar::convert(Kind::Ip, &operand(network)?).map_err(failed)?;
            match (&this.0, network) {
                (Scalar::Ip(ip), Value::Scalar(Scalar::Ip(network))) => Ok(ip.within(&network)),
                _ => Err(Error::runtime("within: expected an ip and a network")),
            }
        });
    }
}

/// The metatable of a decimal that Lua holds as a number, which hawk's Lua keeps apart
/// from that of other numbers; see `vendor/README.md`. Lua adds, subtracts, multiplies and orders such decimals
/// itself, and calls these for what it leaves: a division, a float or another kind of
/// value as the other operand, and a result that does not fit. They work as the
/// operators of a `Typed` decimal do.
fn numbers(lua: &Lua) -> mlua::Result<mlua::Table> {
    let meta = lua.create_table()?;
    for (name, op) in [
        ("__add", Op::Add),
        ("__sub", Op::Sub),
        ("__mul", Op::Mul),
        ("__div", Op::Div),
    ] {
        let function = lua.create_function(move |lua, (a, b): (Passed, Passed)| {
            pass(lua, scalar::arithmetic(op, &taken(a)?, &taken(b)?).map_err(failed)?)
        })?;
        meta.raw_set(name, function)?;
    }
    for (name, op) in [
        ("__idiv", Whole::Quotient),
        ("__mod", Whole::Remainder),
        ("__pow", Whole::Power),
    ] {
        let function = lua.create_function(move |lua, (a, b): (Passed, Passed)| {
            pass(lua, scalar::whole(op, &taken(a)?, &taken(b)?).map_err(failed)?)
        })?;
        meta.raw_set(name, function)?;
    }
    let negated = lua.create_function(|lua, value: mlua::Value| {
        to_lua(
            lua,
            scalar::arithmetic(Op::Mul, &operand(value)?, &Value::Int(-1)).map_err(failed)?,
        )
    })?;
    meta.raw_set("__unm", negated)?;
    for (name, holds) in [
        ("__lt", std::cmp::Ordering::is_lt as fn(std::cmp::Ordering) -> bool),
        ("__le", std::cmp::Ordering::is_le),
    ] {
        let function = lua.create_function(move |_, (a, b): (Passed, Passed)| ordered(a, b, holds))?;
        meta.raw_set(name, function)?;
    }
    let field = lua.create_function(|_, (_, name): (mlua::Value, mlua::Value)| {
        Ok(
            match name.as_string().map(|name| name.as_bytes() == b"kind".as_slice()) {
                Some(true) => Some(Kind::Decimal.name()),
                _ => None,
            },
        )
    })?;
    meta.raw_set("__index", field)?;
    Ok(meta)
}

/// Whether `holds` is true of the order of two values of which one is a scalar. It is
/// false with nil, as for any other value in hawk's Lua.
fn ordered(a: Passed, b: Passed, holds: fn(std::cmp::Ordering) -> bool) -> mlua::Result<bool> {
    let (a, b) = (taken(a)?, taken(b)?);
    if a == Value::Null || b == Value::Null {
        return Ok(false);
    }
    match scalar::compare(&a, &b).map_err(failed)? {
        Some(order) => Ok(holds(order)),
        None => Err(Error::runtime(format!(
            "cannot order \"{}\" ({}) and \"{}\" ({})",
            a.text(),
            a.kind(),
            b.text(),
            b.kind()
        ))),
    }
}

/// The functions of `temporal::UNITS` by name. They are made once for `lua`, so that
/// `own()` can tell them from a function of the program.
fn units(lua: &Lua) -> mlua::Result<mlua::Table> {
    const UNITS: &str = "hawk.units";
    if let Some(units) = lua.named_registry_value::<Option<mlua::Table>>(UNITS)? {
        return Ok(units);
    }
    let units = lua.create_table()?;
    for (name, length) in temporal::UNITS {
        let unit = lua.create_function(move |lua, count: f64| {
            to_lua(
                lua,
                scalar::convert(Kind::Duration, &Value::Float(count * length)).map_err(failed)?,
            )
        })?;
        units.raw_set(name, unit)?;
    }
    lua.set_named_registry_value(UNITS, &units)?;
    Ok(units)
}

/// Whether the global of `env` that `maker` names is hawk's own.
pub(super) fn own(lua: &Lua, env: &mlua::Table, maker: Maker) -> bool {
    match (maker, env.get::<mlua::Value>(maker.name())) {
        (Maker::Type(kind), Ok(mlua::Value::UserData(data))) => data.borrow::<Type>().is_ok_and(|own| own.0 == kind),
        (Maker::Unit(name, _), Ok(mlua::Value::Function(function))) => units(lua)
            .and_then(|units| units.get::<mlua::Function>(name))
            .is_ok_and(|own| own == function),
        _ => false,
    }
}

/// The global for a kind. `decimal(value)` converts a value as `scalar::convert()` does,
/// `money(amount, currency [, places])` makes money from an amount, and
/// `date(text, format)` reads a date or time in a `strptime` format.
pub struct Type(pub Kind);

impl UserData for Type {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.name()));
        methods.add_meta_method(
            MetaMethod::Call,
            |lua, this, (value, rest): (mlua::Value, mlua::Variadic<mlua::Value>)| {
                let value = match (&value, this.0) {
                    (mlua::Value::String(text), Kind::Bytes) => Value::Scalar(Scalar::Bytes(text.as_bytes().to_vec())),
                    _ => operand(value)?,
                };
                pass(lua, this.convert(value, &rest)?)
            },
        );
    }
}

impl Type {
    /// Converts `value`, with what a program gave after it. Money takes a currency, a
    /// number of decimal places and a rounding mode. A date or time takes a `strptime`
    /// format, which is text with a `%` in it, and a zone, in either order.
    fn convert(&self, value: Value<'static>, rest: &[mlua::Value]) -> mlua::Result<Value<'static>> {
        let text = |value: &mlua::Value| {
            value
                .as_string()
                .and_then(|text| text.to_str().ok().map(|text| text.to_string()))
        };
        let invalid = |takes: &str| Error::runtime(format!("{}: takes a value{takes}", self.0.name()));
        let converted = match (self.0, rest) {
            (kind, []) => scalar::convert(kind, &value),
            (Kind::Money, [currency, rest @ ..]) if rest.len() <= 2 => {
                let currency =
                    text(currency).ok_or_else(|| invalid(", a currency, decimal places and a rounding mode"))?;
                let places = match rest.first() {
                    Some(mlua::Value::Integer(places)) if (0..=255).contains(places) => Some(*places as u8),
                    Some(mlua::Value::Nil) | None => None,
                    Some(_) => return Err(invalid(", a currency, decimal places and a rounding mode")),
                };
                let mode = rest.get(1).and_then(text);
                scalar::money(&value, &currency, places, mode.as_deref())
            }
            (kind @ (Kind::Timestamp | Kind::DateTime | Kind::Date | Kind::Time), rest) if rest.len() <= 2 => {
                let (mut format, mut zone) = (None, None);
                for option in rest {
                    match text(option) {
                        Some(option) if option.contains('%') && format.is_none() => format = Some(option),
                        Some(option) if zone.is_none() => zone = Some(option),
                        _ => return Err(invalid(", a format and a zone")),
                    }
                }
                match (&value, format, zone) {
                    (Value::Null, ..) => Ok(Value::Null),
                    (value, Some(format), Some(zone)) if kind != Kind::Timestamp => {
                        let read = temporal::parse(Kind::Timestamp, &value.text(), &format, None).map_err(failed)?;
                        temporal::convert_in(kind, &Value::Scalar(read), &zone)
                            .map(|scalar| scalar.map_or(Value::Null, Value::Scalar))
                    }
                    (value, Some(format), zone) => {
                        temporal::parse(kind, &value.text(), &format, zone.as_deref()).map(Value::Scalar)
                    }
                    (value, None, Some(zone)) => match temporal::convert_in(kind, value, &zone) {
                        Ok(Some(scalar)) => Ok(Value::Scalar(scalar)),
                        Ok(None) => scalar::convert(kind, value),
                        Err(error) => Err(error),
                    },
                    (value, None, None) => scalar::convert(kind, value),
                }
            }
            _ => return Err(invalid(" and nothing else")),
        };
        converted.map_err(failed)
    }
}

/// The type that `enum { labels }` gives. Called, it converts a value as
/// `scalar::enumerate()` does.
pub struct EnumType(Arc<Vec<String>>);

impl UserData for EnumType {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("enum {}", this.0.join(", ")))
        });
        methods.add_meta_method(MetaMethod::Call, |lua, this, value: mlua::Value| {
            to_lua(lua, scalar::enumerate(&this.0, &operand(value)?).map_err(failed)?)
        });
    }
}

fn enumeration(_: &Lua, labels: Vec<String>) -> mlua::Result<EnumType> {
    let mut known = labels.clone();
    known.sort();
    known.dedup();
    match labels.is_empty() || known.len() != labels.len() {
        true => Err(Error::runtime("enum: expected a list of labels, each given once")),
        false => Ok(EnumType(Arc::new(labels))),
    }
}

/// Whether `value` is the global of a kind or an enum.
fn is_type(value: &mlua::Value) -> bool {
    let mlua::Value::UserData(data) = value else {
        return false;
    };
    data.is::<Type>() || data.is::<EnumType>()
}

/// `cast(column, type, ...)` in Lua: a function of the row that gives the column
/// converted by the type, which is passed anything after it, e.g. the currency of
/// `cast("net", money, "EUR", 2)`.
const CAST: &str = "local is_type = ...
return function(column, type, ...)
    if not is_type(type) then
        error('cast: expected a column and a type, e.g. cast(\"amount\", decimal)', 2)
    end
    local rest = table.pack(...)
    return function(r) return type(r[column], table.unpack(rest, 1, rest.n)) end
end";

/// `format(value, [style], [places], [zone])`, where the places are a number and the
/// zone is the second text; see `scalar::format()`. Null gives nil.
fn format(_: &Lua, (value, options): (mlua::Value, mlua::Variadic<mlua::Value>)) -> mlua::Result<Option<String>> {
    let (mut places, mut style, mut zone) = (None, None, None::<String>);
    for option in options {
        match option {
            mlua::Value::Nil => {}
            mlua::Value::Integer(count) if (0..=255).contains(&count) && places.is_none() => places = Some(count as u8),
            mlua::Value::String(text) if style.is_none() => style = Some(text.to_str()?.to_string()),
            mlua::Value::String(text) if zone.is_none() => zone = Some(text.to_str()?.to_string()),
            _ => {
                return Err(Error::runtime(
                    "format: expected a value, then a number of decimal places, a style or both",
                ))
            }
        }
    }
    match operand(value)?.infer() {
        Value::Null => Ok(None),
        value => scalar::format(&value, places, style.as_deref(), zone.as_deref())
            .map(Some)
            .map_err(failed),
    }
}

/// `round(value, [places], [mode])` in Lua, where the places are a number and the mode
/// is text, in either order; see `scalar::round()`. Null gives nil.
fn round(lua: &Lua, (value, options): (mlua::Value, mlua::Variadic<mlua::Value>)) -> mlua::Result<mlua::Value> {
    if matches!(&value, mlua::Value::UserData(data) if data.is::<super::stream::Aggregate>()) {
        return Err(Error::runtime(
            "round: an aggregate is worked out per group, so round it in a step after the select, \
             as { \"path\", bytes = sum(\"bytes\") } { \"path\", bytes = |round(bytes / 1048576, 2)| }",
        ));
    }
    let (mut places, mut mode) = (None, None::<String>);
    for option in options {
        match option {
            mlua::Value::Integer(count) if places.is_none() => places = Some(count),
            mlua::Value::String(text) if mode.is_none() => mode = Some(text.to_str()?.to_string()),
            _ => {
                return Err(Error::runtime(
                    "round: expected a number, then a number of decimal places, a rounding mode or both",
                ))
            }
        }
    }
    let rounded = scalar::round(&operand(value)?.infer(), places.unwrap_or(0), mode.as_deref()).map_err(failed)?;
    to_lua(lua, rounded)
}

/// `bucket(of, size)` in Lua. A column name, a position or a function for `of` gives a
/// function of the row, and anything else is the value itself; see
/// `temporal::bucket()`.
const BUCKET: &str = "local bucket = ...
return function(of, size)
    local kind = type(of)
    if kind == 'function' then
        return function(r) return bucket(of(r), size) end
    elseif kind == 'string' or kind == 'number' then
        return function(r) return bucket(r[of], size) end
    end
    return bucket(of, size)
end";

/// Sets the global of every kind in `env`, with `enum`, `cast`, `format`, `round`, `bucket` and
/// the lengths of time `seconds`, `minutes`, `hours` and `days`.
pub fn define(lua: &Lua, env: &mlua::Table) -> mlua::Result<()> {
    let is_type = lua.create_function(|_, value: mlua::Value| Ok(is_type(&value)))?;
    env.set("cast", lua.load(CAST).set_name("cast").call::<mlua::Function>(is_type)?)?;
    env.set("format", lua.create_function(format)?)?;
    env.set("round", lua.create_function(round)?)?;
    env.set("enum", lua.create_function(enumeration)?)?;
    let bucket = lua.create_function(|lua, (value, size): (mlua::Value, mlua::Value)| {
        to_lua(
            lua,
            temporal::bucket(&operand(value)?.infer(), &operand(size)?).map_err(failed)?,
        )
    })?;
    env.set(
        "bucket",
        lua.load(BUCKET).set_name("bucket").call::<mlua::Function>(bucket)?,
    )?;
    let units = units(lua)?;
    for (name, _) in temporal::UNITS {
        env.set(name, units.get::<mlua::Function>(name)?)?;
    }
    // SAFETY: the closure sets the metatable on the stack as that of the decimal above
    // it and pops the decimal, neither of which can raise an error.
    unsafe {
        lua.exec_raw::<()>((numbers(lua)?, Passed::Decimal(0, 0)), |state| {
            mlua::ffi::lua_insert(state, -2);
            mlua::ffi::lua_setmetatable(state, -2);
            mlua::ffi::lua_pop(state, 1);
        })?;
    }
    Kind::ALL
        .iter()
        .try_for_each(|kind| env.set(kind.name(), lua.create_userdata(Type(*kind))?))
}

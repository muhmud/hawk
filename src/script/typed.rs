//! Scalars in Lua: `Typed` is a scalar value, and `Type` is the global that names a kind,
//! e.g. `decimal`, which converts a value when called.

use mlua::{Error, Lua, MetaMethod, UserData, UserDataFields, UserDataMethods, UserDataRef};

use super::row::{from_lua, to_lua};
use crate::scalar::{self, Kind, Op, Scalar};
use crate::value::Value;

/// A scalar as a Lua value. It takes `+`, `-`, `*` and `/` as `scalar::arithmetic()`
/// allows, the comparisons of `scalar::compare()`, `..` and `tostring()`.
///
/// NOTE: Lua only asks a userdata whether it equals another userdata, so `==` between a
/// scalar and a plain number is always false.
pub struct Typed(pub Scalar);

/// Any Lua value as an operand of a scalar.
fn operand(value: mlua::Value) -> mlua::Result<Value<'static>> {
    from_lua(value, 0).map_err(|error| Error::runtime(error.to_string()))
}

fn failed(error: anyhow::Error) -> Error {
    Error::runtime(error.to_string())
}

impl UserData for Typed {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("kind", |_, this| Ok(this.0.kind().name()));
        fields.add_field_method_get("amount", |lua, this| match &this.0 {
            Scalar::Money(amount, ..) => to_lua(lua, Value::Scalar(Scalar::Decimal(amount.clone()))),
            _ => Ok(mlua::Value::Nil),
        });
        fields.add_field_method_get("currency", |_, this| match &this.0 {
            Scalar::Money(_, currency, _) => Ok(Some(currency.to_string())),
            _ => Ok(None),
        });
        fields.add_field_method_get("places", |_, this| match &this.0 {
            Scalar::Money(_, _, places) => Ok(*places),
            _ => Ok(None),
        });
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
            methods.add_meta_function(meta, move |lua, (a, b): (mlua::Value, mlua::Value)| {
                let result = scalar::arithmetic(op, &operand(a)?, &operand(b)?).map_err(failed)?;
                to_lua(lua, result)
            });
        }
        methods.add_meta_method(MetaMethod::Unm, |lua, this, ()| {
            let value = Value::Scalar(this.0.clone());
            to_lua(
                lua,
                scalar::arithmetic(Op::Mul, &value, &Value::Int(-1)).map_err(failed)?,
            )
        });
        methods.add_meta_function(MetaMethod::Eq, |_, (a, b): (mlua::Value, mlua::Value)| {
            let order = scalar::compare(&operand(a)?, &operand(b)?);
            Ok(matches!(order, Ok(Some(std::cmp::Ordering::Equal))))
        });
        for (meta, holds) in [
            (
                MetaMethod::Lt,
                std::cmp::Ordering::is_lt as fn(std::cmp::Ordering) -> bool,
            ),
            (MetaMethod::Le, std::cmp::Ordering::is_le),
        ] {
            methods.add_meta_function(meta, move |_, (a, b): (mlua::Value, mlua::Value)| {
                let (a, b) = (operand(a)?, operand(b)?);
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
            });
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

/// The global for a kind. `decimal(value)` converts a value as `scalar::convert()` does,
/// and `money(amount, currency [, places])` makes money from an amount.
pub struct Type(pub Kind);

impl UserData for Type {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.name()));
        methods.add_meta_method(
            MetaMethod::Call,
            |lua, this, (value, currency, places): (mlua::Value, Option<String>, Option<u8>)| {
                let value = match (&value, this.0) {
                    (mlua::Value::String(text), Kind::Bytes) => Value::Scalar(Scalar::Bytes(text.as_bytes().to_vec())),
                    _ => operand(value)?,
                };
                let converted = match (this.0, currency) {
                    (Kind::Money, Some(currency)) => scalar::money(&value, &currency, places),
                    (kind, Some(_)) => return Err(Error::runtime(format!("{}: takes one value", kind.name()))),
                    (kind, None) => scalar::convert(kind, &value),
                };
                to_lua(lua, converted.map_err(failed)?)
            },
        );
    }
}

/// The kind that `value` names, if it is the global of one.
pub fn kind_of(value: &mlua::Value) -> Option<Kind> {
    let mlua::Value::UserData(data) = value else {
        return None;
    };
    data.borrow::<Type>().ok().map(|kind: UserDataRef<Type>| kind.0)
}

/// `cast(column, type, ...)` in Lua: a function of the row that gives the column
/// converted by the type, which is passed anything after it, e.g. the currency of
/// `cast("net", money, "EUR", 2)`.
const CAST: &str = "local kind_of = ...
return function(column, type, ...)
    if kind_of(type) == nil then
        error('cast: expected a column and a type, e.g. cast(\"amount\", decimal)', 2)
    end
    local rest = table.pack(...)
    return function(r) return type(r[column], table.unpack(rest, 1, rest.n)) end
end";

/// `format(value, [places], [style])`; see `scalar::format()`. Null gives nil.
fn format(_: &Lua, (value, first, second): (mlua::Value, mlua::Value, mlua::Value)) -> mlua::Result<Option<String>> {
    let (mut places, mut style) = (None, None);
    for option in [first, second] {
        match option {
            mlua::Value::Nil => {}
            mlua::Value::Integer(count) if (0..=255).contains(&count) && places.is_none() => places = Some(count as u8),
            mlua::Value::String(text) if style.is_none() => style = Some(text.to_str()?.to_string()),
            _ => {
                return Err(Error::runtime(
                    "format: expected a value, then a number of decimal places, a style or both",
                ))
            }
        }
    }
    match operand(value)?.infer() {
        Value::Null => Ok(None),
        value => scalar::format(&value, places, style.as_deref())
            .map(Some)
            .map_err(failed),
    }
}

/// Sets the global of every kind in `env`, with `cast` and `format`.
pub fn define(lua: &Lua, env: &mlua::Table) -> mlua::Result<()> {
    let kind_of = lua.create_function(|_, value: mlua::Value| Ok(kind_of(&value).map(Kind::name)))?;
    env.set("cast", lua.load(CAST).set_name("cast").call::<mlua::Function>(kind_of)?)?;
    env.set("format", lua.create_function(format)?)?;
    Kind::ALL
        .iter()
        .try_for_each(|kind| env.set(kind.name(), lua.create_userdata(Type(*kind))?))
}

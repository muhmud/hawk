use std::borrow::Cow;
use std::str::FromStr;

use bigdecimal::BigDecimal;

use crate::scalar::Scalar;

/// A single field value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Cow<'a, str>),
    /// Text from a source that has no types of its own, such as CSV. Sinks write it back
    /// unchanged, and `infer()` gives the value a program sees, e.g. `007` reads as `7`.
    Text(Cow<'a, str>),
    Array(Cow<'a, [Value<'static>]>),
    /// The fields of an object, in the order the source gave them.
    Object(Cow<'a, [(String, Value<'static>)]>),
    Scalar(Scalar),
}

impl<'a> Value<'a> {
    /// Resolves `Text` to a number or `Str`. Other values are returned unchanged. A
    /// number is an `Int` if it is whole, a `Float` if it has an exponent, as `1e3` does,
    /// and otherwise a `Decimal`, which keeps `2.50` as it is written. Digits padded
    /// with zeros, such as `007`, are a `Str`, as they are an identifier more often
    /// than a quantity.
    pub fn infer(self) -> Value<'a> {
        let Value::Text(text) = self else {
            return self;
        };
        if zero_padded(&text) {
            return Value::Str(text);
        }
        if let Ok(int) = text.parse::<i64>() {
            return Value::Int(int);
        }
        if looks_numeric(&text) {
            if let Some(number) = number(&text) {
                return number;
            }
            if let Ok(float) = text.parse::<f64>() {
                return Value::Float(float);
            }
        }
        Value::Str(text)
    }

    /// The value as a sink of plain text writes it. `Null` is the empty string, and an
    /// array or object is its JSON text.
    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Value::Null => Cow::Borrowed(""),
            Value::Bool(value) => Cow::Owned(value.to_string()),
            Value::Int(value) => Cow::Owned(value.to_string()),
            Value::Float(value) => Cow::Owned(value.to_string()),
            Value::Str(value) | Value::Text(value) => Cow::Borrowed(value),
            Value::Array(_) | Value::Object(_) => Cow::Owned(crate::json::text(self)),
            Value::Scalar(scalar) => Cow::Owned(scalar.to_string()),
        }
    }

    /// A copy that borrows nothing.
    pub fn owned(&self) -> Value<'static> {
        match self {
            Value::Null => Value::Null,
            Value::Bool(value) => Value::Bool(*value),
            Value::Int(value) => Value::Int(*value),
            Value::Float(value) => Value::Float(*value),
            Value::Str(value) => Value::Str(Cow::Owned(value.to_string())),
            Value::Text(value) => Value::Text(Cow::Owned(value.to_string())),
            Value::Array(items) => Value::Array(Cow::Owned(items.to_vec())),
            Value::Object(fields) => Value::Object(Cow::Owned(fields.to_vec())),
            Value::Scalar(scalar) => Value::Scalar(scalar.clone()),
        }
    }

    /// A copy that borrows any string from `self`.
    pub fn borrowed(&self) -> Value<'_> {
        match self {
            Value::Null => Value::Null,
            Value::Bool(value) => Value::Bool(*value),
            Value::Int(value) => Value::Int(*value),
            Value::Float(value) => Value::Float(*value),
            Value::Str(value) => Value::Str(Cow::Borrowed(value)),
            Value::Text(value) => Value::Text(Cow::Borrowed(value)),
            Value::Array(items) => Value::Array(Cow::Borrowed(items)),
            Value::Object(fields) => Value::Object(Cow::Borrowed(fields)),
            Value::Scalar(scalar) => Value::Scalar(scalar.clone()),
        }
    }

    /// The field called `name`, if this is an object that has one.
    pub fn field(self, name: &str) -> Option<Value<'a>> {
        match self {
            Value::Object(Cow::Borrowed(fields)) => fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.borrowed()),
            Value::Object(Cow::Owned(fields)) => {
                fields.into_iter().find(|(key, _)| key == name).map(|(_, value)| value)
            }
            _ => None,
        }
    }

    /// The item of an array at `index`, which is 0-based, or negative to count from the
    /// end, e.g. `-1` is the last item.
    pub fn item(self, index: i64) -> Option<Value<'a>> {
        let Value::Array(items) = self else {
            return None;
        };
        let index = match index {
            index if index < 0 => items.len().checked_sub(index.unsigned_abs() as usize)?,
            index => index as usize,
        };
        match items {
            Cow::Borrowed(items) => items.get(index).map(Value::borrowed),
            Cow::Owned(items) => items.into_iter().nth(index),
        }
    }

    /// What kind of value this is, for error messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Int(_) | Value::Float(_) => "number",
            Value::Str(_) | Value::Text(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::Scalar(scalar) => scalar.kind().name(),
        }
    }
}

/// The number that `text` writes without an exponent: an `Int` if it fits, a larger
/// whole number as an `Int128`, and anything else as a `Decimal`. `None` if `text` has
/// an exponent or is not a number.
pub fn number(text: &str) -> Option<Value<'static>> {
    if let Ok(int) = text.parse::<i64>() {
        return Some(Value::Int(int));
    }
    if text.bytes().any(|byte| matches!(byte, b'e' | b'E')) {
        return None;
    }
    if let Ok(int) = text.parse::<i128>() {
        return Some(Value::Scalar(Scalar::Int128(int)));
    }
    BigDecimal::from_str(text)
        .ok()
        .map(|decimal| Value::Scalar(Scalar::Decimal(decimal)))
}

/// Whether `text` starts with a zero that is followed by another digit, after any
/// sign: `007` and `-01.5` do, and `0`, `0.5` and `10` do not.
fn zero_padded(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text).as_bytes();
    digits.len() > 1 && digits[0] == b'0' && digits[1].is_ascii_digit()
}

/// NOTE: `f64::from_str()` also accepts `inf`, `nan` and `infinity`, which must stay
/// strings, so only digits, signs, a decimal point and an exponent are allowed.
fn looks_numeric(text: &str) -> bool {
    text.bytes().any(|byte| byte.is_ascii_digit())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn infer(text: &str) -> Value<'_> {
        Value::Text(Cow::Borrowed(text)).infer()
    }

    #[test]
    fn infers_integers() {
        assert_eq!(infer("42"), Value::Int(42));
        assert_eq!(infer("-7"), Value::Int(-7));
        assert_eq!(infer("0"), Value::Int(0));
        assert_eq!(infer("0.5").text(), "0.5");
        assert_eq!(infer("0.5").kind(), "decimal");
        for padded in ["007", "-01", "00.5", "00"] {
            assert_eq!(infer(padded), Value::Str(Cow::Borrowed(padded)));
        }
    }

    #[test]
    fn infers_floats() {
        assert_eq!(infer("1e3"), Value::Float(1000.0));
        assert_eq!(infer("2.5E-3"), Value::Float(0.0025));
    }

    #[test]
    fn infers_decimals_as_written() {
        for text in ["1.5", "2.50", "-0.10", "123456789012345678901234567890.5"] {
            assert_eq!(infer(text).kind(), "decimal", "{text}");
            assert_eq!(infer(text).text(), text);
        }
        assert_eq!(infer("-.5").kind(), "decimal");
        assert_eq!(infer("99999999999999999999").kind(), "int128");
    }

    #[test]
    fn keeps_other_text_as_strings() {
        for text in ["ann", "inf", "nan", "infinity", "1-2", "e", "-", " 5", "0x10"] {
            assert_eq!(infer(text), Value::Str(Cow::Borrowed(text)), "{text}");
        }
    }

    #[test]
    fn writes_text_unchanged() {
        assert_eq!(Value::Text(Cow::Borrowed("007")).text(), "007");
        assert_eq!(Value::Null.text(), "");
        assert_eq!(Value::Float(2.5).text(), "2.5");
    }
}

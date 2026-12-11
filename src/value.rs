use std::borrow::Cow;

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
}

impl<'a> Value<'a> {
    /// Resolves `Text` to `Int`, `Float` or `Str`. Other values are returned unchanged.
    pub fn infer(self) -> Value<'a> {
        let Value::Text(text) = self else {
            return self;
        };
        if let Ok(int) = text.parse::<i64>() {
            return Value::Int(int);
        }
        if looks_numeric(&text) {
            if let Ok(float) = text.parse::<f64>() {
                return Value::Float(float);
            }
        }
        Value::Str(text)
    }

    /// The value as a sink writes it. `Null` is the empty string.
    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Value::Null => Cow::Borrowed(""),
            Value::Bool(value) => Cow::Owned(value.to_string()),
            Value::Int(value) => Cow::Owned(value.to_string()),
            Value::Float(value) => Cow::Owned(value.to_string()),
            Value::Str(value) | Value::Text(value) => Cow::Borrowed(value),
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
        }
    }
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
        assert_eq!(infer("007"), Value::Int(7));
    }

    #[test]
    fn infers_floats() {
        assert_eq!(infer("1.5"), Value::Float(1.5));
        assert_eq!(infer("1e3"), Value::Float(1000.0));
        assert_eq!(infer("-.5"), Value::Float(-0.5));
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

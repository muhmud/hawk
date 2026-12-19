//! The values of SQL: casts between types, and the text and binary forms that
//! PostgreSQL's protocol sends them in.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write as _;

use anyhow::Result;
use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Span, Timestamp};

use super::{fail, Type, BAD_TEXT, BY_ZERO, MISMATCH, OUT_OF_RANGE};
use crate::decimal::Decimal;
use crate::scalar::{self, Kind, Op, Scalar};
use crate::value::Value;

/// Midnight of the first day of 2000, which the binary forms count dates and times from.
const EPOCH: Date = Date::constant(2000, 1, 1);

const DAY: i64 = 86_400;

/// A length of time as SQL writes one. A month has no length in days until it is added to
/// a date, so it is kept apart.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Interval {
    pub months: i64,
    pub length: SignedDuration,
}

fn bad_text(kind: Type, text: &str) -> anyhow::Error {
    fail(
        BAD_TEXT,
        format!("invalid input syntax for type {}: \"{text}\"", kind.name()),
    )
}

/// Reads text such as `3 months`, `1 day 02:30:00`, `-90 minutes` or `P1M`.
pub fn interval(text: &str) -> Result<Interval> {
    let bad = || bad_text(Type::Interval, text);
    let trimmed = text.trim();
    let mut months = 0f64;
    let mut seconds = 0f64;
    if trimmed.starts_with(['P', 'p']) {
        let span: Span = trimmed.parse().map_err(|_| bad())?;
        let months = i64::from(span.get_years()) * 12 + i64::from(span.get_months());
        let days = i64::from(span.get_weeks()) * 7 + i64::from(span.get_days());
        let rest = span.years(0).months(0).weeks(0).days(0);
        let rest = SignedDuration::try_from(rest).map_err(|_| bad())?;
        return Ok(Interval {
            months,
            length: rest + SignedDuration::from_secs(days * DAY),
        });
    }
    let mut words = trimmed.split_whitespace().peekable();
    if words.peek().is_none() {
        return Err(bad());
    }
    while let Some(word) = words.next() {
        if word.contains(':') {
            let (negative, clock) = match word.strip_prefix('-') {
                Some(clock) => (true, clock),
                None => (false, word),
            };
            let mut parts = clock.split(':').map(|part| part.parse::<f64>());
            let mut next = || parts.next().unwrap_or(Ok(0.0)).map_err(|_| bad());
            let clock = next()? * 3600.0 + next()? * 60.0 + next()?;
            seconds += if negative { -clock } else { clock };
            continue;
        }
        let split = word
            .find(|letter: char| letter.is_ascii_alphabetic())
            .unwrap_or(word.len());
        let (number, joined) = word.split_at(split);
        let number: f64 = number.parse().map_err(|_| bad())?;
        let unit = match joined {
            "" => words.next().unwrap_or("second"),
            unit => unit,
        };
        let unit = unit.to_ascii_lowercase();
        let unit = unit.strip_suffix('s').filter(|unit| unit.len() > 1).unwrap_or(&unit);
        match unit {
            "millennium" => months += number * 12_000.0,
            "century" => months += number * 1200.0,
            "decade" => months += number * 120.0,
            "year" | "yr" | "y" => months += number * 12.0,
            "month" | "mon" => months += number,
            "week" | "w" => seconds += number * 7.0 * DAY as f64,
            "day" | "d" => seconds += number * DAY as f64,
            "hour" | "hr" | "h" => seconds += number * 3600.0,
            "minute" | "min" | "m" => seconds += number * 60.0,
            "second" | "sec" | "s" => seconds += number,
            "millisecond" | "msec" => seconds += number / 1e3,
            "microsecond" | "usec" => seconds += number / 1e6,
            _ => return Err(bad()),
        }
    }
    let whole = months.trunc();
    seconds += (months - whole) * 30.0 * DAY as f64;
    Ok(Interval {
        months: whole as i64,
        length: SignedDuration::try_from_secs_f64(seconds).map_err(|_| bad())?,
    })
}

/// `value`, a date or a time of any kind, moved by `by`. A date becomes a timestamp.
pub fn moved(value: &Value<'_>, by: &Interval, back: bool) -> Result<Value<'static>> {
    let out = || fail("22008", "date or time out of range");
    let months = if back { -by.months } else { by.months };
    let length = if back { -by.length } else { by.length };
    let span = Span::new().try_months(months).map_err(|_| out())?;
    let at = |datetime: DateTime| -> Result<DateTime> {
        let moved = datetime.checked_add(span).map_err(|_| out())?;
        moved.checked_add(length).map_err(|_| out())
    };
    let scalar = match value {
        Value::Null => return Ok(Value::Null),
        Value::Scalar(Scalar::Date(date)) => Scalar::DateTime(at(date.to_datetime(Time::midnight()))?),
        Value::Scalar(Scalar::DateTime(datetime)) => Scalar::DateTime(at(*datetime)?),
        Value::Scalar(Scalar::Timestamp(timestamp)) => Scalar::Timestamp(instant(at(clock(*timestamp))?)?),
        Value::Scalar(Scalar::Time(time)) => Scalar::Time(time.wrapping_add(length)),
        Value::Scalar(Scalar::Duration(duration)) if months == 0 => {
            Scalar::Duration(duration.checked_add(length).ok_or_else(out)?)
        }
        other => return Err(fail(MISMATCH, format!("cannot add an interval to {}", other.text()))),
    };
    Ok(Value::Scalar(scalar))
}

/// What a clock in UTC reads at `timestamp`.
pub fn clock(timestamp: Timestamp) -> DateTime {
    jiff::tz::Offset::UTC.to_datetime(timestamp)
}

pub fn instant(datetime: DateTime) -> Result<Timestamp> {
    jiff::tz::Offset::UTC
        .to_timestamp(datetime)
        .map_err(|_| fail("22008", "timestamp out of range"))
}

pub fn duration(length: SignedDuration) -> Value<'static> {
    Value::Scalar(Scalar::Duration(length))
}

pub fn text(text: impl Into<String>) -> Value<'static> {
    Value::Str(Cow::Owned(text.into()))
}

pub fn decimal(value: &Value<'_>) -> Result<Decimal> {
    match scalar::convert(Kind::Decimal, value) {
        Ok(Value::Scalar(Scalar::Decimal(decimal))) => Ok(decimal),
        _ => Err(bad_text(Type::Numeric, &value.text())),
    }
}

/// `value`, a number, as a float.
pub fn float(value: &Value<'_>) -> Option<f64> {
    match value {
        Value::Int(int) => Some(*int as f64),
        Value::Float(float) => Some(*float),
        value => scalar::float(value),
    }
}

/// `value`, a number, as an integer, rounded to the nearest.
fn whole(value: &Value<'_>) -> Result<i64> {
    let out = || fail(OUT_OF_RANGE, "bigint out of range");
    match value {
        Value::Int(int) => Ok(*int),
        Value::Float(float) => {
            let rounded = float.round_ties_even();
            match (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&rounded) {
                true => Ok(rounded as i64),
                false => Err(out()),
            }
        }
        value => {
            let rounded = scalar::rounded(&decimal(value)?.big(), 0);
            rounded.to_string().parse().map_err(|_| out())
        }
    }
}

/// `value` as a value of `kind`, as `cast(value as kind)` gives it.
pub fn cast(value: &Value<'_>, kind: Type) -> Result<Value<'static>> {
    let refused = || {
        fail(
            "42846",
            format!("cannot cast {} \"{}\" to {}", value.kind(), shown(value), kind.name()),
        )
    };
    let scalar_of = |to: Kind| -> Result<Value<'static>> {
        scalar::convert(to, value).map_err(|_| match value {
            Value::Str(text) => bad_text(kind, text),
            _ => refused(),
        })
    };
    Ok(match (kind, value) {
        (_, Value::Null) => Value::Null,
        (_, Value::Text(text)) => cast(&Value::Str(Cow::Borrowed(text)), kind)?,
        (Type::Unknown, value) => value.owned(),
        (Type::Text | Type::Label, Value::Str(text)) => Value::Str(Cow::Owned(text.to_string())),
        (Type::Text | Type::Label, Value::Bool(bool)) => text(if *bool { "true" } else { "false" }),
        (Type::Text | Type::Label, value) => text(shown(value)),
        (Type::List(of), Value::Str(written)) => list(written, *of)?,
        (Type::List(of), Value::Array(items)) => {
            Value::Array(items.iter().map(|item| cast(item, *of)).collect::<Result<_>>()?)
        }
        (Type::List(_), _) => return Err(refused()),
        (Type::Bool, Value::Bool(bool)) => Value::Bool(*bool),
        (Type::Bool, Value::Int(int)) => Value::Bool(*int != 0),
        (Type::Bool, Value::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "y" | "yes" | "on" | "1" => Value::Bool(true),
            "f" | "false" | "n" | "no" | "off" | "0" => Value::Bool(false),
            _ => return Err(bad_text(kind, text)),
        },
        (Type::Bool, _) => return Err(refused()),
        (Type::Int, Value::Bool(bool)) => Value::Int(i64::from(*bool)),
        (Type::Int, Value::Str(text)) => Value::Int(text.trim().parse().map_err(
            |error: std::num::ParseIntError| match error.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => fail(
                    OUT_OF_RANGE,
                    format!("value \"{text}\" is out of range for type bigint"),
                ),
                _ => bad_text(kind, text),
            },
        )?),
        (Type::Int, Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_))) => {
            Value::Int(whole(value)?)
        }
        (Type::Int, _) => return Err(refused()),
        (Type::Float, Value::Str(text)) => Value::Float(match text.trim().to_ascii_lowercase().as_str() {
            "infinity" | "inf" => f64::INFINITY,
            "-infinity" | "-inf" => f64::NEG_INFINITY,
            "nan" => f64::NAN,
            number => number.parse().map_err(|_| bad_text(kind, text))?,
        }),
        (Type::Float, value) => Value::Float(float(value).ok_or_else(refused)?),
        // A float that is not finite has no decimal form.
        (Type::Numeric, Value::Float(float)) if !float.is_finite() => Value::Float(*float),
        (Type::Numeric, Value::Int(int)) => Value::Int(*int),
        (Type::Numeric, Value::Str(text)) if text.trim().eq_ignore_ascii_case("nan") => Value::Float(f64::NAN),
        (Type::Numeric, Value::Str(text)) => {
            Value::Scalar(Scalar::Decimal(text.trim().parse().map_err(|_| bad_text(kind, text))?))
        }
        (Type::Numeric, _) => scalar_of(Kind::Decimal)?,
        (Type::Date, Value::Str(text)) => {
            let day = text.trim().get(..10).unwrap_or(text);
            Value::Scalar(Scalar::Date(day.parse().map_err(|_| bad_text(kind, text))?))
        }
        (Type::Date, _) => scalar_of(Kind::Date)?,
        (Type::Time, _) => scalar_of(Kind::Time)?,
        (Type::Timestamp, Value::Str(text)) => {
            let read = text.trim().parse::<DateTime>().map_err(|_| bad_text(kind, text))?;
            Value::Scalar(Scalar::DateTime(read))
        }
        (Type::Timestamp, _) => scalar_of(Kind::DateTime)?,
        (Type::Instant, _) => scalar_of(Kind::Timestamp)?,
        (Type::Interval, Value::Str(text)) => {
            let read = interval(text)?;
            if read.months != 0 {
                return Err(super::unsupported(
                    "an interval of months or years that is not added to a date",
                ));
            }
            duration(read.length)
        }
        (Type::Interval, _) => scalar_of(Kind::Duration)?,
        (Type::Uuid, _) => scalar_of(Kind::Uuid)?,
        (Type::Bytes, Value::Str(text)) => Value::Scalar(Scalar::Bytes(match text.strip_prefix("\\x") {
            Some(digits) => hex(digits).ok_or_else(|| bad_text(kind, text))?,
            None => text.as_bytes().to_vec(),
        })),
        (Type::Bytes, _) => scalar_of(Kind::Bytes)?,
        (Type::Json, Value::Str(text)) => {
            let read: serde_json::Value = serde_json::from_str(text).map_err(|_| bad_text(kind, text))?;
            of_json(&read)
        }
        (Type::Json, value) => value.owned(),
    })
}

/// Reads a list as PostgreSQL writes one, e.g. `{1,2,null}` or `{"a, b",c}`.
fn list(written: &str, of: Type) -> Result<Value<'static>> {
    let bad = || bad_text(of.list(), written);
    let inner = written
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .ok_or_else(bad)?;
    let mut items = Vec::new();
    let mut letters = inner.chars().peekable();
    while letters.peek().is_some() {
        let mut item = String::new();
        let mut quoted = false;
        let mut within = false;
        loop {
            match letters.next() {
                Some('"') => {
                    quoted = true;
                    within = !within;
                }
                Some('\\') => item.push(letters.next().ok_or_else(bad)?),
                Some(',') if !within => break,
                Some('{') if !within => return Err(super::unsupported("a list of lists")),
                Some(letter) => item.push(letter),
                None if within => return Err(bad()),
                None => break,
            }
        }
        items.push(match quoted {
            false if item.trim().eq_ignore_ascii_case("null") => Value::Null,
            false => cast(&text(item.trim()), of)?,
            true => cast(&text(item), of)?,
        });
    }
    Ok(Value::Array(items.into()))
}

/// The text of a list, as `list()` reads it.
fn listed(items: &[Value<'_>]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| match item {
            Value::Null => "NULL".to_string(),
            item => {
                let text = shown(item);
                let plain = !text.is_empty()
                    && !text.eq_ignore_ascii_case("null")
                    && !text.contains(|letter: char| letter.is_whitespace() || "{},\"\\".contains(letter));
                match plain {
                    true => text,
                    false => format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")),
                }
            }
        })
        .collect();
    format!("{{{}}}", items.join(","))
}

fn hex(digits: &str) -> Option<Vec<u8>> {
    if !digits.len().is_multiple_of(2) || !digits.is_ascii() {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).ok())
        .collect()
}

fn of_json(json: &serde_json::Value) -> Value<'static> {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(bool) => Value::Bool(*bool),
        serde_json::Value::Number(number) => {
            let written = number.to_string();
            crate::value::number(&written)
                .or_else(|| written.parse().ok().map(Value::Float))
                .unwrap_or(Value::Null)
        }
        serde_json::Value::String(string) => text(string.as_str()),
        serde_json::Value::Array(items) => Value::Array(items.iter().map(of_json).collect()),
        serde_json::Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), of_json(value)))
                .collect(),
        ),
    }
}

/// The order of two values that are not null, or `None` for a float that is not a number,
/// which is unlike every number.
pub fn order(a: &Value<'_>, b: &Value<'_>) -> Result<Option<Ordering>> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => return Ok(Some(a.cmp(b))),
        (Value::Scalar(Scalar::Enum(..)), _) | (_, Value::Scalar(Scalar::Enum(..))) => {
            return Ok(Some(a.text().cmp(&b.text())));
        }
        (Value::Float(a), Value::Float(b)) => return Ok(a.partial_cmp(b)),
        (Value::Float(float), _) | (_, Value::Float(float)) if float.is_nan() => return Ok(None),
        (Value::Float(float), other) | (other, Value::Float(float)) if *float == 0.0 => {
            let zero = crate::group::compare("compare", &Value::Int(0), other)?;
            return Ok(Some(if matches!(a, Value::Float(_)) {
                zero
            } else {
                zero.reverse()
            }));
        }
        _ => {}
    }
    crate::group::compare("compare", a, b)
        .map(Some)
        .map_err(|_| match (a, b) {
            (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => {
                super::unsupported("comparing lists and objects")
            }
            _ => fail(MISMATCH, format!("cannot compare {} with {}", a.kind(), b.kind())),
        })
}

/// `a op b` of two numbers, or of a temporal and a duration.
pub fn arithmetic(op: Op, a: &Value<'_>, b: &Value<'_>) -> Result<Value<'static>> {
    let out = || fail(OUT_OF_RANGE, "bigint out of range");
    let zero = || fail(BY_ZERO, "division by zero");
    Ok(match (a, b) {
        (Value::Null, _) | (_, Value::Null) => Value::Null,
        (Value::Int(a), Value::Int(b)) => Value::Int(match op {
            Op::Add => a.checked_add(*b).ok_or_else(out)?,
            Op::Sub => a.checked_sub(*b).ok_or_else(out)?,
            Op::Mul => a.checked_mul(*b).ok_or_else(out)?,
            Op::Div if *b == 0 => return Err(zero()),
            Op::Div => a.checked_div(*b).ok_or_else(out)?,
        }),
        (Value::Scalar(Scalar::Date(date)), Value::Int(days)) if matches!(op, Op::Add | Op::Sub) => {
            let days = if op == Op::Sub { -*days } else { *days };
            let moved = Span::new()
                .try_days(days)
                .ok()
                .and_then(|span| date.checked_add(span).ok())
                .ok_or_else(|| fail("22008", "date out of range"))?;
            Value::Scalar(Scalar::Date(moved))
        }
        (Value::Int(_), Value::Scalar(Scalar::Date(_))) if op == Op::Add => arithmetic(op, b, a)?,
        (Value::Scalar(Scalar::Date(a)), Value::Scalar(Scalar::Date(b))) if op == Op::Sub => {
            Value::Int(a.duration_since(*b).as_secs() / DAY)
        }
        (Value::Scalar(Scalar::Date(_)), Value::Scalar(Scalar::Duration(length))) => {
            let by = Interval {
                months: 0,
                length: *length,
            };
            moved(a, &by, op == Op::Sub)?
        }
        (Value::Scalar(Scalar::Duration(_)), Value::Scalar(other))
            if op == Op::Add && other.kind() != Kind::Duration =>
        {
            arithmetic(op, b, a)?
        }
        (a, b) => match (number(a), number(b)) {
            (true, true) if matches!(a, Value::Float(_)) || matches!(b, Value::Float(_)) => {
                let (a, b) = (float(a).unwrap_or(f64::NAN), float(b).unwrap_or(f64::NAN));
                Value::Float(match op {
                    Op::Add => a + b,
                    Op::Sub => a - b,
                    Op::Mul => a * b,
                    Op::Div if b == 0.0 => return Err(zero()),
                    Op::Div => a / b,
                })
            }
            (_, true) if op == Op::Div && float(b) == Some(0.0) => return Err(zero()),
            (true, true) => {
                let result = scalar::arithmetic(op, a, b).map_err(|error| fail(OUT_OF_RANGE, error.to_string()))?;
                match (op, result) {
                    (Op::Div, Value::Scalar(Scalar::Decimal(decimal))) if decimal.canonical().len() > 24 => {
                        shorter(decimal)
                    }
                    (_, result) => result,
                }
            }
            _ => scalar::arithmetic(op, a, b).map_err(|error| fail(MISMATCH, error.to_string()))?,
        },
    })
}

/// A quotient with the digits PostgreSQL keeps: 16 after the point, or more for a small
/// one.
fn shorter(decimal: Decimal) -> Value<'static> {
    let big = decimal.big();
    let magnitude = decimal.to_f64().map_or(0.0, |float| float.abs().log10().floor());
    let places = (16.0 - magnitude.min(0.0)).clamp(16.0, 100.0) as u8;
    Value::Scalar(Scalar::Decimal(scalar::rounded(&big, places).into()))
}

pub fn number(value: &Value<'_>) -> bool {
    matches!(
        value,
        Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_))
    )
}

/// The remainder of `a / b`, with the sign of `a`.
pub fn remainder(a: &Value<'_>, b: &Value<'_>) -> Result<Value<'static>> {
    let zero = || fail(BY_ZERO, "division by zero");
    Ok(match (a, b) {
        (Value::Null, _) | (_, Value::Null) => Value::Null,
        (Value::Int(_), Value::Int(0)) => return Err(zero()),
        (Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_rem(*b)),
        (a, b) => {
            let (a, b) = (decimal(a)?.big(), decimal(b)?.big());
            if b == bigdecimal::BigDecimal::default() {
                return Err(zero());
            }
            Value::Scalar(Scalar::Decimal((a % b).into()))
        }
    })
}

/// The text PostgreSQL shows `value` as.
pub fn shown(value: &Value<'_>) -> String {
    match value {
        Value::Bool(bool) => if *bool { "t" } else { "f" }.to_string(),
        Value::Float(float) if float.is_infinite() => if *float > 0.0 { "Infinity" } else { "-Infinity" }.to_string(),
        Value::Float(float) if float.is_nan() => "NaN".to_string(),
        Value::Float(float) if float.abs() >= 1e15 || (*float != 0.0 && float.abs() < 1e-4) => {
            let text = format!("{float:e}");
            match text.split_once('e') {
                Some((digits, exponent)) => {
                    let (sign, exponent) = match exponent.strip_prefix('-') {
                        Some(exponent) => ('-', exponent),
                        None => ('+', exponent),
                    };
                    format!("{digits}e{sign}{exponent:0>2}")
                }
                None => text,
            }
        }
        Value::Float(float) => float.to_string(),
        Value::Scalar(Scalar::Timestamp(timestamp)) => format!("{}+00", spaced(clock(*timestamp))),
        Value::Scalar(Scalar::DateTime(datetime)) => spaced(*datetime),
        Value::Scalar(Scalar::Time(time)) => micros(*time),
        Value::Scalar(Scalar::Duration(duration)) => {
            let seconds = duration.as_secs();
            let mut text = String::new();
            let days = seconds / DAY;
            if days != 0 {
                let _ = write!(text, "{days} day{}", if days == 1 { "" } else { "s" });
            }
            let rest = (seconds % DAY).unsigned_abs();
            let fraction = duration.subsec_micros().unsigned_abs();
            if days == 0 || rest != 0 || fraction != 0 {
                if !text.is_empty() {
                    text.push(' ');
                }
                if seconds % DAY < 0 || duration.subsec_micros() < 0 {
                    text.push('-');
                }
                let _ = write!(text, "{:02}:{:02}:{:02}", rest / 3600, rest / 60 % 60, rest % 60);
                fractional(&mut text, fraction);
            }
            text
        }
        Value::Scalar(Scalar::Bytes(bytes)) => {
            let mut text = String::with_capacity(2 + bytes.len() * 2);
            text.push_str("\\x");
            for byte in bytes {
                let _ = write!(text, "{byte:02x}");
            }
            text
        }
        value => value.text().into_owned(),
    }
}

/// Adds `micros` as the digits after a decimal point, without the zeros at their end.
fn fractional(text: &mut String, micros: u32) {
    if micros != 0 {
        let digits = format!("{micros:06}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
}

fn micros(time: Time) -> String {
    let mut text = format!("{:02}:{:02}:{:02}", time.hour(), time.minute(), time.second());
    fractional(&mut text, (time.subsec_nanosecond() / 1000) as u32);
    text
}

fn spaced(datetime: DateTime) -> String {
    format!("{} {}", datetime.date(), micros(datetime.time()))
}

/// Writes `value`, of a column of type `kind`, as a field of a `DataRow` message: its
/// length and its text, or with `binary` its binary form.
pub fn field(out: &mut Vec<u8>, value: &Value<'_>, kind: Type, binary: bool) -> Result<()> {
    if matches!(value, Value::Null) {
        out.extend_from_slice(&(-1i32).to_be_bytes());
        return Ok(());
    }
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    match (binary, value) {
        (false, Value::Int(int)) if kind != Type::Json => {
            let _ = std::io::Write::write_fmt(out, format_args!("{int}"));
        }
        (false, Value::Str(text) | Value::Text(text)) if kind != Type::Json => out.extend_from_slice(text.as_bytes()),
        (false, Value::Array(items)) if matches!(kind, Type::List(_)) => {
            out.extend_from_slice(listed(items).as_bytes());
        }
        (_, value) if kind == Type::Json => {
            if binary {
                out.push(1);
            }
            let json = match value {
                Value::Str(text) | Value::Text(text) => serde_json::to_string(&**text)?,
                Value::Bool(bool) => bool.to_string(),
                Value::Scalar(scalar) if !number(value) => serde_json::to_string(&scalar.canonical())?,
                value => value.text().into_owned(),
            };
            out.extend_from_slice(json.as_bytes());
        }
        (false, value) => out.extend_from_slice(shown(value).as_bytes()),
        (true, value) => binary_form(out, value, kind)?,
    }
    let length = (out.len() - start - 4) as i32;
    out[start..start + 4].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

fn since_epoch(datetime: DateTime) -> i64 {
    let since = datetime.duration_since(EPOCH.to_datetime(Time::midnight()));
    since.as_micros() as i64
}

fn binary_form(out: &mut Vec<u8>, value: &Value<'_>, kind: Type) -> Result<()> {
    let value = &cast(value, kind)?;
    match (kind, value) {
        (Type::Bool, Value::Bool(bool)) => out.push(u8::from(*bool)),
        (Type::Int, Value::Int(int)) => out.extend_from_slice(&int.to_be_bytes()),
        (Type::Float, Value::Float(float)) => out.extend_from_slice(&float.to_be_bytes()),
        (Type::Numeric, value) => numeric_form(out, value),
        (Type::Date, Value::Scalar(Scalar::Date(date))) => {
            let days = date.duration_since(EPOCH).as_secs() / DAY;
            out.extend_from_slice(&(days as i32).to_be_bytes());
        }
        (Type::Time, Value::Scalar(Scalar::Time(time))) => {
            let since = time.duration_since(Time::midnight()).as_micros() as i64;
            out.extend_from_slice(&since.to_be_bytes());
        }
        (Type::Timestamp, Value::Scalar(Scalar::DateTime(datetime))) => {
            out.extend_from_slice(&since_epoch(*datetime).to_be_bytes());
        }
        (Type::Instant, Value::Scalar(Scalar::Timestamp(timestamp))) => {
            out.extend_from_slice(&since_epoch(clock(*timestamp)).to_be_bytes());
        }
        (Type::Interval, Value::Scalar(Scalar::Duration(duration))) => {
            let days = duration.as_secs() / DAY;
            let rest = *duration - SignedDuration::from_secs(days * DAY);
            out.extend_from_slice(&(rest.as_micros() as i64).to_be_bytes());
            out.extend_from_slice(&(days as i32).to_be_bytes());
            out.extend_from_slice(&0i32.to_be_bytes());
        }
        (Type::Uuid, Value::Scalar(Scalar::Uuid(uuid))) => out.extend_from_slice(&uuid.to_be_bytes()),
        (Type::Bytes, Value::Scalar(Scalar::Bytes(bytes))) => out.extend_from_slice(bytes),
        (Type::List(of), Value::Array(items)) => {
            let nulls = items.iter().any(|item| matches!(item, Value::Null));
            let head = [i32::from(!items.is_empty()), i32::from(nulls), of.oid() as i32];
            head.iter().for_each(|word| out.extend_from_slice(&word.to_be_bytes()));
            if !items.is_empty() {
                out.extend_from_slice(&(items.len() as i32).to_be_bytes());
                out.extend_from_slice(&1i32.to_be_bytes());
            }
            for item in items.iter() {
                field(out, item, *of, true)?;
            }
        }
        (_, value) => out.extend_from_slice(shown(value).as_bytes()),
    }
    Ok(())
}

/// PostgreSQL's binary numeric: the number of groups of four digits, the power of 10,000
/// of the first, the sign, the digits after the point, and the groups.
fn numeric_form(out: &mut Vec<u8>, value: &Value<'_>) {
    let mut head = |groups: &[i16], weight: i16, sign: u16, places: i16| {
        out.extend_from_slice(&(groups.len() as i16).to_be_bytes());
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&places.to_be_bytes());
        groups
            .iter()
            .for_each(|group| out.extend_from_slice(&group.to_be_bytes()));
    };
    let written = match value {
        Value::Float(float) if float.is_nan() => return head(&[], 0, 0xC000, 0),
        Value::Float(float) if float.is_infinite() => {
            return head(&[], 0, if *float > 0.0 { 0xD000 } else { 0xF000 }, 0)
        }
        Value::Float(float) => format!("{float}"),
        Value::Scalar(Scalar::Decimal(decimal)) => decimal.to_string(),
        value => value.text().into_owned(),
    };
    let (sign, digits) = match written.strip_prefix('-') {
        Some(digits) => (0x4000, digits),
        None => (0, &*written),
    };
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let mut padded = "0".repeat((4 - integer.len() % 4) % 4);
    padded.push_str(integer);
    let mut weight = (padded.len() / 4) as i16 - 1;
    padded.push_str(fraction);
    padded.push_str(&"0".repeat((4 - fraction.len() % 4) % 4));
    let mut groups: Vec<i16> = padded
        .as_bytes()
        .chunks(4)
        .map(|group| group.iter().fold(0, |sum, digit| sum * 10 + i16::from(digit - b'0')))
        .collect();
    let leading = groups.iter().take_while(|group| **group == 0).count();
    groups.drain(..leading);
    weight -= leading as i16;
    while groups.last() == Some(&0) {
        groups.pop();
    }
    if groups.is_empty() {
        weight = 0;
    }
    head(&groups, weight, sign, fraction.len() as i16);
}

/// Reads a parameter of type `kind` that a client sent as text, or with `binary` in its
/// binary form.
pub fn parameter(bytes: &[u8], kind: Type, binary: bool) -> Result<Value<'static>> {
    let bad = || {
        fail(
            "22P03",
            format!("invalid binary form of a parameter of type {}", kind.name()),
        )
    };
    if !binary || matches!(kind, Type::Text | Type::Label | Type::Unknown) {
        let read = std::str::from_utf8(bytes).map_err(|_| fail("22021", "a parameter is not UTF-8"))?;
        return cast(&Value::Str(Cow::Borrowed(read)), kind);
    }
    let int = || -> Result<i64> {
        Ok(match bytes.len() {
            2 => i64::from(i16::from_be_bytes(bytes.try_into()?)),
            4 => i64::from(i32::from_be_bytes(bytes.try_into()?)),
            8 => i64::from_be_bytes(bytes.try_into()?),
            _ => return Err(bad()),
        })
    };
    let datetime = |since: i64| -> Result<DateTime> {
        EPOCH
            .to_datetime(Time::midnight())
            .checked_add(SignedDuration::from_micros(since))
            .map_err(|_| bad())
    };
    Ok(match kind {
        Type::Bool => Value::Bool(bytes.first().copied().ok_or_else(bad)? != 0),
        Type::Int => Value::Int(int()?),
        Type::Float => Value::Float(match bytes.len() {
            4 => f64::from(f32::from_be_bytes(bytes.try_into()?)),
            8 => f64::from_be_bytes(bytes.try_into()?),
            _ => return Err(bad()),
        }),
        Type::Numeric => numeric_read(bytes).ok_or_else(bad)?,
        Type::Date => {
            let days = Span::new().try_days(int()?).map_err(|_| bad())?;
            Value::Scalar(Scalar::Date(EPOCH.checked_add(days).map_err(|_| bad())?))
        }
        Type::Time => Value::Scalar(Scalar::Time(
            Time::midnight()
                .checked_add(SignedDuration::from_micros(int()?))
                .map_err(|_| bad())?,
        )),
        Type::Timestamp => Value::Scalar(Scalar::DateTime(datetime(int()?)?)),
        Type::Instant => Value::Scalar(Scalar::Timestamp(instant(datetime(int()?)?)?)),
        Type::Interval => {
            let (micros, rest) = bytes.split_first_chunk::<8>().ok_or_else(bad)?;
            let (days, months) = rest.split_first_chunk::<4>().ok_or_else(bad)?;
            if months != [0; 4] {
                return Err(super::unsupported("an interval parameter with months"));
            }
            let days = SignedDuration::from_secs(i64::from(i32::from_be_bytes(*days)) * DAY);
            duration(days + SignedDuration::from_micros(i64::from_be_bytes(*micros)))
        }
        Type::Uuid => Value::Scalar(Scalar::Uuid(u128::from_be_bytes(bytes.try_into().map_err(|_| bad())?))),
        Type::Bytes => Value::Scalar(Scalar::Bytes(bytes.to_vec())),
        Type::Json => {
            let json = bytes.strip_prefix(&[1]).unwrap_or(bytes);
            cast(&Value::Str(String::from_utf8_lossy(json)), kind)?
        }
        Type::List(of) => {
            let mut words = bytes.as_chunks().0.iter().map(|word| i32::from_be_bytes(*word));
            let mut word = || words.next().ok_or_else(bad);
            let (dimensions, _, sent) = (word()?, word()?, word()?);
            let mut items = Vec::new();
            if dimensions > 1 {
                return Err(super::unsupported("a list of lists"));
            }
            if dimensions == 1 {
                let count = word()?;
                let mut rest = bytes.get(20..).ok_or_else(bad)?;
                for _ in 0..count {
                    let (length, more) = rest.split_first_chunk::<4>().ok_or_else(bad)?;
                    let length = i32::from_be_bytes(*length);
                    rest = more;
                    if length < 0 {
                        items.push(Value::Null);
                        continue;
                    }
                    let (item, more) = rest.split_at_checked(length as usize).ok_or_else(bad)?;
                    items.push(cast(&parameter(item, Type::of_oid(sent as u32), true)?, *of)?);
                    rest = more;
                }
            }
            Value::Array(items.into())
        }
        Type::Text | Type::Label | Type::Unknown => unreachable!("text is read above"),
    })
}

fn numeric_read(bytes: &[u8]) -> Option<Value<'static>> {
    let mut words = bytes.as_chunks().0.iter().map(|word| i16::from_be_bytes(*word));
    let (count, weight, sign, places) = (words.next()?, words.next()?, words.next()? as u16, words.next()?);
    match sign {
        0xC000 => return Some(Value::Float(f64::NAN)),
        0xD000 => return Some(Value::Float(f64::INFINITY)),
        0xF000 => return Some(Value::Float(f64::NEG_INFINITY)),
        _ => {}
    }
    let groups: Vec<i16> = words.take(count.max(0) as usize).collect();
    let mut text = String::from(if sign == 0x4000 { "-" } else { "" });
    let group = |at: i32| groups.get(usize::try_from(at).ok()?).copied();
    for at in 0..=i32::from(weight).max(0) {
        let place = at - (0.max(-i32::from(weight)));
        let _ = write!(text, "{:04}", if weight < 0 { 0 } else { group(place).unwrap_or(0) });
    }
    if places > 0 {
        let mut fraction = String::new();
        let mut at = i32::from(weight) + 1;
        if weight < 0 {
            fraction.push_str(&"0000".repeat((-i32::from(weight) - 1) as usize));
            at = 0;
        }
        while fraction.len() < places as usize {
            let _ = write!(fraction, "{:04}", group(at).unwrap_or(0));
            at += 1;
        }
        fraction.truncate(places as usize);
        text.push('.');
        text.push_str(&fraction);
    }
    Some(Value::Scalar(Scalar::Decimal(text.parse().ok()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numerics_are_read_back_from_their_binary_form() {
        for text in [
            "0",
            "1",
            "-1",
            "10000",
            "12345678.9",
            "0.5",
            "0.00001",
            "-0.000012345",
            "99999999.00",
            "0.0000",
            "10000.0001",
            "123456789012345678901234567890.5",
        ] {
            let value = cast(&Value::Str(text.into()), Type::Numeric).unwrap();
            let mut out = Vec::new();
            numeric_form(&mut out, &value);
            let read = numeric_read(&out).unwrap();
            assert_eq!(shown(&read), text, "{out:?}");
        }
    }

    #[test]
    fn intervals_are_read_as_postgresql_writes_them() {
        let read = |text: &str| interval(text).unwrap();
        assert_eq!(read("3 months").months, 3);
        assert_eq!(read("1 year 2 mons").months, 14);
        assert_eq!(read("1 day 02:30:00").length, SignedDuration::from_secs(95_400));
        assert_eq!(read("-90 minutes").length, SignedDuration::from_secs(-5400));
        assert_eq!(
            read("P1M2DT3S"),
            Interval {
                months: 1,
                length: SignedDuration::from_secs(172_803)
            }
        );
        assert!(interval("a while").is_err());
        let written = shown(&duration(SignedDuration::from_secs(-95_400)));
        assert_eq!(written, "-1 day -02:30:00".replace("day", "days"));
    }
}

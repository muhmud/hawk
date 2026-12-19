//! The functions of SQL that give a value for a row. `bind` has the aggregates, and the
//! functions that need types, such as `coalesce()`.

use std::borrow::Cow;

use anyhow::Result;
use jiff::civil::{Date, DateTime, Time};

use super::value::{self, decimal, float, text};
use super::{fail, unsupported, Type, OUT_OF_RANGE};
use crate::decimal::Decimal;
use crate::scalar::{self, Scalar};
use crate::value::Value;

/// What a function takes for an argument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Takes {
    /// A value of this type, to which a literal and a parameter are read.
    Is(Type),
    Number,
    /// A date or a time of any kind.
    Moment,
    Any,
}

/// The type of what a function gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gives {
    Is(Type),
    /// The type of the first argument.
    First,
    /// A float for a float, and else a numeric.
    Real,
    /// The type of the second argument, where a date counts as an instant.
    Truncated,
}

pub struct Builtin {
    pub name: &'static str,
    pub takes: &'static [Takes],
    /// How many of `takes` a call may leave out. With `usize::MAX` it may repeat the last.
    pub spare: usize,
    pub gives: Gives,
    /// Whether a null argument makes the result null, without a call of `run`.
    pub strict: bool,
    pub run: Run,
}

type Run = fn(&[Value<'_>]) -> Result<Value<'static>>;

impl std::fmt::Debug for Builtin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl Builtin {
    /// Whether a call may have `count` arguments.
    pub fn fits(&self, count: usize) -> bool {
        match self.spare {
            usize::MAX => count >= self.takes.len(),
            spare => (self.takes.len() - spare..=self.takes.len()).contains(&count),
        }
    }
}

pub fn find(name: &str, count: usize) -> Option<&'static Builtin> {
    FUNCTIONS
        .iter()
        .find(|function| function.name == name && function.fits(count))
}

pub fn known(name: &str) -> bool {
    FUNCTIONS.iter().any(|function| function.name == name)
}

const TEXT: Takes = Takes::Is(Type::Text);
const INT: Takes = Takes::Is(Type::Int);
const FLOAT: Takes = Takes::Is(Type::Float);

const fn made(name: &'static str, takes: &'static [Takes], gives: Gives, run: Run) -> Builtin {
    Builtin {
        name,
        takes,
        spare: 0,
        gives,
        strict: true,
        run,
    }
}

const fn spared(name: &'static str, takes: &'static [Takes], spare: usize, gives: Gives, run: Run) -> Builtin {
    Builtin {
        spare,
        ..made(name, takes, gives, run)
    }
}

const fn loose(name: &'static str, takes: &'static [Takes], spare: usize, gives: Gives, run: Run) -> Builtin {
    Builtin {
        strict: false,
        ..spared(name, takes, spare, gives, run)
    }
}

fn string<'v>(values: &'v [Value<'_>], at: usize) -> Cow<'v, str> {
    match &values[at] {
        Value::Str(text) | Value::Text(text) => Cow::Borrowed(text),
        other => Cow::Owned(value::shown(other)),
    }
}

fn int(values: &[Value<'_>], at: usize) -> i64 {
    match values.get(at) {
        Some(Value::Int(int)) => *int,
        _ => 0,
    }
}

fn real(values: &[Value<'_>], at: usize) -> f64 {
    values.get(at).and_then(float).unwrap_or(f64::NAN)
}

fn whole_text(written: String) -> Result<Value<'static>> {
    Ok(text(written))
}

/// The part of `written` that starts at letter `start`, counted from 1, and has `count`
/// letters, where a start before the text uses up some of them.
fn part(written: &str, start: i64, count: Option<i64>) -> Result<Value<'static>> {
    let end = match count {
        Some(count) if count < 0 => return Err(fail("22011", "negative substring length not allowed")),
        Some(count) => start.saturating_add(count),
        None => i64::MAX,
    };
    let first = start.max(1);
    let length = (end - first).max(0);
    Ok(text(
        written
            .chars()
            .skip((first - 1) as usize)
            .take(length as usize)
            .collect::<String>(),
    ))
}

fn trimmed(values: &[Value<'_>], start: bool, end: bool) -> Result<Value<'static>> {
    let written = string(values, 0);
    let letters: Vec<char> = match values.len() {
        1 => vec![' '],
        _ => string(values, 1).chars().collect(),
    };
    let mut kept = &*written;
    if start {
        kept = kept.trim_start_matches(&letters[..]);
    }
    if end {
        kept = kept.trim_end_matches(&letters[..]);
    }
    whole_text(kept.to_string())
}

/// `lpad()` and `rpad()`.
fn padded(values: &[Value<'_>], left: bool) -> Result<Value<'static>> {
    let written = string(values, 0);
    let count = int(values, 1).clamp(0, 1 << 24) as usize;
    let filler: Vec<char> = match values.len() {
        2 => vec![' '],
        _ => string(values, 2).chars().collect(),
    };
    let length = written.chars().count();
    let filling: String = match filler.is_empty() {
        true => String::new(),
        false => filler.iter().cycle().take(count.saturating_sub(length)).collect(),
    };
    let kept: String = written.chars().take(count).collect();
    whole_text(if left { filling + &kept } else { kept + &filling })
}

/// Rounds a number with `round` for a float and `places` for a decimal.
fn rounding(value: &Value<'_>, round: fn(f64) -> f64, places: fn(&Decimal) -> Decimal) -> Result<Value<'static>> {
    Ok(match value {
        Value::Int(int) => Value::Int(*int),
        Value::Float(float) => Value::Float(round(*float)),
        other => Value::Scalar(Scalar::Decimal(places(&decimal(other)?))),
    })
}

/// `decimal` with `places` digits after the point, cut towards zero.
fn cut(decimal: &Decimal, places: i64) -> Decimal {
    decimal.big().with_scale(places).into()
}

/// `decimal` as the whole number below it, or with `up` the one above.
fn whole(decimal: &Decimal, up: bool) -> Decimal {
    let towards = cut(decimal, 0);
    let step = match up {
        true if towards < *decimal => 1,
        false if towards > *decimal => -1,
        _ => return towards,
    };
    Decimal::from(step).sum(&towards, false).unwrap_or(towards)
}

fn round(values: &[Value<'_>]) -> Result<Value<'static>> {
    let places = int(values, 1);
    if values.len() == 1 {
        return rounding(&values[0], f64::round_ties_even, |decimal| {
            scalar::rounded(&decimal.big(), 0).into()
        });
    }
    let big = decimal(&values[0])?.big();
    let rounded = match u8::try_from(places) {
        Ok(places) => scalar::rounded(&big, places),
        Err(_) => big
            .with_scale_round(places, bigdecimal::RoundingMode::HalfUp)
            .with_scale(0),
    };
    Ok(Value::Scalar(Scalar::Decimal(rounded.into())))
}

fn powers(values: &[Value<'_>]) -> Result<Value<'static>> {
    let result = real(values, 0).powf(real(values, 1));
    match result.is_finite() || !real(values, 0).is_finite() {
        true => Ok(Value::Float(result)),
        false => Err(fail(OUT_OF_RANGE, "value out of range: overflow")),
    }
}

fn logarithm(value: f64, log: fn(f64) -> f64) -> Result<Value<'static>> {
    match value > 0.0 {
        true => Ok(Value::Float(log(value))),
        false => Err(fail("2201E", "cannot take logarithm of a number that is not positive")),
    }
}

/// The date and time of a moment, in UTC.
fn datetime(value: &Value<'_>) -> Option<DateTime> {
    Some(match value {
        Value::Scalar(Scalar::Date(date)) => date.to_datetime(Time::midnight()),
        Value::Scalar(Scalar::DateTime(datetime)) => *datetime,
        Value::Scalar(Scalar::Timestamp(timestamp)) => value::clock(*timestamp),
        Value::Scalar(Scalar::Time(time)) => time.to_datetime(Date::constant(1970, 1, 1)),
        _ => return None,
    })
}

/// `date_part()`, which `extract()` is too.
fn date_part(values: &[Value<'_>]) -> Result<Value<'static>> {
    let name = string(values, 0).to_ascii_lowercase();
    let name = name.strip_suffix('s').filter(|_| name != "dows").unwrap_or(&name);
    let seconds = |whole: i64, nanos: i64| {
        let micros = i128::from(whole) * 1_000_000 + i128::from(nanos / 1000);
        Value::Scalar(Scalar::Decimal(Decimal::fit(micros, 6)))
    };
    if let Value::Scalar(Scalar::Duration(length)) = &values[1] {
        let total = length.as_secs();
        return Ok(match name {
            "epoch" => seconds(total, i64::from(length.subsec_nanos())),
            "day" => Value::Int(total / 86_400),
            "hour" => Value::Int(total % 86_400 / 3600),
            "minute" => Value::Int(total % 3600 / 60),
            "second" => seconds(total % 60, i64::from(length.subsec_nanos())),
            "year" | "month" => Value::Int(0),
            _ => return Err(unsupported(format!("extracting {name} from an interval"))),
        });
    }
    let at = datetime(&values[1]).ok_or_else(|| unsupported(format!("extracting {name} from {}", values[1].kind())))?;
    let week = at.date().iso_week_date();
    Ok(match name {
        "epoch" => {
            let since = at.duration_since(Date::constant(1970, 1, 1).to_datetime(Time::midnight()));
            seconds(since.as_secs(), i64::from(since.subsec_nanos()))
        }
        "millennium" => Value::Int((i64::from(at.year()) + 999) / 1000),
        "century" => Value::Int((i64::from(at.year()) + 99) / 100),
        "decade" => Value::Int(i64::from(at.year()) / 10),
        "year" => Value::Int(at.year().into()),
        "quarter" => Value::Int((i64::from(at.month()) + 2) / 3),
        "month" => Value::Int(at.month().into()),
        "week" => Value::Int(week.week().into()),
        "isoyear" => Value::Int(week.year().into()),
        "day" => Value::Int(at.day().into()),
        "doy" => Value::Int(at.date().day_of_year().into()),
        "dow" => Value::Int(at.weekday().to_sunday_zero_offset().into()),
        "isodow" => Value::Int(at.weekday().to_monday_one_offset().into()),
        "hour" => Value::Int(at.hour().into()),
        "minute" => Value::Int(at.minute().into()),
        "second" => seconds(at.second().into(), at.subsec_nanosecond().into()),
        "millisecond" => Value::Int(i64::from(at.second()) * 1000 + i64::from(at.subsec_nanosecond()) / 1_000_000),
        "microsecond" => Value::Int(i64::from(at.second()) * 1_000_000 + i64::from(at.subsec_nanosecond()) / 1000),
        _ => return Err(fail("22023", format!("unit \"{name}\" not recognized"))),
    })
}

fn date_trunc(values: &[Value<'_>]) -> Result<Value<'static>> {
    let unit = string(values, 0).to_ascii_lowercase();
    let at = datetime(&values[1]).ok_or_else(|| unsupported(format!("truncating {}", values[1].kind())))?;
    let (date, time) = (at.date(), at.time());
    let day = |date: Date| date.to_datetime(Time::midnight());
    let month = |month: i8| Date::new(at.year(), month, 1).map(day);
    let clock = |hour, minute, second, nanos| Time::new(hour, minute, second, nanos).map(|time| date.to_datetime(time));
    let nanos = time.subsec_nanosecond();
    let cut = match unit.as_str() {
        "microsecond" | "microseconds" => clock(time.hour(), time.minute(), time.second(), nanos / 1000 * 1000),
        "millisecond" | "milliseconds" => {
            clock(time.hour(), time.minute(), time.second(), nanos / 1_000_000 * 1_000_000)
        }
        "second" => clock(time.hour(), time.minute(), time.second(), 0),
        "minute" => clock(time.hour(), time.minute(), 0, 0),
        "hour" => clock(time.hour(), 0, 0, 0),
        "day" => Ok(day(date)),
        "week" => {
            let back = jiff::Span::new().days(i64::from(date.weekday().to_monday_zero_offset()));
            date.checked_sub(back).map(day)
        }
        "month" => month(date.month()),
        "quarter" => month((date.month() - 1) / 3 * 3 + 1),
        "year" => month(1),
        "decade" => Date::new(at.year() / 10 * 10, 1, 1).map(day),
        "century" => Date::new((at.year() - 1) / 100 * 100 + 1, 1, 1).map(day),
        _ => return Err(fail("22023", format!("unit \"{unit}\" not recognized"))),
    };
    let cut = cut.map_err(|_| fail("22008", "timestamp out of range"))?;
    Ok(Value::Scalar(match &values[1] {
        Value::Scalar(Scalar::DateTime(_)) => Scalar::DateTime(cut),
        _ => Scalar::Timestamp(value::instant(cut)?),
    }))
}

fn now() -> jiff::Timestamp {
    let now = jiff::Timestamp::now();
    jiff::Timestamp::from_microsecond(now.as_microsecond()).unwrap_or(now)
}

fn split_part(values: &[Value<'_>]) -> Result<Value<'static>> {
    let (written, between) = (string(values, 0), string(values, 1));
    let parts: Vec<&str> = match between.is_empty() {
        true => vec![&written],
        false => written.split(&*between).collect(),
    };
    let at = int(values, 2);
    let at = match at {
        0 => return Err(fail("22023", "field position must not be zero")),
        1.. => usize::try_from(at - 1).ok(),
        _ => parts.len().checked_sub(at.unsigned_abs() as usize),
    };
    whole_text(at.and_then(|at| parts.get(at)).copied().unwrap_or_default().to_string())
}

/// The field or the item of a JSON value that `->` names.
fn member(values: &[Value<'_>]) -> Value<'static> {
    let found = match (&values[0], &values[1]) {
        (Value::Object(_), Value::Str(name)) => values[0].borrowed().field(name),
        (Value::Array(items), Value::Int(at)) => {
            let at = if *at < 0 { items.len() as i64 + at } else { *at };
            usize::try_from(at)
                .ok()
                .and_then(|at| items.get(at))
                .map(Value::borrowed)
        }
        _ => None,
    };
    found.map_or(Value::Null, |value| value.owned())
}

fn initcap(written: &str) -> String {
    let mut start = true;
    let mut out = String::with_capacity(written.len());
    for letter in written.chars() {
        match start {
            true => out.extend(letter.to_uppercase()),
            false => out.extend(letter.to_lowercase()),
        }
        start = !letter.is_alphanumeric();
    }
    out
}

/// The name that `format_type()` gives the type numbered `oid`.
pub fn type_name(oid: i64) -> &'static str {
    match oid {
        16 => "boolean",
        17 => "bytea",
        19 => "name",
        20 => "bigint",
        21 => "smallint",
        23 => "integer",
        25 => "text",
        26 => "oid",
        700 => "real",
        701 => "double precision",
        1043 => "character varying",
        1082 => "date",
        1083 => "time without time zone",
        1114 => "timestamp without time zone",
        1184 => "timestamp with time zone",
        1186 => "interval",
        1700 => "numeric",
        2950 => "uuid",
        3802 => "jsonb",
        _ => "???",
    }
}

fn regexp_replace(values: &[Value<'_>]) -> Result<Value<'static>> {
    let flags = if values.len() > 3 {
        string(values, 3)
    } else {
        Cow::Borrowed("")
    };
    let regex = regex::RegexBuilder::new(&string(values, 1))
        .case_insensitive(flags.contains('i'))
        .build()
        .map_err(|_| fail("2201B", "invalid regular expression"))?;
    // `\1` in SQL is `${1}` to `Regex`, where `$` stands for itself as `$$`.
    let mut with = String::new();
    let replacement = string(values, 2);
    let mut letters = replacement.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '$' => with.push_str("$$"),
            '\\' => match letters.next() {
                Some(digit @ '0'..='9') => with.push_str(&format!("${{{digit}}}")),
                Some('&') => with.push_str("${0}"),
                Some(other) => with.push(other),
                None => with.push('\\'),
            },
            letter => with.push(letter),
        }
    }
    let written = string(values, 0);
    let limit = if flags.contains('g') { 0 } else { 1 };
    whole_text(regex.replacen(&written, limit, &*with).into_owned())
}

static FUNCTIONS: &[Builtin] = &[
    made("lower", &[TEXT], Gives::Is(Type::Text), |v| {
        whole_text(string(v, 0).to_lowercase())
    }),
    made("upper", &[TEXT], Gives::Is(Type::Text), |v| {
        whole_text(string(v, 0).to_uppercase())
    }),
    made("initcap", &[TEXT], Gives::Is(Type::Text), |v| {
        whole_text(initcap(&string(v, 0)))
    }),
    made("length", &[TEXT], Gives::Is(Type::Int), |v| {
        Ok(Value::Int(string(v, 0).chars().count() as i64))
    }),
    made("char_length", &[TEXT], Gives::Is(Type::Int), |v| {
        Ok(Value::Int(string(v, 0).chars().count() as i64))
    }),
    made("character_length", &[TEXT], Gives::Is(Type::Int), |v| {
        Ok(Value::Int(string(v, 0).chars().count() as i64))
    }),
    made("octet_length", &[Takes::Any], Gives::Is(Type::Int), |v| {
        Ok(Value::Int(match &v[0] {
            Value::Scalar(Scalar::Bytes(bytes)) => bytes.len() as i64,
            _ => string(v, 0).len() as i64,
        }))
    }),
    spared("substr", &[TEXT, INT, INT], 1, Gives::Is(Type::Text), |v| {
        part(&string(v, 0), int(v, 1), (v.len() > 2).then(|| int(v, 2)))
    }),
    spared("substring", &[TEXT, INT, INT], 1, Gives::Is(Type::Text), |v| {
        part(&string(v, 0), int(v, 1), (v.len() > 2).then(|| int(v, 2)))
    }),
    made("left", &[TEXT, INT], Gives::Is(Type::Text), |v| {
        let written = string(v, 0);
        let count = match int(v, 1) {
            count if count < 0 => written.chars().count() as i64 + count,
            count => count,
        };
        whole_text(written.chars().take(count.max(0) as usize).collect())
    }),
    made("right", &[TEXT, INT], Gives::Is(Type::Text), |v| {
        let written = string(v, 0);
        let length = written.chars().count() as i64;
        let skipped = match int(v, 1) {
            count if count < 0 => -count,
            count => length - count,
        };
        whole_text(written.chars().skip(skipped.max(0) as usize).collect())
    }),
    spared("btrim", &[TEXT, TEXT], 1, Gives::Is(Type::Text), |v| {
        trimmed(v, true, true)
    }),
    spared("ltrim", &[TEXT, TEXT], 1, Gives::Is(Type::Text), |v| {
        trimmed(v, true, false)
    }),
    spared("rtrim", &[TEXT, TEXT], 1, Gives::Is(Type::Text), |v| {
        trimmed(v, false, true)
    }),
    spared("lpad", &[TEXT, INT, TEXT], 1, Gives::Is(Type::Text), |v| {
        padded(v, true)
    }),
    spared("rpad", &[TEXT, INT, TEXT], 1, Gives::Is(Type::Text), |v| {
        padded(v, false)
    }),
    made("replace", &[TEXT, TEXT, TEXT], Gives::Is(Type::Text), |v| {
        let (written, from) = (string(v, 0), string(v, 1));
        match from.is_empty() {
            true => whole_text(written.into_owned()),
            false => whole_text(written.replace(&*from, &string(v, 2))),
        }
    }),
    made("repeat", &[TEXT, INT], Gives::Is(Type::Text), |v| {
        let (written, count) = (string(v, 0), int(v, 1).max(0) as usize);
        match written.len().checked_mul(count).is_some_and(|bytes| bytes <= 1 << 26) {
            true => whole_text(written.repeat(count)),
            false => Err(fail("54000", "requested length too large")),
        }
    }),
    made("reverse", &[TEXT], Gives::Is(Type::Text), |v| {
        whole_text(string(v, 0).chars().rev().collect())
    }),
    made("strpos", &[TEXT, TEXT], Gives::Is(Type::Int), |v| {
        let written = string(v, 0);
        let place = written.find(&*string(v, 1));
        Ok(Value::Int(
            place.map_or(0, |at| written[..at].chars().count() as i64 + 1),
        ))
    }),
    made("starts_with", &[TEXT, TEXT], Gives::Is(Type::Bool), |v| {
        Ok(Value::Bool(string(v, 0).starts_with(&*string(v, 1))))
    }),
    made("split_part", &[TEXT, TEXT, INT], Gives::Is(Type::Text), split_part),
    spared(
        "regexp_replace",
        &[TEXT, TEXT, TEXT, TEXT],
        1,
        Gives::Is(Type::Text),
        regexp_replace,
    ),
    made("ascii", &[TEXT], Gives::Is(Type::Int), |v| {
        Ok(Value::Int(
            string(v, 0)
                .chars()
                .next()
                .map_or(0, |letter| i64::from(u32::from(letter))),
        ))
    }),
    loose("concat", &[Takes::Any], usize::MAX, Gives::Is(Type::Text), |v| {
        let held = v.iter().filter(|value| !matches!(value, Value::Null));
        whole_text(held.map(value::shown).collect())
    }),
    loose(
        "concat_ws",
        &[TEXT, Takes::Any],
        usize::MAX,
        Gives::Is(Type::Text),
        |v| {
            if matches!(v[0], Value::Null) {
                return Ok(Value::Null);
            }
            let held = v[1..].iter().filter(|value| !matches!(value, Value::Null));
            whole_text(held.map(value::shown).collect::<Vec<_>>().join(&string(v, 0)))
        },
    ),
    made("||", &[Takes::Any, Takes::Any], Gives::Is(Type::Text), |v| {
        whole_text(value::shown(&v[0]) + &value::shown(&v[1]))
    }),
    made("->", &[Takes::Any, Takes::Any], Gives::Is(Type::Json), |v| {
        Ok(member(v))
    }),
    made("->>", &[Takes::Any, Takes::Any], Gives::Is(Type::Text), |v| {
        value::cast(&member(v), Type::Text)
    }),
    // The quotient of two numerics, which may be whole numbers.
    made("/", &[Takes::Number, Takes::Number], Gives::Is(Type::Numeric), |v| {
        value::arithmetic(scalar::Op::Div, &Value::Scalar(Scalar::Decimal(decimal(&v[0])?)), &v[1])
    }),
    made("abs", &[Takes::Number], Gives::First, |v| match &v[0] {
        Value::Int(int) => int
            .checked_abs()
            .map(Value::Int)
            .ok_or_else(|| fail(OUT_OF_RANGE, "bigint out of range")),
        Value::Float(float) => Ok(Value::Float(float.abs())),
        other => {
            let big = decimal(other)?.big();
            Ok(Value::Scalar(Scalar::Decimal(big.abs().into())))
        }
    }),
    made("ceil", &[Takes::Number], Gives::First, |v| {
        rounding(&v[0], f64::ceil, |decimal| whole(decimal, true))
    }),
    made("ceiling", &[Takes::Number], Gives::First, |v| {
        rounding(&v[0], f64::ceil, |decimal| whole(decimal, true))
    }),
    made("floor", &[Takes::Number], Gives::First, |v| {
        rounding(&v[0], f64::floor, |decimal| whole(decimal, false))
    }),
    made("round", &[Takes::Number], Gives::First, round),
    made(
        "round",
        &[Takes::Is(Type::Numeric), INT],
        Gives::Is(Type::Numeric),
        round,
    ),
    made("trunc", &[Takes::Number], Gives::First, |v| {
        rounding(&v[0], f64::trunc, |decimal| cut(decimal, 0))
    }),
    made(
        "trunc",
        &[Takes::Is(Type::Numeric), INT],
        Gives::Is(Type::Numeric),
        |v| Ok(Value::Scalar(Scalar::Decimal(cut(&decimal(&v[0])?, int(v, 1))))),
    ),
    made("sign", &[Takes::Number], Gives::First, |v| {
        Ok(match &v[0] {
            Value::Float(float) if *float == 0.0 => Value::Float(0.0),
            Value::Float(float) => Value::Float(float.signum()),
            other => Value::Int(float(other).map_or(0, |float| if float == 0.0 { 0 } else { float.signum() as i64 })),
        })
    }),
    made("mod", &[Takes::Number, Takes::Number], Gives::First, |v| {
        value::remainder(&v[0], &v[1])
    }),
    made("power", &[FLOAT, FLOAT], Gives::Is(Type::Float), powers),
    made("pow", &[FLOAT, FLOAT], Gives::Is(Type::Float), powers),
    made("sqrt", &[FLOAT], Gives::Is(Type::Float), |v| match real(v, 0) {
        value if value < 0.0 => Err(fail("2201F", "cannot take square root of a negative number")),
        value => Ok(Value::Float(value.sqrt())),
    }),
    made("exp", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).exp()))
    }),
    made("ln", &[FLOAT], Gives::Is(Type::Float), |v| {
        logarithm(real(v, 0), f64::ln)
    }),
    made("log", &[FLOAT], Gives::Is(Type::Float), |v| {
        logarithm(real(v, 0), f64::log10)
    }),
    made("log10", &[FLOAT], Gives::Is(Type::Float), |v| {
        logarithm(real(v, 0), f64::log10)
    }),
    made("sin", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).sin()))
    }),
    made("cos", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).cos()))
    }),
    made("tan", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).tan()))
    }),
    made("atan2", &[FLOAT, FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).atan2(real(v, 1))))
    }),
    made("degrees", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).to_degrees()))
    }),
    made("radians", &[FLOAT], Gives::Is(Type::Float), |v| {
        Ok(Value::Float(real(v, 0).to_radians()))
    }),
    made("pi", &[], Gives::Is(Type::Float), |_| {
        Ok(Value::Float(std::f64::consts::PI))
    }),
    made("date_part", &[TEXT, Takes::Moment], Gives::Is(Type::Numeric), date_part),
    made("date_trunc", &[TEXT, Takes::Moment], Gives::Truncated, date_trunc),
    made("to_timestamp", &[FLOAT], Gives::Is(Type::Instant), |v| {
        value::cast(&Value::Float(real(v, 0)), Type::Instant)
    }),
    made("now", &[], Gives::Is(Type::Instant), |_| {
        Ok(Value::Scalar(Scalar::Timestamp(now())))
    }),
    made("current_timestamp", &[], Gives::Is(Type::Instant), |_| {
        Ok(Value::Scalar(Scalar::Timestamp(now())))
    }),
    made("statement_timestamp", &[], Gives::Is(Type::Instant), |_| {
        Ok(Value::Scalar(Scalar::Timestamp(now())))
    }),
    made("transaction_timestamp", &[], Gives::Is(Type::Instant), |_| {
        Ok(Value::Scalar(Scalar::Timestamp(now())))
    }),
    made("clock_timestamp", &[], Gives::Is(Type::Instant), |_| {
        Ok(Value::Scalar(Scalar::Timestamp(now())))
    }),
    made("localtimestamp", &[], Gives::Is(Type::Timestamp), |_| {
        Ok(Value::Scalar(Scalar::DateTime(value::clock(now()))))
    }),
    made("current_date", &[], Gives::Is(Type::Date), |_| {
        Ok(Value::Scalar(Scalar::Date(value::clock(now()).date())))
    }),
    made("localtime", &[], Gives::Is(Type::Time), |_| {
        Ok(Value::Scalar(Scalar::Time(value::clock(now()).time())))
    }),
    // What clients ask of the server itself.
    made("version", &[], Gives::Is(Type::Text), |_| {
        whole_text(format!(
            "PostgreSQL {} (hawk {})",
            super::server::VERSION,
            env!("CARGO_PKG_VERSION")
        ))
    }),
    made("current_schema", &[], Gives::Is(Type::Text), |_| Ok(text("public"))),
    made("pg_backend_pid", &[], Gives::Is(Type::Int), |_| {
        Ok(Value::Int(i64::from(std::process::id())))
    }),
    made("pg_is_in_recovery", &[], Gives::Is(Type::Bool), |_| {
        Ok(Value::Bool(false))
    }),
    made("pg_table_is_visible", &[INT], Gives::Is(Type::Bool), |_| {
        Ok(Value::Bool(true))
    }),
    made("pg_type_is_visible", &[INT], Gives::Is(Type::Bool), |_| {
        Ok(Value::Bool(true))
    }),
    made("pg_function_is_visible", &[INT], Gives::Is(Type::Bool), |_| {
        Ok(Value::Bool(true))
    }),
    made("pg_get_userbyid", &[INT], Gives::Is(Type::Text), |_| Ok(text("hawk"))),
    made("pg_encoding_to_char", &[INT], Gives::Is(Type::Text), |_| {
        Ok(text("UTF8"))
    }),
    loose("format_type", &[INT, INT], 0, Gives::Is(Type::Text), |v| {
        Ok(match &v[0] {
            Value::Int(oid) => text(type_name(*oid)),
            _ => Value::Null,
        })
    }),
    loose(
        "pg_get_expr",
        &[Takes::Any, Takes::Any, Takes::Any],
        1,
        Gives::Is(Type::Text),
        |v| value::cast(&v[0], Type::Text),
    ),
    loose(
        "obj_description",
        &[Takes::Any, Takes::Any],
        1,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    loose(
        "col_description",
        &[Takes::Any, Takes::Any],
        0,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    loose(
        "shobj_description",
        &[Takes::Any, Takes::Any],
        0,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    // A table here is no partition, so its one ancestor is itself.
    made("pg_partition_ancestors", &[INT], Gives::Is(Type::Int), |v| {
        Ok(v[0].owned())
    }),
    loose(
        "pg_get_function_result",
        &[Takes::Any],
        0,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    loose(
        "pg_get_function_arguments",
        &[Takes::Any],
        0,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    made("array_length", &[Takes::Any, INT], Gives::Is(Type::Int), |v| {
        Ok(match &v[0] {
            Value::Array(items) if !items.is_empty() && int(v, 1) == 1 => Value::Int(items.len() as i64),
            _ => Value::Null,
        })
    }),
    made("cardinality", &[Takes::Any], Gives::Is(Type::Int), |v| {
        Ok(match &v[0] {
            Value::Array(items) => Value::Int(items.len() as i64),
            _ => Value::Null,
        })
    }),
    made(
        "array_to_string",
        &[Takes::Any, TEXT],
        Gives::Is(Type::Text),
        |v| match &v[0] {
            Value::Array(items) => {
                let held = items.iter().filter(|item| !matches!(item, Value::Null));
                whole_text(held.map(value::shown).collect::<Vec<_>>().join(&string(v, 1)))
            }
            other => Ok(other.owned()),
        },
    ),
    loose("pg_get_partkeydef", &[Takes::Any], 0, Gives::Is(Type::Text), |_| {
        Ok(Value::Null)
    }),
    loose(
        "pg_get_statisticsobjdef_columns",
        &[Takes::Any],
        0,
        Gives::Is(Type::Text),
        |_| Ok(Value::Null),
    ),
    loose(
        "pg_relation_is_publishable",
        &[Takes::Any],
        0,
        Gives::Is(Type::Bool),
        |_| Ok(Value::Bool(false)),
    ),
    loose("pg_table_size", &[Takes::Any], 0, Gives::Is(Type::Int), |_| {
        Ok(Value::Null)
    }),
    loose("pg_total_relation_size", &[Takes::Any], 0, Gives::Is(Type::Int), |_| {
        Ok(Value::Null)
    }),
    loose("pg_size_pretty", &[Takes::Any], 0, Gives::Is(Type::Text), |_| {
        Ok(Value::Null)
    }),
    loose(
        "has_table_privilege",
        &[Takes::Any, Takes::Any, Takes::Any],
        1,
        Gives::Is(Type::Bool),
        |_| Ok(Value::Bool(true)),
    ),
    loose(
        "has_schema_privilege",
        &[Takes::Any, Takes::Any, Takes::Any],
        1,
        Gives::Is(Type::Bool),
        |_| Ok(Value::Bool(true)),
    ),
    loose("array_to_string", &[Takes::Any, TEXT], 0, Gives::Is(Type::Text), |v| {
        Ok(match &v[0] {
            Value::Array(items) => text(items.iter().map(value::shown).collect::<Vec<_>>().join(&string(v, 1))),
            _ => Value::Null,
        })
    }),
];

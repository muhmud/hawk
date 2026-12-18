//! The scalars that hold dates, times and lengths of time.
//!
//! Glossary:
//!   timestamp   a moment, the same everywhere, e.g. `2024-03-01T12:00:00Z`
//!   datetime    a date and a time of day with no zone, e.g. `2024-03-01T12:00:00`
//!   date        `2024-03-01`
//!   time        a time of day, `12:00:00`
//!   duration    a length of time, e.g. `1h 30m`. A day is 24 hours.
//!   temporal    any of the first four
//!
//!   zone        a named time zone, e.g. `Europe/London`, which says what a clock there
//!               reads at a timestamp. Where a datetime happens twice as clocks go
//!               back, it is the first time; where it is skipped as they go forward,
//!               it is the time that much later.
//!
//! NOTE: where a timestamp is needed and there is no zone, the zone is UTC. That is how
//! text without an offset is read, and how a timestamp gives its date and time.

use std::cmp::Ordering;

use anyhow::{anyhow, bail, Result};
use jiff::civil::{Date, DateTime, Time};
use jiff::fmt::strtime;
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use crate::scalar::{self, Kind, Op, Scalar};
use crate::value::Value;

fn utc(timestamp: Timestamp) -> DateTime {
    Offset::UTC.to_datetime(timestamp)
}

fn instant(datetime: DateTime) -> Result<Timestamp> {
    Ok(Offset::UTC.to_timestamp(datetime)?)
}

fn midnight(date: Date) -> DateTime {
    date.to_datetime(Time::midnight())
}

/// The date and time of a temporal scalar. A time is on the first day of year 1.
fn datetime(scalar: &Scalar) -> Option<DateTime> {
    Some(match scalar {
        Scalar::Timestamp(timestamp) => utc(*timestamp),
        Scalar::DateTime(datetime) => *datetime,
        Scalar::Date(date) => midnight(*date),
        Scalar::Time(time) => time.to_datetime(Date::constant(1, 1, 1)),
        _ => return None,
    })
}

fn duration_of(seconds: f64) -> Result<SignedDuration> {
    SignedDuration::try_from_secs_f64(seconds).map_err(|_| anyhow!("{seconds} seconds is not a length of time"))
}

/// Converts `value` to the temporal or duration `kind`, or gives `None` if `kind` is not
/// one or the value cannot be converted. Text is read as ISO 8601, a number is seconds,
/// for a timestamp since 1970, and a temporal gives the part of it that `kind` holds.
pub fn convert(kind: Kind, value: &Value<'_>) -> Result<Option<Scalar>> {
    let text = match value {
        Value::Str(text) | Value::Text(text) => Some(text.trim()),
        _ => None,
    };
    let whole = match value {
        Value::Scalar(scalar) => datetime(scalar),
        _ => None,
    };
    Ok(match (kind, value) {
        (Kind::Timestamp, Value::Int(seconds)) => Some(Scalar::Timestamp(Timestamp::from_second(*seconds)?)),
        (Kind::Timestamp, Value::Float(seconds)) => {
            Some(Scalar::Timestamp(Timestamp::from_duration(duration_of(*seconds)?)?))
        }
        (Kind::Timestamp, exact) if scalar::float(exact).is_some() => {
            let seconds = scalar::float(exact).unwrap_or(f64::NAN);
            Some(Scalar::Timestamp(Timestamp::from_duration(duration_of(seconds)?)?))
        }
        (Kind::Timestamp, Value::Scalar(Scalar::DateTime(_) | Scalar::Date(_))) => {
            Some(Scalar::Timestamp(instant(whole.expect("a temporal has a datetime"))?))
        }
        (Kind::Timestamp, _) => match text {
            Some(text) => match (text.parse::<Timestamp>(), text.parse::<DateTime>()) {
                (Ok(timestamp), _) => Some(Scalar::Timestamp(timestamp)),
                (_, Ok(datetime)) => Some(Scalar::Timestamp(instant(datetime)?)),
                _ => None,
            },
            None => None,
        },
        (Kind::DateTime, Value::Scalar(Scalar::Timestamp(_) | Scalar::Date(_))) => whole.map(Scalar::DateTime),
        (Kind::DateTime, _) => text.and_then(|text| text.parse().ok()).map(Scalar::DateTime),
        (Kind::Date, Value::Scalar(Scalar::Timestamp(_) | Scalar::DateTime(_))) => {
            whole.map(|whole| Scalar::Date(whole.date()))
        }
        (Kind::Date, _) => text.and_then(|text| text.parse().ok()).map(Scalar::Date),
        (Kind::Time, Value::Scalar(Scalar::Timestamp(_) | Scalar::DateTime(_))) => {
            whole.map(|whole| Scalar::Time(whole.time()))
        }
        (Kind::Time, _) => text.and_then(|text| text.parse().ok()).map(Scalar::Time),
        (Kind::Duration, Value::Int(seconds)) => Some(Scalar::Duration(SignedDuration::from_secs(*seconds))),
        (Kind::Duration, Value::Float(seconds)) => Some(Scalar::Duration(duration_of(*seconds)?)),
        (Kind::Duration, exact) if scalar::float(exact).is_some() => {
            Some(Scalar::Duration(duration_of(scalar::float(exact).unwrap_or(f64::NAN))?))
        }
        (Kind::Duration, _) => text.and_then(|text| text.parse().ok()).map(Scalar::Duration),
        _ => None,
    })
}

fn zone_of(name: &str) -> Result<TimeZone> {
    TimeZone::get(name).map_err(|_| anyhow!("\"{name}\" is not a time zone, e.g. Europe/London"))
}

/// Converts `value` to the temporal `kind` in the zone called `zone`. For a timestamp
/// the zone is where a datetime, a date or text without an offset is. For any other
/// kind it is where the clock is read for a timestamp.
pub fn convert_in(kind: Kind, value: &Value<'_>, zone: &str) -> Result<Option<Scalar>> {
    let zone = zone_of(zone)?;
    if kind == Kind::Timestamp {
        let local = match value {
            Value::Scalar(Scalar::DateTime(datetime)) => Some(*datetime),
            Value::Scalar(Scalar::Date(date)) => Some(midnight(*date)),
            Value::Str(text) | Value::Text(text) if text.trim().parse::<Timestamp>().is_err() => {
                text.trim().parse().ok()
            }
            _ => None,
        };
        return match local {
            Some(local) => Ok(Some(Scalar::Timestamp(zone.to_timestamp(local)?))),
            None => convert(kind, value),
        };
    }
    let timestamp = match value {
        Value::Scalar(Scalar::Timestamp(timestamp)) => Some(*timestamp),
        Value::Str(text) | Value::Text(text) => text.trim().parse::<Timestamp>().ok(),
        Value::Int(_) | Value::Float(_) | Value::Scalar(Scalar::Int128(_) | Scalar::Decimal(_)) => {
            match convert(Kind::Timestamp, value)? {
                Some(Scalar::Timestamp(timestamp)) => Some(timestamp),
                _ => None,
            }
        }
        _ => None,
    };
    match timestamp {
        Some(timestamp) => {
            let local = zone.to_datetime(timestamp);
            Ok(match kind {
                Kind::DateTime => Some(Scalar::DateTime(local)),
                Kind::Date => Some(Scalar::Date(local.date())),
                Kind::Time => Some(Scalar::Time(local.time())),
                _ => None,
            })
        }
        None => bail!(
            "{}: a zone needs a timestamp to read the clock at, got \"{}\"",
            kind.name(),
            value.text()
        ),
    }
}

/// Reads `text` as the temporal `kind` in a `strptime` format, e.g.
/// `%d/%b/%Y:%H:%M:%S %z`. A timestamp read without an offset is in `zone`, or in UTC.
pub fn parse(kind: Kind, text: &str, format: &str, zone: Option<&str>) -> Result<Scalar> {
    let read = strtime::parse(format, text.trim())
        .map_err(|error| anyhow!("\"{text}\" is not in the format {format}: {error}"))?;
    Ok(match kind {
        Kind::Timestamp => Scalar::Timestamp(match read.to_timestamp() {
            Ok(timestamp) => timestamp,
            Err(_) => match zone {
                Some(zone) => zone_of(zone)?.to_timestamp(read.to_datetime()?)?,
                None => instant(read.to_datetime()?)?,
            },
        }),
        Kind::DateTime => Scalar::DateTime(read.to_datetime()?),
        Kind::Date => Scalar::Date(read.to_date()?),
        Kind::Time => Scalar::Time(read.to_time()?),
        other => bail!("{} takes no format", other.name()),
    })
}

/// The text of a temporal in a `strftime` format, or `None` if `scalar` is not one. A
/// timestamp is written as the clock in `zone` reads, or in UTC.
pub fn format(scalar: &Scalar, pattern: &str, zone: Option<&str>) -> Result<Option<String>> {
    let text = match (scalar, zone) {
        (Scalar::Timestamp(timestamp), Some(zone)) => {
            zone_of(zone)?;
            strtime::format(pattern, &timestamp.in_tz(zone)?)
        }
        (_, Some(_)) => bail!("format: only a timestamp takes a zone"),
        (scalar, None) => match scalar {
            Scalar::Timestamp(timestamp) => strtime::format(pattern, *timestamp),
            Scalar::DateTime(datetime) => strtime::format(pattern, *datetime),
            Scalar::Date(date) => strtime::format(pattern, *date),
            Scalar::Time(time) => strtime::format(pattern, *time),
            _ => return Ok(None),
        },
    };
    Ok(Some(text.map_err(|error| anyhow!("format: {error}"))?))
}

/// A named part of a temporal or a duration, e.g. `year`, or `None` if it has no such
/// part. `weekday` is 1 for Monday to 7 for Sunday, `unix` is a timestamp's whole
/// seconds since 1970, and `seconds` is the length of a duration.
pub fn part(scalar: &Scalar, name: &str) -> Option<Value<'static>> {
    if let Scalar::Duration(duration) = scalar {
        return (name == "seconds").then(|| Value::Float(duration.as_secs_f64()));
    }
    let whole = datetime(scalar)?;
    let dated = !matches!(scalar, Scalar::Time(_));
    let timed = !matches!(scalar, Scalar::Date(_));
    let part = match name {
        "year" if dated => i64::from(whole.year()),
        "month" if dated => i64::from(whole.month()),
        "day" if dated => i64::from(whole.day()),
        "weekday" if dated => i64::from(whole.weekday().to_monday_one_offset()),
        "hour" if timed => i64::from(whole.hour()),
        "minute" if timed => i64::from(whole.minute()),
        "second" if timed => i64::from(whole.second()),
        "unix" => match scalar {
            Scalar::Timestamp(timestamp) => timestamp.as_second(),
            _ => return None,
        },
        _ => return None,
    };
    Some(Value::Int(part))
}

/// Where a temporal is on a line of seconds, or how long a duration is, for a window
/// frame that measures a distance. `None` for any other scalar.
pub fn seconds(scalar: &Scalar) -> Option<f64> {
    match scalar {
        Scalar::Duration(duration) => Some(duration.as_secs_f64()),
        Scalar::Timestamp(timestamp) => Some(timestamp.as_duration().as_secs_f64()),
        other => {
            let since = datetime(other)?.duration_since(midnight(Date::constant(1970, 1, 1)));
            Some(since.as_secs_f64())
        }
    }
}

fn scaled(duration: SignedDuration, by: &Value<'_>, divide: bool) -> Result<SignedDuration> {
    let nanos = duration.as_nanos();
    let limit = i128::from(i64::MAX) * 1_000_000_000;
    let result = match (by, divide) {
        (Value::Int(0), true) => bail!("cannot divide a duration by zero"),
        (Value::Int(by), true) => Some(nanos / i128::from(*by)),
        (Value::Int(by), false) => nanos.checked_mul(i128::from(*by)),
        (by, _) => {
            let by = match by {
                Value::Float(by) => *by,
                Value::Scalar(Scalar::Int128(by)) => *by as f64,
                Value::Scalar(Scalar::Decimal(by)) => by.to_f64().unwrap_or(f64::NAN),
                other => bail!("cannot scale a duration by \"{}\" ({})", other.text(), other.kind()),
            };
            let result = if divide { nanos as f64 / by } else { nanos as f64 * by };
            result.is_finite().then_some(result as i128)
        }
    };
    match result {
        Some(nanos) if nanos.abs() < limit => Ok(SignedDuration::from_nanos_i128(nanos)),
        _ => bail!("the duration is too long"),
    }
}

/// `a op b` where one is a temporal or a duration and both are inferred, or `None` if
/// neither is. Two temporals of a kind subtract to a duration. A temporal takes `+` and
/// `-` with a duration, where a time of day wraps at midnight. Durations add and
/// subtract, are scaled by a number, and divide to a float.
pub fn arithmetic(op: Op, a: &Value<'_>, b: &Value<'_>) -> Result<Option<Value<'static>>> {
    let temporal = |value: &Value<'_>| {
        matches!(
            value,
            Value::Scalar(
                Scalar::Timestamp(_) | Scalar::DateTime(_) | Scalar::Date(_) | Scalar::Time(_) | Scalar::Duration(_)
            )
        )
    };
    if !temporal(a) && !temporal(b) {
        return Ok(None);
    }
    let shifted = |of: &Scalar, by: SignedDuration| -> Result<Scalar> {
        Ok(match of {
            Scalar::Timestamp(timestamp) => Scalar::Timestamp(timestamp.checked_add(by)?),
            Scalar::DateTime(datetime) => Scalar::DateTime(datetime.checked_add(by)?),
            Scalar::Date(date) => Scalar::Date(date.checked_add(by)?),
            Scalar::Time(time) => Scalar::Time(time.wrapping_add(by)),
            _ => unreachable!("only a temporal is shifted"),
        })
    };
    let scalar = match (op, a, b) {
        (Op::Sub, Value::Scalar(Scalar::Timestamp(a)), Value::Scalar(Scalar::Timestamp(b))) => {
            Scalar::Duration(a.duration_since(*b))
        }
        (Op::Sub, Value::Scalar(Scalar::DateTime(a)), Value::Scalar(Scalar::DateTime(b))) => {
            Scalar::Duration(a.duration_since(*b))
        }
        (Op::Sub, Value::Scalar(Scalar::Date(a)), Value::Scalar(Scalar::Date(b))) => {
            Scalar::Duration(a.duration_since(*b))
        }
        (Op::Sub, Value::Scalar(Scalar::Time(a)), Value::Scalar(Scalar::Time(b))) => {
            Scalar::Duration(a.duration_since(*b))
        }
        (Op::Add | Op::Sub, Value::Scalar(Scalar::Duration(a)), Value::Scalar(Scalar::Duration(b))) => {
            let result = if op == Op::Add {
                a.checked_add(*b)
            } else {
                a.checked_sub(*b)
            };
            Scalar::Duration(result.ok_or_else(|| anyhow!("the duration is too long"))?)
        }
        (Op::Div, Value::Scalar(Scalar::Duration(a)), Value::Scalar(Scalar::Duration(b))) => {
            if b.is_zero() {
                bail!("cannot divide a duration by zero");
            }
            return Ok(Some(Value::Float(a.as_secs_f64() / b.as_secs_f64())));
        }
        (Op::Add, Value::Scalar(Scalar::Duration(by)), Value::Scalar(of)) if temporal(b) => shifted(of, *by)?,
        (Op::Add, Value::Scalar(of), Value::Scalar(Scalar::Duration(by))) => shifted(of, *by)?,
        (Op::Sub, Value::Scalar(of), Value::Scalar(Scalar::Duration(by))) => {
            shifted(of, by.checked_neg().unwrap_or(*by))?
        }
        (Op::Mul | Op::Div, Value::Scalar(Scalar::Duration(duration)), by) => {
            Scalar::Duration(scaled(*duration, by, op == Op::Div)?)
        }
        (Op::Mul, by, Value::Scalar(Scalar::Duration(duration))) => Scalar::Duration(scaled(*duration, by, false)?),
        _ => bail!(
            "cannot work out {} ({}) {} {} ({})",
            a.text(),
            a.kind(),
            op.symbol(),
            b.text(),
            b.kind()
        ),
    };
    Ok(Some(Value::Scalar(scalar)))
}

/// The functions that make a duration of a number, e.g. `days(7)`, with the seconds in
/// one of each.
pub const UNITS: [(&str, f64); 4] = [
    ("seconds", 1.0),
    ("minutes", 60.0),
    ("hours", 3600.0),
    ("days", 86400.0),
];

/// Orders two temporals of a kind or two durations. `None` for any other pair.
pub fn compare(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    Some(match (a, b) {
        (Scalar::Timestamp(a), Scalar::Timestamp(b)) => a.cmp(b),
        (Scalar::DateTime(a), Scalar::DateTime(b)) => a.cmp(b),
        (Scalar::Date(a), Scalar::Date(b)) => a.cmp(b),
        (Scalar::Time(a), Scalar::Time(b)) => a.cmp(b),
        (Scalar::Duration(a), Scalar::Duration(b)) => a.cmp(b),
        _ => return None,
    })
}

/// The start of the bucket of length `size` that `value` falls in, where buckets are
/// counted from 1970, e.g. `12:07:30` in buckets of 5 minutes gives `12:05:00`. `value`
/// is a timestamp, a datetime or a date, or anything that converts to a timestamp, and
/// `size` is a duration or a number of seconds.
pub fn bucket(value: &Value<'_>, size: &Value<'_>) -> Result<Value<'static>> {
    let size = match size {
        Value::Scalar(size) => Some(size.clone()),
        size => convert(Kind::Duration, size)?,
    };
    let size = match size {
        Some(Scalar::Duration(size)) if size.as_nanos() > 0 => size.as_nanos(),
        _ => bail!("bucket: the size must be a duration longer than nothing, e.g. minutes(5)"),
    };
    let floor = |timestamp: Timestamp| -> Result<Timestamp> {
        Ok(Timestamp::from_nanosecond(
            timestamp.as_nanosecond().div_euclid(size) * size,
        )?)
    };
    let scalar = match value {
        Value::Null => return Ok(Value::Null),
        Value::Scalar(Scalar::Timestamp(timestamp)) => Scalar::Timestamp(floor(*timestamp)?),
        Value::Scalar(Scalar::DateTime(datetime)) => Scalar::DateTime(utc(floor(instant(*datetime)?)?)),
        Value::Scalar(Scalar::Date(date)) => Scalar::Date(utc(floor(instant(midnight(*date))?)?).date()),
        other => match convert(Kind::Timestamp, other)? {
            Some(Scalar::Timestamp(timestamp)) => Scalar::Timestamp(floor(timestamp)?),
            _ => bail!("bucket: \"{}\" is not a timestamp, a datetime or a date", other.text()),
        },
    };
    Ok(Value::Scalar(scalar))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    fn text(text: &str) -> Value<'_> {
        Value::Text(Cow::Borrowed(text))
    }

    fn made(kind: Kind, from: &str) -> Value<'static> {
        Value::Scalar(convert(kind, &text(from)).unwrap().unwrap())
    }

    #[test]
    fn reads_iso_text_and_writes_it_back() {
        for (kind, from, written) in [
            (Kind::Timestamp, "2024-03-01T12:00:00Z", "2024-03-01T12:00:00Z"),
            (Kind::Timestamp, "2024-03-01T12:00:00+02:00", "2024-03-01T10:00:00Z"),
            (Kind::Timestamp, "2024-03-01 12:00:00", "2024-03-01T12:00:00Z"),
            (Kind::DateTime, "2024-03-01 12:00:00.5", "2024-03-01T12:00:00.5"),
            (Kind::Date, "2024-03-01", "2024-03-01"),
            (Kind::Time, "12:30", "12:30:00"),
            (Kind::Duration, "1h 30m", "1h 30m"),
            (Kind::Duration, "PT90S", "1m 30s"),
        ] {
            assert_eq!(made(kind, from).text(), written, "{from}");
        }
        assert!(convert(Kind::Date, &text("01/03/2024")).unwrap().is_none());
        assert_eq!(
            Value::Scalar(convert(Kind::Timestamp, &Value::Int(86400)).unwrap().unwrap()).text(),
            "1970-01-02T00:00:00Z"
        );
    }

    #[test]
    fn reads_text_in_a_given_format() {
        let read = parse(
            Kind::Timestamp,
            "10/Oct/2000:13:55:36 -0700",
            "%d/%b/%Y:%H:%M:%S %z",
            None,
        )
        .unwrap();
        assert_eq!(read.to_string(), "2000-10-10T20:55:36Z");
        assert_eq!(
            parse(Kind::Date, "01/03/2024", "%d/%m/%Y", None).unwrap().to_string(),
            "2024-03-01"
        );
        assert!(parse(Kind::Date, "2024-03-01", "%d/%m/%Y", None).is_err());
    }

    #[test]
    fn temporals_and_durations_take_arithmetic() {
        let work = |op, a: &Value, b: &Value| arithmetic(op, a, b).map(|value| value.unwrap().text().into_owned());
        let start = made(Kind::Timestamp, "2024-03-01T12:00:00Z");
        let end = made(Kind::Timestamp, "2024-03-01T13:30:00Z");
        let hour = made(Kind::Duration, "1h");
        assert_eq!(work(Op::Sub, &end, &start).unwrap(), "1h 30m");
        assert_eq!(work(Op::Add, &start, &hour).unwrap(), "2024-03-01T13:00:00Z");
        assert_eq!(
            work(
                Op::Sub,
                &made(Kind::Date, "2024-03-01"),
                &made(Kind::Date, "2024-02-28")
            )
            .unwrap(),
            "48h"
        );
        assert_eq!(work(Op::Add, &made(Kind::Time, "23:30"), &hour).unwrap(), "00:30:00");
        assert_eq!(work(Op::Mul, &hour, &Value::Float(1.5)).unwrap(), "1h 30m");
        assert_eq!(work(Op::Div, &hour, &made(Kind::Duration, "15m")).unwrap(), "4");
        assert!(work(Op::Add, &start, &end).is_err());
        assert!(work(Op::Sub, &start, &made(Kind::Date, "2024-03-01")).is_err());
    }

    #[test]
    fn bucket_gives_the_start_of_a_span() {
        let five = made(Kind::Duration, "5m");
        let at = |from: &str, size: &Value| bucket(&text(from), size).unwrap().text().into_owned();
        assert_eq!(at("2024-03-01T12:07:30Z", &five), "2024-03-01T12:05:00Z");
        assert_eq!(at("1969-12-31T23:59:00Z", &five), "1969-12-31T23:55:00Z");
        assert_eq!(at("2024-03-01T12:07:30Z", &Value::Int(86400)), "2024-03-01T00:00:00Z");
        assert_eq!(
            bucket(&made(Kind::Date, "2024-03-06"), &made(Kind::Duration, "168h"))
                .unwrap()
                .text(),
            "2024-02-29"
        );
        assert!(bucket(&text("ann"), &five).is_err());
    }

    #[test]
    fn a_zone_says_what_the_clock_reads() {
        let london = |kind, value: &Value| convert_in(kind, value, "Europe/London").unwrap().unwrap().to_string();
        let summer = made(Kind::Timestamp, "2024-07-01T12:00:00Z");
        assert_eq!(london(Kind::DateTime, &summer), "2024-07-01T13:00:00");
        assert_eq!(
            london(Kind::Time, &made(Kind::Timestamp, "2024-01-01T12:00:00Z")),
            "12:00:00"
        );
        assert_eq!(
            london(Kind::Date, &made(Kind::Timestamp, "2024-06-30T23:30:00Z")),
            "2024-07-01"
        );
        assert_eq!(
            london(Kind::Timestamp, &text("2024-07-01 13:00:00")),
            "2024-07-01T12:00:00Z"
        );
        assert_eq!(
            london(Kind::Timestamp, &text("2024-07-01T13:00:00+02:00")),
            "2024-07-01T11:00:00Z"
        );
        assert_eq!(
            london(Kind::Timestamp, &text("2024-03-31 01:30:00")),
            "2024-03-31T01:30:00Z"
        );
        assert_eq!(
            london(Kind::Timestamp, &text("2024-10-27 01:30:00")),
            "2024-10-27T00:30:00Z"
        );
        assert_eq!(
            format(
                &match &summer {
                    Value::Scalar(scalar) => scalar.clone(),
                    _ => unreachable!(),
                },
                "%H:%M %Z",
                Some("Europe/London")
            )
            .unwrap()
            .unwrap(),
            "13:00 BST"
        );
        assert!(convert_in(Kind::Date, &summer, "Europe/Londn").is_err());
        assert!(convert_in(Kind::Date, &text("2024-07-01"), "Europe/London").is_err());
    }
}

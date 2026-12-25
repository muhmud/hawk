//! The value kinds that Lua has no type of its own for.
//!
//! Glossary:
//!   scalar     a value of one of these kinds, e.g. the decimal `12.50`
//!   kind       which of them a scalar is, e.g. `Kind::Decimal`. A program names a kind
//!              with a global, e.g. `decimal`
//!   exact      an `Int`, an `Int128` or a `Decimal`: a number that arithmetic keeps
//!              exactly. A float that meets a scalar is read as the decimal it prints
//!              as, e.g. `1.1` and not `1.100000000000000088817841970012523`.
//!   convert    to make a scalar from a plain value, e.g. the text `10.0.0.0/8` into an
//!              `Ip`. Converting null gives null.

use std::cmp::Ordering;
use std::fmt;
use std::net::IpAddr;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive, Zero};

use crate::decimal::Decimal;
use crate::rows::{next, next_slice};
use crate::temporal;
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Int128,
    Decimal,
    Money,
    Uuid,
    Ip,
    Bytes,
    Timestamp,
    DateTime,
    Date,
    Time,
    Duration,
    /// A kind that a program defines, so it has no global and is not in `ALL`.
    Enum,
}

impl Kind {
    pub const ALL: [Kind; 11] = [
        Kind::Timestamp,
        Kind::DateTime,
        Kind::Date,
        Kind::Time,
        Kind::Duration,
        Kind::Int128,
        Kind::Decimal,
        Kind::Money,
        Kind::Uuid,
        Kind::Ip,
        Kind::Bytes,
    ];

    /// The name of the kind, which is also the name of its global in a program.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Int128 => "int128",
            Kind::Decimal => "decimal",
            Kind::Money => "money",
            Kind::Uuid => "uuid",
            Kind::Ip => "ip",
            Kind::Bytes => "bytes",
            Kind::Timestamp => "timestamp",
            Kind::DateTime => "datetime",
            Kind::Date => "date",
            Kind::Time => "time",
            Kind::Duration => "duration",
            Kind::Enum => "enum",
        }
    }

    /// Whether `order()` orders any two scalars of the kind. Two enums or two amounts of
    /// money may have no order, and numbers are also ordered against other kinds.
    ///
    /// NOTE: `store::plan` reads a range of such a field by its keys, so `codec::key()`
    /// must keep the order that `order()` gives.
    pub fn self_ordered(self) -> bool {
        matches!(
            self,
            Kind::Uuid
                | Kind::Ip
                | Kind::Bytes
                | Kind::Timestamp
                | Kind::DateTime
                | Kind::Date
                | Kind::Time
                | Kind::Duration
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Int128(i128),
    Decimal(Decimal),
    /// An amount in one currency. Amounts in different currencies cannot be added or
    /// ordered.
    /// With `Places` the amount is rounded to them when the money is made and after
    /// arithmetic. Of two amounts the result takes the `Places` with the larger count,
    /// and the first's if they are equal.
    Money(BigDecimal, Currency, Option<Places>),
    Uuid(u128),
    Ip(Ip),
    Bytes(Vec<u8>),
    Timestamp(jiff::Timestamp),
    DateTime(jiff::civil::DateTime),
    Date(jiff::civil::Date),
    Time(jiff::civil::Time),
    Duration(jiff::SignedDuration),
    /// One of a list of labels, by its place in the list, e.g. `medium` of `low`,
    /// `medium`, `high`. It orders by that place, against another of the same list or
    /// against the text of a label.
    Enum(Arc<Vec<String>>, usize),
}

/// How many decimal places money keeps, and how an amount between two of them is
/// rounded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Places {
    pub count: u8,
    mode: RoundingMode,
}

/// The rounding mode a program names. `half_up` is half away from zero and `half_even`
/// is banker's rounding. `up` and `down` are away from and towards zero.
fn rounding(mode: &str) -> Result<RoundingMode> {
    Ok(match mode {
        "half_up" => RoundingMode::HalfUp,
        "half_even" => RoundingMode::HalfEven,
        "half_down" => RoundingMode::HalfDown,
        "up" => RoundingMode::Up,
        "down" => RoundingMode::Down,
        "ceiling" => RoundingMode::Ceiling,
        "floor" => RoundingMode::Floor,
        other => bail!("\"{other}\" is not a rounding mode: half_up, half_even, half_down, up, down, ceiling or floor"),
    })
}

/// An ISO 4217 code in upper case, e.g. `EUR`. Any three letters are accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Currency([u8; 3]);

impl Currency {
    pub fn new(code: &str) -> Result<Self> {
        match <[u8; 3]>::try_from(code.as_bytes()) {
            Ok(code) if code.iter().all(u8::is_ascii_alphabetic) => {
                Ok(Currency(code.map(|letter| letter.to_ascii_uppercase())))
            }
            _ => bail!("\"{code}\" is not a currency code of three letters, e.g. EUR"),
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|letter| write!(formatter, "{}", *letter as char))
    }
}

/// An IPv4 or IPv6 address, or with a prefix a network, e.g. `10.0.0.0/8`. IPv4 orders
/// before IPv6, and an address before a network that starts at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ip {
    addr: IpAddr,
    prefix: Option<u8>,
}

impl Ip {
    fn parse(text: &str) -> Option<Ip> {
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().ok()?)),
            None => (text, None),
        };
        let addr = IpAddr::from_str(addr).ok()?;
        let fits = prefix.is_none_or(|prefix| u32::from(prefix) <= Ip::width(&addr));
        fits.then_some(Ip { addr, prefix })
    }

    fn width(addr: &IpAddr) -> u32 {
        match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }

    fn bits(&self) -> u128 {
        match self.addr {
            IpAddr::V4(addr) => u128::from(u32::from(addr)),
            IpAddr::V6(addr) => u128::from(addr),
        }
    }

    pub fn addr(&self) -> IpAddr {
        self.addr
    }

    pub fn prefix(&self) -> Option<u8> {
        self.prefix
    }

    /// Whether the address is in `network`. An address is only in a network of its own
    /// version, and a `network` without a prefix holds just its own address.
    pub fn within(&self, network: &Ip) -> bool {
        let width = Ip::width(&self.addr);
        if width != Ip::width(&network.addr) {
            return false;
        }
        match width - network.prefix.map_or(width, u32::from) {
            host if host >= 128 => true,
            host => (self.bits() ^ network.bits()) >> host == 0,
        }
    }
}

impl fmt::Display for Scalar {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::Int128(value) => write!(formatter, "{value}"),
            Scalar::Decimal(value) => write!(formatter, "{value}"),
            Scalar::Money(amount, currency, _) => write!(formatter, "{} {currency}", amount.to_plain_string()),
            Scalar::Uuid(value) => {
                let hex = format!("{value:032x}");
                write!(
                    formatter,
                    "{}-{}-{}-{}-{}",
                    &hex[..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..]
                )
            }
            Scalar::Ip(Ip { addr, prefix: None }) => write!(formatter, "{addr}"),
            Scalar::Ip(Ip {
                addr,
                prefix: Some(prefix),
            }) => write!(formatter, "{addr}/{prefix}"),
            Scalar::Bytes(bytes) => bytes.iter().try_for_each(|byte| write!(formatter, "{byte:02x}")),
            Scalar::Timestamp(timestamp) => write!(formatter, "{timestamp}"),
            Scalar::DateTime(datetime) => write!(formatter, "{datetime}"),
            Scalar::Date(date) => write!(formatter, "{date}"),
            Scalar::Time(time) => write!(formatter, "{time}"),
            Scalar::Duration(duration) => write!(formatter, "{duration:#}"),
            Scalar::Enum(labels, place) => write!(formatter, "{}", labels[*place]),
        }
    }
}

impl Scalar {
    pub fn kind(&self) -> Kind {
        match self {
            Scalar::Int128(_) => Kind::Int128,
            Scalar::Decimal(_) => Kind::Decimal,
            Scalar::Money(..) => Kind::Money,
            Scalar::Uuid(_) => Kind::Uuid,
            Scalar::Ip(_) => Kind::Ip,
            Scalar::Bytes(_) => Kind::Bytes,
            Scalar::Timestamp(_) => Kind::Timestamp,
            Scalar::DateTime(_) => Kind::DateTime,
            Scalar::Date(_) => Kind::Date,
            Scalar::Time(_) => Kind::Time,
            Scalar::Duration(_) => Kind::Duration,
            Scalar::Enum(..) => Kind::Enum,
        }
    }

    /// Text that is the same for scalars that are equal, e.g. `1.5` for the decimals
    /// `1.5` and `1.50`, which `to_string()` keeps apart.
    pub fn canonical(&self) -> String {
        match self {
            Scalar::Decimal(value) => value.canonical(),
            Scalar::Money(amount, currency, _) => format!("{} {currency}", amount.normalized().to_plain_string()),
            other => other.to_string(),
        }
    }
}

/// The label lists of the enum values a `rows::Rows` holds, which a held enum names by
/// its place here. A list is found by its address, as every value of one enum shares it.
#[derive(Clone, Default)]
pub struct Labels(Vec<Arc<Vec<String>>>);

impl Labels {
    /// Labels whose lists are `lists`, numbered in order.
    pub fn of(lists: Vec<Vec<String>>) -> Labels {
        Labels(lists.into_iter().map(Arc::new).collect())
    }

    /// The lists, in the order their numbers give.
    pub fn lists(&self) -> impl Iterator<Item = &[String]> {
        self.0.iter().map(|list| list.as_slice())
    }

    fn number(&mut self, labels: &Arc<Vec<String>>) -> u32 {
        let place = match self.0.iter().position(|known| Arc::ptr_eq(known, labels)) {
            Some(place) => place,
            None => {
                self.0.push(labels.clone());
                self.0.len() - 1
            }
        };
        place as u32
    }
}

/// The byte that tells the kind of an encoded scalar; see `Scalar::encode()`.
#[repr(u8)]
enum Tag {
    Int128,
    SmallDecimal,
    BigDecimal,
    Money,
    Uuid,
    Ip4,
    Ip6,
    Bytes,
    Timestamp,
    DateTime,
    Date,
    Time,
    Duration,
    Enum,
}

const MODES: [RoundingMode; 7] = [
    RoundingMode::Up,
    RoundingMode::Down,
    RoundingMode::Ceiling,
    RoundingMode::Floor,
    RoundingMode::HalfUp,
    RoundingMode::HalfDown,
    RoundingMode::HalfEven,
];

fn put_big(out: &mut Vec<u8>, big: &BigDecimal) {
    let (mantissa, scale) = big.as_bigint_and_exponent();
    let bytes = mantissa.to_signed_bytes_le();
    out.extend_from_slice(&scale.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&bytes);
}

/// A `BigDecimal` that `put_big()` wrote, as `rows::read()` takes bytes. With
/// `CHECKED`, `None` if its scale is past `decimal::BIG_SCALE`.
fn next_big<const CHECKED: bool>(input: &mut &[u8]) -> Option<BigDecimal> {
    let scale = i64::from_le_bytes(next::<CHECKED, 8>(input)?);
    if CHECKED && scale.unsigned_abs() > crate::decimal::BIG_SCALE as u64 {
        return None;
    }
    let length = u32::from_le_bytes(next::<CHECKED, 4>(input)?) as usize;
    let mantissa = bigdecimal::num_bigint::BigInt::from_signed_bytes_le(next_slice::<CHECKED>(input, length)?);
    Some(BigDecimal::new(mantissa, scale))
}

impl Scalar {
    /// Writes the scalar to `out` as bytes that `decode()` reads back to the same
    /// scalar. An enum's labels are put in `labels`, and the bytes hold their place.
    ///
    /// NOTE: stores and Parquet marks hold these bytes; see `store::codec` and
    /// `parquet::MARKS_VERSION`.
    pub fn encode(&self, out: &mut Vec<u8>, labels: &mut Labels) {
        match self {
            Scalar::Int128(value) => {
                out.push(Tag::Int128 as u8);
                out.extend_from_slice(&value.to_le_bytes());
            }
            Scalar::Decimal(Decimal::Small(small)) => {
                out.push(Tag::SmallDecimal as u8);
                out.extend_from_slice(&small.mantissa().to_le_bytes());
                out.push(small.scale());
            }
            Scalar::Decimal(Decimal::Big(big)) => {
                out.push(Tag::BigDecimal as u8);
                put_big(out, big);
            }
            Scalar::Money(amount, currency, places) => {
                out.push(Tag::Money as u8);
                put_big(out, amount);
                out.extend_from_slice(&currency.0);
                match places {
                    None => out.push(0),
                    Some(places) => {
                        let mode = MODES.iter().position(|mode| *mode == places.mode).unwrap_or(0);
                        out.extend_from_slice(&[1, places.count, mode as u8]);
                    }
                }
            }
            Scalar::Uuid(value) => {
                out.push(Tag::Uuid as u8);
                out.extend_from_slice(&value.to_le_bytes());
            }
            Scalar::Ip(ip) => {
                match ip.addr {
                    IpAddr::V4(addr) => {
                        out.push(Tag::Ip4 as u8);
                        out.extend_from_slice(&addr.octets());
                    }
                    IpAddr::V6(addr) => {
                        out.push(Tag::Ip6 as u8);
                        out.extend_from_slice(&addr.octets());
                    }
                }
                match ip.prefix {
                    None => out.push(0),
                    Some(prefix) => out.extend_from_slice(&[1, prefix]),
                }
            }
            Scalar::Bytes(bytes) => {
                out.push(Tag::Bytes as u8);
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Scalar::Timestamp(time) => {
                out.push(Tag::Timestamp as u8);
                out.extend_from_slice(&time.as_nanosecond().to_le_bytes());
            }
            Scalar::DateTime(time) => {
                out.push(Tag::DateTime as u8);
                put_date(out, time.date());
                put_time(out, time.time());
            }
            Scalar::Date(date) => {
                out.push(Tag::Date as u8);
                put_date(out, *date);
            }
            Scalar::Time(time) => {
                out.push(Tag::Time as u8);
                put_time(out, *time);
            }
            Scalar::Duration(duration) => {
                out.push(Tag::Duration as u8);
                out.extend_from_slice(&duration.as_secs().to_le_bytes());
                out.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
            }
            Scalar::Enum(names, place) => {
                out.push(Tag::Enum as u8);
                out.extend_from_slice(&labels.number(names).to_le_bytes());
                out.extend_from_slice(&(*place as u32).to_le_bytes());
            }
        }
    }

    /// Reads a scalar that `encode()` wrote in this process at the start of `input`,
    /// and moves `input` past it.
    pub fn decode(input: &mut &[u8], labels: &Labels) -> Scalar {
        Scalar::read::<false>(input, labels).expect("bytes that encode() wrote")
    }

    /// Reads a scalar at the start of `input`, and moves `input` past it, as
    /// `rows::read()` reads values. Bytes that are not a scalar `encode()` writes give
    /// `None`.
    pub fn read<const CHECKED: bool>(input: &mut &[u8], labels: &Labels) -> Option<Scalar> {
        let [tag] = next::<CHECKED, 1>(input)?;
        Some(match tag {
            tag if tag == Tag::Int128 as u8 => Scalar::Int128(i128::from_le_bytes(next::<CHECKED, 16>(input)?)),
            tag if tag == Tag::SmallDecimal as u8 => {
                let mantissa = i64::from_le_bytes(next::<CHECKED, 8>(input)?);
                let [scale] = next::<CHECKED, 1>(input)?;
                Scalar::Decimal(Decimal::Small(crate::decimal::Small::new(mantissa, scale)?))
            }
            tag if tag == Tag::BigDecimal as u8 => Scalar::Decimal(Decimal::from(next_big::<CHECKED>(input)?)),
            tag if tag == Tag::Money as u8 => {
                let amount = next_big::<CHECKED>(input)?;
                let currency: [u8; 3] = next::<CHECKED, 3>(input)?;
                if !currency.iter().all(u8::is_ascii_uppercase) {
                    return None;
                }
                let places = match next::<CHECKED, 1>(input)? {
                    [0] => None,
                    _ => {
                        let [count, mode] = next::<CHECKED, 2>(input)?;
                        Some(Places {
                            count,
                            mode: *MODES.get(usize::from(mode))?,
                        })
                    }
                };
                Scalar::Money(amount, Currency(currency), places)
            }
            tag if tag == Tag::Uuid as u8 => Scalar::Uuid(u128::from_le_bytes(next::<CHECKED, 16>(input)?)),
            tag if tag == Tag::Ip4 as u8 || tag == Tag::Ip6 as u8 => {
                let (addr, most) = match tag == Tag::Ip4 as u8 {
                    true => (IpAddr::from(next::<CHECKED, 4>(input)?), 32),
                    false => (IpAddr::from(next::<CHECKED, 16>(input)?), 128),
                };
                let prefix = match next::<CHECKED, 1>(input)? {
                    [0] => None,
                    _ => {
                        let [prefix] = next::<CHECKED, 1>(input)?;
                        (prefix <= most).then_some(prefix)?;
                        Some(prefix)
                    }
                };
                Scalar::Ip(Ip { addr, prefix })
            }
            tag if tag == Tag::Bytes as u8 => {
                let length = u32::from_le_bytes(next::<CHECKED, 4>(input)?) as usize;
                Scalar::Bytes(next_slice::<CHECKED>(input, length)?.to_vec())
            }
            tag if tag == Tag::Timestamp as u8 => Scalar::Timestamp(
                jiff::Timestamp::from_nanosecond(i128::from_le_bytes(next::<CHECKED, 16>(input)?)).ok()?,
            ),
            tag if tag == Tag::DateTime as u8 => {
                let date = next_date::<CHECKED>(input)?;
                Scalar::DateTime(date.to_datetime(next_time::<CHECKED>(input)?))
            }
            tag if tag == Tag::Date as u8 => Scalar::Date(next_date::<CHECKED>(input)?),
            tag if tag == Tag::Time as u8 => Scalar::Time(next_time::<CHECKED>(input)?),
            tag if tag == Tag::Duration as u8 => {
                let seconds = i64::from_le_bytes(next::<CHECKED, 8>(input)?);
                let nanos = i32::from_le_bytes(next::<CHECKED, 4>(input)?);
                if nanos.unsigned_abs() >= 1_000_000_000 {
                    return None;
                }
                Scalar::Duration(jiff::SignedDuration::new(seconds, nanos))
            }
            tag if tag == Tag::Enum as u8 => {
                let names = labels.0.get(u32::from_le_bytes(next::<CHECKED, 4>(input)?) as usize)?;
                let place = u32::from_le_bytes(next::<CHECKED, 4>(input)?) as usize;
                (place < names.len()).then_some(())?;
                Scalar::Enum(names.clone(), place)
            }
            _ => return None,
        })
    }
}

fn put_date(out: &mut Vec<u8>, date: jiff::civil::Date) {
    out.extend_from_slice(&date.year().to_le_bytes());
    out.extend_from_slice(&[date.month() as u8, date.day() as u8]);
}

fn next_date<const CHECKED: bool>(input: &mut &[u8]) -> Option<jiff::civil::Date> {
    let year = i16::from_le_bytes(next::<CHECKED, 2>(input)?);
    let [month, day] = next::<CHECKED, 2>(input)?;
    jiff::civil::Date::new(year, month as i8, day as i8).ok()
}

fn put_time(out: &mut Vec<u8>, time: jiff::civil::Time) {
    out.extend_from_slice(&[time.hour() as u8, time.minute() as u8, time.second() as u8]);
    out.extend_from_slice(&time.subsec_nanosecond().to_le_bytes());
}

fn next_time<const CHECKED: bool>(input: &mut &[u8]) -> Option<jiff::civil::Time> {
    let [hour, minute, second] = next::<CHECKED, 3>(input)?;
    let nanos = i32::from_le_bytes(next::<CHECKED, 4>(input)?);
    jiff::civil::Time::new(hour as i8, minute as i8, second as i8, nanos).ok()
}

/// A float as the decimal it prints as.
pub fn decimal_of(float: f64) -> Result<BigDecimal> {
    BigDecimal::from_str(&float.to_string()).map_err(|_| anyhow!("{float} has no decimal form"))
}

fn uuid_of(text: &str) -> Option<u128> {
    let hyphens = [8, 13, 18, 23];
    let plain = text.len() == 32;
    let hyphenated = text.len() == 36 && hyphens.iter().all(|place| text.as_bytes()[*place] == b'-');
    if !plain && !hyphenated {
        return None;
    }
    let digits: String = text.chars().filter(|letter| *letter != '-').collect();
    let hex = digits.len() == 32 && digits.bytes().all(|digit| digit.is_ascii_hexdigit());
    hex.then(|| u128::from_str_radix(&digits, 16).ok()).flatten()
}

fn money_of(text: &str) -> Option<(BigDecimal, Currency)> {
    let mut parts = text.split_whitespace();
    let (amount, currency) = (parts.next()?, parts.next()?);
    let amount = BigDecimal::from_str(amount).ok()?;
    parts
        .next()
        .is_none()
        .then(|| Currency::new(currency).ok())
        .flatten()
        .map(|currency| (amount, currency))
}

/// Converts `value` to `kind`. Text is read in the form the kind is written in, e.g.
/// `12.50 EUR` for money, apart from bytes, which are the bytes of the text.
pub fn convert(kind: Kind, value: &Value<'_>) -> Result<Value<'static>> {
    let invalid = || anyhow!("\"{}\" is not {} {}", value.text(), article(kind), kind.name());
    let scalar = match (kind, value) {
        (_, Value::Null) => return Ok(Value::Null),
        (_, Value::Scalar(scalar)) if scalar.kind() == kind => scalar.clone(),
        (Kind::Int128, Value::Int(value)) => Scalar::Int128(i128::from(*value)),
        (Kind::Int128, Value::Str(text) | Value::Text(text)) => {
            Scalar::Int128(text.trim().parse().map_err(|_| invalid())?)
        }
        (Kind::Decimal, Value::Int(value)) => Scalar::Decimal(Decimal::from(*value)),
        (Kind::Decimal, Value::Float(value)) => Scalar::Decimal(decimal_of(*value)?.into()),
        (Kind::Decimal, Value::Scalar(Scalar::Int128(value))) => Scalar::Decimal(Decimal::fit(*value, 0)),
        (Kind::Decimal, Value::Scalar(Scalar::Money(amount, ..))) => Scalar::Decimal(amount.clone().into()),
        (Kind::Decimal, Value::Str(text) | Value::Text(text)) => {
            Scalar::Decimal(Decimal::from_str(text.trim()).map_err(|_| invalid())?)
        }
        (Kind::Money, Value::Str(text) | Value::Text(text)) => {
            let (amount, currency) = money_of(text).ok_or_else(invalid)?;
            Scalar::Money(amount, currency, None)
        }
        (Kind::Uuid, Value::Str(text) | Value::Text(text)) => Scalar::Uuid(uuid_of(text.trim()).ok_or_else(invalid)?),
        (Kind::Ip, Value::Str(text) | Value::Text(text)) => Scalar::Ip(Ip::parse(text.trim()).ok_or_else(invalid)?),
        (Kind::Bytes, Value::Str(text) | Value::Text(text)) => Scalar::Bytes(text.as_bytes().to_vec()),
        _ => temporal::convert(kind, value)?.ok_or_else(invalid)?,
    };
    Ok(Value::Scalar(scalar))
}

/// Converts `value` to the enum of `labels`: the text of a label, or a value of that
/// enum already.
pub fn enumerate(labels: &Arc<Vec<String>>, value: &Value<'_>) -> Result<Value<'static>> {
    let place = match value {
        Value::Null => return Ok(Value::Null),
        Value::Scalar(Scalar::Enum(others, place)) if others == labels => Some(*place),
        other => labels.iter().position(|label| *label == other.text()),
    };
    match place {
        Some(place) => Ok(Value::Scalar(Scalar::Enum(labels.clone(), place))),
        None => bail!("\"{}\" is not one of {}", value.text(), labels.join(", ")),
    }
}

fn article(kind: Kind) -> &'static str {
    match kind {
        Kind::Int128 | Kind::Ip => "an",
        Kind::Bytes => "",
        _ => "a",
    }
}

/// Money of `amount`, which is anything that converts to a decimal, in `currency`. With
/// `places` it is rounded to them, by `mode` or half away from zero.
pub fn money(amount: &Value<'_>, currency: &str, places: Option<u8>, mode: Option<&str>) -> Result<Value<'static>> {
    let places = match (places, mode) {
        (Some(count), mode) => Some(Places {
            count,
            mode: mode.map_or(Ok(RoundingMode::HalfUp), rounding)?,
        }),
        (None, Some(_)) => bail!("money: a rounding mode needs a number of decimal places before it"),
        (None, None) => None,
    };
    match convert(Kind::Decimal, amount)? {
        Value::Scalar(Scalar::Decimal(amount)) => {
            Ok(Value::Scalar(priced(amount.big(), Currency::new(currency)?, places)))
        }
        _ => Ok(Value::Null),
    }
}

/// `value`, which must be inferred, rounded to `places` decimal places, or to a power of
/// ten for negative places, as `round()` in Lua. `mode` is one `rounding()` names. It
/// defaults to the mode of money's places, and otherwise to `half_up`. A value keeps
/// its kind, and null gives null.
///
/// A float rounds by the digits it prints as, so `2.675` to two places is `2.68`.
pub fn round(value: &Value<'_>, places: i64, mode: Option<&str>) -> Result<Value<'static>> {
    let named = mode.map(rounding).transpose()?;
    let mode = named.unwrap_or(RoundingMode::HalfUp);
    // Negative places leave a negative scale, e.g. 1.2E+3, which `with_scale(0)` writes out.
    let scaled = |amount: &BigDecimal, mode: RoundingMode| match places {
        0.. => amount.with_scale_round(places, mode),
        _ => amount.with_scale_round(places, mode).with_scale(0),
    };
    let round = |amount: &BigDecimal| scaled(amount, mode);
    Ok(match value {
        Value::Null => Value::Null,
        Value::Int(int) if places >= 0 => Value::Int(*int),
        Value::Int(int) => match round(&BigDecimal::from(*int)).to_i64() {
            Some(int) => Value::Int(int),
            None => bail!("round: {int} rounded to {places} places does not fit in an integer"),
        },
        Value::Float(float) if !float.is_finite() => Value::Float(*float),
        Value::Float(float) => {
            let amount = BigDecimal::from_str(&float.to_string())?;
            Value::Float(round(&amount).to_f64().unwrap_or(*float))
        }
        Value::Scalar(Scalar::Decimal(decimal)) => Value::Scalar(Scalar::Decimal(round(&decimal.big()).into())),
        Value::Scalar(Scalar::Money(amount, currency, kept)) => {
            let mode = named.or(kept.map(|kept| kept.mode)).unwrap_or(mode);
            Value::Scalar(Scalar::Money(scaled(amount, mode), *currency, *kept))
        }
        other => bail!("round: expected a number, not a {}", other.kind()),
    })
}

pub fn rounded(amount: &BigDecimal, places: u8) -> BigDecimal {
    amount.with_scale_round(i64::from(places), RoundingMode::HalfUp)
}

fn priced(amount: BigDecimal, currency: Currency, places: Option<Places>) -> Scalar {
    let amount = match places {
        Some(places) => amount.with_scale_round(i64::from(places.count), places.mode),
        None => amount,
    };
    Scalar::Money(amount, currency, places)
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let bits = chunk.iter().fold(0u32, |bits, byte| bits << 8 | u32::from(*byte)) << (8 * (3 - chunk.len()));
        for place in 0..4 {
            text.push(match place <= chunk.len() {
                true => LETTERS[(bits >> (18 - 6 * place) & 63) as usize] as char,
                false => '=',
            });
        }
    }
    text
}

/// The text of `value`, which must be inferred, in a form a program chooses. `places`
/// rounds a number or money to that many decimal places, and `style` is:
///   money   a pattern in which `%a` is the amount and `%c` the currency, e.g. `%c %a`
///   bytes   `hex`, `base64` or `text`, which needs the bytes to be UTF-8
///   uuid    `plain`, without hyphens, or `upper`
///   a date or time   a `strftime` pattern, e.g. `%Y-%m-%d`, where a timestamp is
///           written as the clock in `zone` reads
pub fn format(value: &Value<'_>, places: Option<u8>, style: Option<&str>, zone: Option<&str>) -> Result<String> {
    let unknown = || {
        anyhow!(
            "format: {} has no style \"{}\"",
            value.kind(),
            style.unwrap_or_default()
        )
    };
    let number = |amount: &BigDecimal| {
        places
            .map_or(amount.clone(), |places| rounded(amount, places))
            .to_plain_string()
    };
    Ok(match (value, style) {
        (Value::Scalar(Scalar::Money(amount, currency, _)), style) => style
            .unwrap_or("%a %c")
            .replace("%a", &number(amount))
            .replace("%c", &currency.to_string()),
        (Value::Scalar(Scalar::Bytes(bytes)), Some("base64")) => base64(bytes),
        (Value::Scalar(Scalar::Bytes(bytes)), Some("text")) => {
            String::from_utf8(bytes.clone()).map_err(|_| anyhow!("format: the bytes are not UTF-8 text"))?
        }
        (Value::Scalar(Scalar::Bytes(_)), Some("hex") | None) => value.text().into_owned(),
        (Value::Scalar(Scalar::Uuid(uuid)), Some("plain")) => format!("{uuid:032x}"),
        (Value::Scalar(Scalar::Uuid(_)), Some("upper")) => value.text().to_uppercase(),
        (Value::Scalar(scalar), Some(pattern)) => temporal::format(scalar, pattern, zone)?.ok_or_else(unknown)?,
        (_, Some(_)) => return Err(unknown()),
        (value, None) => match (Number::of(value)?, places) {
            (Some(number), Some(places)) => rounded(&number.decimal(), places).to_plain_string(),
            (None, Some(_)) => bail!("format: {} has no decimal places", value.kind()),
            (_, None) => value.text().into_owned(),
        },
    })
}

/// An `Int128` or a `Decimal` as the nearest float. `None` for any other value.
pub fn float(value: &Value<'_>) -> Option<f64> {
    match value {
        Value::Scalar(Scalar::Int128(value)) => Some(*value as f64),
        Value::Scalar(Scalar::Decimal(value)) => value.to_f64(),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
}

impl Op {
    pub fn symbol(self) -> &'static str {
        match self {
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Div => "/",
        }
    }
}

/// A number that takes part in arithmetic with a scalar.
enum Number {
    Int(i128),
    Decimal(BigDecimal),
}

impl Number {
    /// `value`, which must be inferred, if it is a number.
    fn of(value: &Value<'_>) -> Result<Option<Number>> {
        Ok(Some(match value {
            Value::Int(value) => Number::Int(i128::from(*value)),
            Value::Float(value) => Number::Decimal(decimal_of(*value)?),
            Value::Scalar(Scalar::Int128(value)) => Number::Int(*value),
            Value::Scalar(Scalar::Decimal(value)) => Number::Decimal(value.big()),
            _ => return Ok(None),
        }))
    }

    fn decimal(self) -> BigDecimal {
        match self {
            Number::Int(value) => BigDecimal::from(value),
            Number::Decimal(value) => value,
        }
    }
}

/// What the operators `//`, `%` and `^` give for two numbers of which at least one is
/// an `Int128` or a `Decimal`.
#[derive(Clone, Copy, PartialEq)]
pub enum Whole {
    /// `a // b`: `a / b` rounded down to a whole number.
    Quotient,
    /// `a % b`: what is left of `a` after `a // b` times `b`, which has the sign of `b`.
    Remainder,
    /// `a ^ b`. It is exact for a whole `b` from 0 to `EXACT_POWER`, and otherwise a float.
    Power,
}

/// The largest power that `Whole::Power` works out exactly.
const EXACT_POWER: i64 = 1000;

pub fn whole(op: Whole, a: &Value<'_>, b: &Value<'_>) -> Result<Value<'static>> {
    let symbol = match op {
        Whole::Quotient => "//",
        Whole::Remainder => "%",
        Whole::Power => "^",
    };
    let (Some(x), Some(y)) = (Number::of(a)?, Number::of(b)?) else {
        bail!(
            "cannot work out {} ({}) {symbol} {} ({})",
            a.text(),
            a.kind(),
            b.text(),
            b.kind()
        );
    };
    let (x, y) = (x.decimal(), y.decimal());
    if op == Whole::Power {
        return Ok(
            match y
                .to_i64()
                .filter(|power| y.is_integer() && (0..=EXACT_POWER).contains(power))
            {
                Some(power) => Value::Scalar(Scalar::Decimal(
                    (0..power).fold(BigDecimal::from(1), |result, _| result * &x).into(),
                )),
                None => Value::Float(x.to_f64().unwrap_or(f64::NAN).powf(y.to_f64().unwrap_or(f64::NAN))),
            },
        );
    }
    if y.is_zero() {
        bail!("cannot work out {} {symbol} 0", x.to_plain_string());
    }
    let quotient = (&x / &y).with_scale_round(0, RoundingMode::Floor);
    let result = match op {
        Whole::Quotient => quotient,
        _ => x - quotient * y,
    };
    Ok(Value::Scalar(Scalar::Decimal(result.into())))
}

fn decimals(op: Op, a: BigDecimal, b: BigDecimal) -> Result<BigDecimal> {
    // NOTE: `BigDecimal` gives one side as it is when the other is 1 or 0, e.g.
    // `1.0 * 2.5` as 2.5, so the scale is set here as `Decimal::sum()` and
    // `Decimal::product()` set it, which native code uses.
    let (scale, other) = (a.fractional_digit_count(), b.fractional_digit_count());
    Ok(match op {
        Op::Add => (a + b).with_scale(scale.max(other)),
        Op::Sub => (a - b).with_scale(scale.max(other)),
        Op::Mul => (a * b).with_scale(scale + other),
        Op::Div if b.is_zero() => bail!("cannot divide {} by zero", a.to_plain_string()),
        Op::Div => {
            let digits = u64::from(crate::decimal::QUOTIENT_DIGITS)
                .max(a.digits())
                .max(b.digits());
            let quotient = a / b;
            // NOTE: `with_prec()` rounds only what is above 0, and cuts the rest.
            match NonZeroU64::new(digits).filter(|digits| quotient.digits() > digits.get()) {
                Some(digits) => quotient.with_precision_round(digits, RoundingMode::HalfUp),
                None => quotient,
            }
        }
    })
}

/// `a op b` for a small decimal and another or an `Int`. `None` leaves it to `decimals()`.
fn small(op: Op, a: &Value<'_>, b: &Value<'_>) -> Option<Decimal> {
    let part = |value: &Value<'_>| match value {
        Value::Scalar(Scalar::Decimal(decimal @ Decimal::Small(..))) => Some(decimal.clone()),
        Value::Int(whole) => Some(Decimal::from(*whole)),
        _ => None,
    };
    if !matches!(a, Value::Scalar(_)) && !matches!(b, Value::Scalar(_)) {
        return None;
    }
    let (a, b) = (part(a)?, part(b)?);
    match op {
        Op::Add => a.sum(&b, false),
        Op::Sub => a.sum(&b, true),
        Op::Mul => a.product(&b),
        Op::Div => a.quotient(&b),
    }
}

/// `a op b`, where at least one is a scalar and both are inferred. Two integers give an
/// `Int128`, apart from a division, which gives a `Decimal` as any other pair of
/// numbers does. Money takes `+` and `-` with money of its currency, `*` and `/` with a
/// number, and `/` with money of its currency, which gives a `Decimal`.
pub fn arithmetic(op: Op, a: &Value<'_>, b: &Value<'_>) -> Result<Value<'static>> {
    let invalid = || {
        anyhow!(
            "cannot work out {} ({}) {} {} ({})",
            a.text(),
            a.kind(),
            op.symbol(),
            b.text(),
            b.kind()
        )
    };
    if let Some(result) = small(op, a, b) {
        return Ok(Value::Scalar(Scalar::Decimal(result)));
    }
    if let Some(result) = temporal::arithmetic(op, a, b)? {
        return Ok(result);
    }
    let scalar = match (a, b) {
        (Value::Scalar(Scalar::Money(a, currency, places)), Value::Scalar(Scalar::Money(b, other, others))) => {
            if currency != other {
                bail!(
                    "cannot work out {currency} {} {other}: the currencies differ",
                    op.symbol()
                );
            }
            match op {
                Op::Add | Op::Sub => priced(
                    decimals(op, a.clone(), b.clone())?,
                    *currency,
                    match (places, others) {
                        (Some(places), Some(others)) if others.count > places.count => Some(*others),
                        (None, others) => *others,
                        (places, _) => *places,
                    },
                ),
                Op::Div => Scalar::Decimal(decimals(op, a.clone(), b.clone())?.into()),
                Op::Mul => return Err(invalid()),
            }
        }
        (Value::Scalar(Scalar::Money(amount, currency, places)), number) if matches!(op, Op::Mul | Op::Div) => {
            let number = Number::of(number)?.ok_or_else(invalid)?;
            priced(decimals(op, amount.clone(), number.decimal())?, *currency, *places)
        }
        (number, Value::Scalar(Scalar::Money(amount, currency, places))) if op == Op::Mul => {
            let number = Number::of(number)?.ok_or_else(invalid)?;
            priced(decimals(op, number.decimal(), amount.clone())?, *currency, *places)
        }
        _ => match (Number::of(a)?.ok_or_else(invalid)?, Number::of(b)?.ok_or_else(invalid)?) {
            (Number::Int(a), Number::Int(b)) if op != Op::Div => {
                let result = match op {
                    Op::Add => a.checked_add(b),
                    Op::Sub => a.checked_sub(b),
                    _ => a.checked_mul(b),
                };
                Scalar::Int128(result.ok_or_else(|| anyhow!("{a} {} {b} does not fit in 128 bits", op.symbol()))?)
            }
            (a, b) => Scalar::Decimal(decimals(op, a.decimal(), b.decimal())?.into()),
        },
    };
    Ok(Value::Scalar(scalar))
}

/// Orders two scalars of one kind that is `Kind::self_ordered()`. `None` for any other
/// pair.
pub fn order(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::Uuid(a), Scalar::Uuid(b)) => Some(a.cmp(b)),
        (Scalar::Ip(a), Scalar::Ip(b)) => Some(a.cmp(b)),
        (Scalar::Bytes(a), Scalar::Bytes(b)) => Some(a.cmp(b)),
        (a, b) => temporal::compare(a, b),
    }
}

/// Orders two inferred values of which at least one is a scalar, or gives `None` if
/// they have no order. Numbers are ordered by value whatever their kinds, where a float
/// is compared as a float.
pub fn compare(a: &Value<'_>, b: &Value<'_>) -> Result<Option<Ordering>> {
    Ok(match (a, b) {
        (Value::Scalar(Scalar::Decimal(a)), Value::Scalar(Scalar::Decimal(b))) => Some(a.cmp(b)),
        (Value::Scalar(Scalar::Decimal(a)), Value::Int(b)) => Some(a.cmp(&Decimal::from(*b))),
        (Value::Int(a), Value::Scalar(Scalar::Decimal(b))) => Some(Decimal::from(*a).cmp(b)),
        (Value::Scalar(Scalar::Money(a, currency, _)), Value::Scalar(Scalar::Money(b, other, _))) => {
            if currency != other {
                bail!("cannot order {currency} and {other}: the currencies differ");
            }
            Some(a.cmp(b))
        }
        (Value::Scalar(Scalar::Enum(labels, a)), Value::Scalar(Scalar::Enum(others, b))) => {
            if labels != others {
                bail!(
                    "cannot order {} and {}: they are of different enums",
                    labels[*a],
                    others[*b]
                );
            }
            Some(a.cmp(b))
        }
        (Value::Scalar(Scalar::Enum(labels, _)), other @ Value::Str(_))
        | (other @ Value::Str(_), Value::Scalar(Scalar::Enum(labels, _))) => {
            let other = enumerate(labels, other)?;
            match matches!(a, Value::Str(_)) {
                true => compare(&other, b)?,
                false => compare(a, &other)?,
            }
        }
        (Value::Scalar(a), Value::Scalar(b)) if order(a, b).is_some() => order(a, b),
        (Value::Float(float), other) | (other, Value::Float(float)) => {
            let Some(number) = Number::of(other)? else {
                return Ok(None);
            };
            let number = number.decimal().to_f64().unwrap_or(f64::NAN);
            Some(match matches!(a, Value::Float(_)) {
                true => float.total_cmp(&number),
                false => number.total_cmp(float),
            })
        }
        _ => match (Number::of(a)?, Number::of(b)?) {
            (Some(Number::Int(a)), Some(Number::Int(b))) => Some(a.cmp(&b)),
            (Some(a), Some(b)) => Some(a.decimal().cmp(&b.decimal())),
            _ => None,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn round_keeps_the_kind_of_its_value() {
        let decimal = |text: &str| Value::Scalar(Scalar::Decimal(Decimal::from(BigDecimal::from_str(text).unwrap())));
        let shown = |value: &Value<'_>, places: i64, mode: Option<&str>| match round(value, places, mode).unwrap() {
            Value::Scalar(Scalar::Decimal(decimal)) => format!("decimal {}", decimal.big()),
            Value::Scalar(Scalar::Money(amount, currency, _)) => format!("money {amount} {currency}"),
            other => format!("{other:?}"),
        };
        assert_eq!(shown(&decimal("2.345"), 2, None), "decimal 2.35");
        assert_eq!(shown(&decimal("-2.345"), 2, None), "decimal -2.35");
        assert_eq!(shown(&decimal("2.345"), 2, Some("half_even")), "decimal 2.34");
        assert_eq!(shown(&decimal("2.341"), 2, Some("ceiling")), "decimal 2.35");
        assert_eq!(shown(&decimal("2.5"), 0, None), "decimal 3");
        assert_eq!(shown(&decimal("1250.5"), -2, None), "decimal 1300");
        assert_eq!(shown(&Value::Int(7), 2, None), "Int(7)");
        assert_eq!(shown(&Value::Int(1250), -2, None), "Int(1300)");
        assert_eq!(shown(&Value::Float(2.675), 2, None), "Float(2.68)");
        assert_eq!(shown(&Value::Float(f64::INFINITY), 2, None), "Float(inf)");
        let money = Value::Scalar(Scalar::Money(
            BigDecimal::from_str("9.995").unwrap(),
            Currency::new("EUR").unwrap(),
            None,
        ));
        assert_eq!(shown(&money, 2, None), "money 10.00 EUR");
        let even = Some(Places {
            count: 3,
            mode: RoundingMode::HalfEven,
        });
        let money = Value::Scalar(Scalar::Money(
            BigDecimal::from_str("2.125").unwrap(),
            Currency::new("EUR").unwrap(),
            even,
        ));
        assert_eq!(shown(&money, 2, None), "money 2.12 EUR");
        assert_eq!(shown(&money, 2, Some("half_up")), "money 2.13 EUR");
        assert!(matches!(round(&Value::Null, 2, None), Ok(Value::Null)));
        assert!(round(&Value::Int(i64::MAX), -1, None).is_err());
        assert_eq!(
            round(&Value::Str("x".into()), 0, None).unwrap_err().to_string(),
            "round: expected a number, not a string"
        );
        assert!(round(&Value::Int(1), 0, Some("nearest"))
            .unwrap_err()
            .to_string()
            .contains("is not a rounding mode"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20_000))]

        /// A small decimal is divided as `BigDecimal` divides it, with its scale.
        #[test]
        fn a_small_quotient_is_what_bigdecimal_says(
            a in quotient_part(), b in quotient_part(), scales in (0i64..19, 0i64..19)
        ) {
            let (a, b) = (Decimal::fit(a.into(), scales.0), Decimal::fit(b.into(), scales.1));
            let ours = a.quotient(&b).map(|ours| ours.big().into_bigint_and_exponent());
            match decimals(Op::Div, a.big(), b.big()) {
                Ok(theirs) => {
                    let theirs = theirs.into_bigint_and_exponent();
                    proptest::prop_assert!(ours.is_none() || ours == Some(theirs), "{ours:?}");
                }
                Err(_) => proptest::prop_assert_eq!(ours, None),
            }
        }
    }

    /// Mantissas, many of them small or near a power of ten.
    fn quotient_part() -> impl proptest::prelude::Strategy<Value = i64> {
        use proptest::prelude::*;
        prop_oneof![
            -50i64..50,
            -100_000i64..100_000,
            (0u32..17, -3i64..4).prop_map(|(power, near)| 10i64.pow(power) + near),
            (0u32..56, -2i64..3).prop_map(|(power, near)| 2i64.pow(power) + near),
            -crate::decimal::MANTISSA..=crate::decimal::MANTISSA,
        ]
    }

    fn text(text: &str) -> Value<'_> {
        Value::Text(Cow::Borrowed(text))
    }

    fn converted(kind: Kind, from: &str) -> String {
        convert(kind, &text(from)).unwrap().text().into_owned()
    }

    #[test]
    fn converts_text_and_writes_it_back() {
        assert_eq!(
            converted(Kind::Int128, "170141183460469231731687303715884105727"),
            "170141183460469231731687303715884105727"
        );
        assert_eq!(converted(Kind::Decimal, "12.50"), "12.50");
        assert_eq!(converted(Kind::Money, "12.50 eur"), "12.50 EUR");
        assert_eq!(
            converted(Kind::Uuid, "0188A1B2C3D47E5F8A9B0C1D2E3F4A5B"),
            "0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"
        );
        assert_eq!(converted(Kind::Ip, "10.0.0.0/8"), "10.0.0.0/8");
        assert_eq!(converted(Kind::Ip, "::1"), "::1");
        assert_eq!(converted(Kind::Bytes, "hi"), "6869");
    }

    #[test]
    fn rejects_text_in_another_form() {
        for (kind, from) in [
            (Kind::Int128, "1.5"),
            (Kind::Decimal, "ann"),
            (Kind::Money, "12.50"),
            (Kind::Money, "12.50 EURO"),
            (Kind::Uuid, "0188a1b2-c3d4"),
            (Kind::Uuid, "0188a1b2c3d4-7e5f-8a9b-0c1d-2e3f4a5b----"),
            (Kind::Ip, "10.0.0.0/33"),
            (Kind::Ip, "10.0.0"),
        ] {
            assert!(convert(kind, &text(from)).is_err(), "{from}");
        }
    }

    #[test]
    fn an_address_is_within_a_network_of_its_version() {
        let ip = |text: &str| Ip::parse(text).unwrap();
        assert!(ip("10.1.2.3").within(&ip("10.0.0.0/8")));
        assert!(!ip("11.1.2.3").within(&ip("10.0.0.0/8")));
        assert!(ip("11.1.2.3").within(&ip("0.0.0.0/0")));
        assert!(ip("10.1.2.3").within(&ip("10.1.2.3")));
        assert!(!ip("10.1.2.3").within(&ip("10.1.2.4")));
        assert!(ip("2001:db8::1").within(&ip("2001:db8::/32")));
        assert!(!ip("10.1.2.3").within(&ip("::/0")));
    }

    #[test]
    fn arithmetic_keeps_numbers_exact() {
        let work = |op, a: &Value, b: &Value| arithmetic(op, a, b).map(|value| value.text().into_owned());
        let decimal = |from: &str| convert(Kind::Decimal, &text(from)).unwrap();
        let money = |from: &str| convert(Kind::Money, &text(from)).unwrap();
        assert_eq!(work(Op::Add, &decimal("0.1"), &decimal("0.2")).unwrap(), "0.3");
        assert_eq!(work(Op::Mul, &decimal("10"), &Value::Float(1.1)).unwrap(), "11.0");
        // A side of 1 or 0 gives the scale that any other value of its scale gives.
        assert_eq!(work(Op::Mul, &decimal("1.0"), &Value::Float(2.5)).unwrap(), "2.50");
        assert_eq!(work(Op::Mul, &decimal("2.0"), &Value::Float(2.5)).unwrap(), "5.00");
        assert_eq!(work(Op::Sub, &decimal("0.00"), &Value::Float(1.5)).unwrap(), "-1.50");
        assert_eq!(work(Op::Add, &Value::Float(1.5), &decimal("0.000")).unwrap(), "1.500");
        assert_eq!(
            work(Op::Add, &money("1.50 EUR"), &money("2.25 EUR")).unwrap(),
            "3.75 EUR"
        );
        assert_eq!(work(Op::Mul, &Value::Int(3), &money("1.50 EUR")).unwrap(), "4.50 EUR");
        assert_eq!(work(Op::Div, &money("3 EUR"), &money("1.5 EUR")).unwrap(), "2");
        let rounded = |amount: &str| super::money(&text(amount), "EUR", Some(2), None).unwrap();
        assert_eq!(
            work(Op::Mul, &rounded("1.50"), &Value::Float(1.215)).unwrap(),
            "1.82 EUR"
        );
        assert_eq!(work(Op::Div, &rounded("10"), &Value::Int(3)).unwrap(), "3.33 EUR");
        assert_eq!(
            work(Op::Add, &rounded("1.005"), &money("1.001 EUR")).unwrap(),
            "2.01 EUR"
        );
        let even = |amount: &str| super::money(&text(amount), "EUR", Some(0), Some("half_even")).unwrap();
        assert_eq!(
            (even("0.5").text(), even("1.5").text(), even("2.5").text()),
            ("0 EUR".into(), "2 EUR".into(), "2 EUR".into())
        );
        assert_eq!(work(Op::Div, &even("5"), &Value::Int(2)).unwrap(), "2 EUR");
        assert!(super::money(&text("1"), "EUR", Some(2), Some("nearest")).is_err());
        assert!(work(Op::Add, &money("1 EUR"), &money("1 USD")).is_err());
        assert!(work(Op::Add, &money("1 EUR"), &Value::Int(1)).is_err());
        assert!(work(Op::Div, &decimal("1"), &Value::Int(0)).is_err());
        let big = convert(Kind::Int128, &text("170141183460469231731687303715884105727")).unwrap();
        assert!(work(Op::Add, &big, &Value::Int(1)).is_err());
    }

    #[test]
    fn format_writes_a_value_in_a_chosen_form() {
        let money = super::money(&text("1234.5"), "EUR", None, None).unwrap();
        assert_eq!(format(&money, Some(2), Some("%c %a"), None).unwrap(), "EUR 1234.50");
        assert_eq!(format(&money, Some(0), None, None).unwrap(), "1235 EUR");
        assert_eq!(format(&Value::Float(2.345), Some(2), None, None).unwrap(), "2.35");
        assert_eq!(format(&Value::Int(7), Some(2), None, None).unwrap(), "7.00");
        let bytes = Value::Scalar(Scalar::Bytes(b"hawk!".to_vec()));
        assert_eq!(format(&bytes, None, Some("base64"), None).unwrap(), "aGF3ayE=");
        assert_eq!(format(&bytes, None, Some("text"), None).unwrap(), "hawk!");
        assert_eq!(format(&bytes, None, None, None).unwrap(), "6861776b21");
        let uuid = convert(Kind::Uuid, &text("0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")).unwrap();
        assert_eq!(
            format(&uuid, None, Some("plain"), None).unwrap(),
            "0188a1b2c3d47e5f8a9b0c1d2e3f4a5b"
        );
        assert!(format(&uuid, None, Some("base64"), None).is_err());
        assert!(format(&uuid, Some(2), None, None).is_err());
    }
}

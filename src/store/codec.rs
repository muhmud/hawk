//! The binary forms of values and keys, for pages and the log.
//!
//! Glossary:
//!   varint  an unsigned number in 7-bit groups, low first, with the top bit set on
//!           every group but the last
//!   key     the bytes of a row's key fields, which order as the values do, and are
//!           the same for values that are equal, e.g. `1`, `1.0` and the decimal
//!           `1.00`. A key is a tag for the kind of value, then its body; see `Tag`
//!   number  the body of an integer, float, decimal or 128-bit integer: its sign, then
//!           for a number that is not 0 or infinite, the power of ten its digits are
//!           scaled by and its digits, two to a byte, without the zeros that end them.
//!           E.g. `12.5` is `0.125 × 10^2`, so `[positive, 2, 13, 51, 0]` with the
//!           power written in 4 bytes. A negative number has the bytes of its
//!           magnitude inverted, so that it orders the other way. A float is the
//!           shortest decimal that reads back as it, or its integer when it is whole
//!   indexed the bytes of a field of an index, as `key()` writes them but for a null,
//!           which is `[0x00]`
//!
//! NOTE: the tags of `put()` and `key()`, and the bytes of `Scalar::encode()`, are
//! written to files. Change one only with a new store version: `MAGIC` in `store`, and `INDEXED` for the indexed form.

use std::borrow::Cow;

use anyhow::{anyhow, bail, Result};

use crate::scalar::{Labels, Scalar};
use crate::value::Value;

pub fn varint(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

pub fn text(out: &mut Vec<u8>, text: &str) {
    varint(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

/// Writes `value`. A hawk scalar is written as the length of what `Scalar::encode()`
/// writes and then that, and an enum as its label, which the table's schema makes an
/// enum again.
pub fn put(out: &mut Vec<u8>, value: &Value<'_>) {
    match value {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Int(int) => {
            out.push(3);
            out.extend_from_slice(&int.to_le_bytes());
        }
        Value::Float(float) => {
            out.push(4);
            out.extend_from_slice(&float.to_le_bytes());
        }
        Value::Str(text) | Value::Text(text) => {
            out.push(5);
            self::text(out, text);
        }
        Value::Array(items) => {
            out.push(6);
            varint(out, items.len() as u64);
            for item in items.iter() {
                put(out, item);
            }
        }
        Value::Object(fields) => {
            object(out, fields.iter().map(|(name, value)| (name.as_str(), value)));
        }
        Value::Scalar(Scalar::Enum(..)) => {
            out.push(5);
            text(out, &value.text());
        }
        Value::Scalar(scalar) => {
            out.push(8);
            let start = out.len();
            // Only an enum adds labels.
            scalar.encode(out, &mut Labels::default());
            let length = out.len() - start;
            varint(out, length as u64);
            let prefix = out.len() - start - length;
            out[start..].rotate_right(prefix);
        }
    }
}

/// Writes `fields` as `put()` writes an object of them.
pub fn object<'f, 'v: 'f>(out: &mut Vec<u8>, fields: impl ExactSizeIterator<Item = (&'f str, &'f Value<'v>)>) {
    out.push(7);
    varint(out, fields.len() as u64);
    for (name, value) in fields {
        text(out, name);
        put(out, value);
    }
}

/// Reads what `put()` and the other writers here wrote, from the front of `bytes`.
pub struct Reader<'a> {
    bytes: &'a [u8],
    /// How many arrays and objects the value being read is within.
    depth: usize,
}

/// The deepest arrays and objects nest in a value `Reader` reads, far past the 64 that
/// values from Lua stop at; see `script::row::MAX_DEPTH`.
const DEEPEST: usize = 512;

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, depth: 0 }
    }

    /// A number of items that follow, each of at least a byte. A count past the bytes
    /// left fails, as it comes only from damage and would ask for memory to hold them.
    pub fn count(&mut self) -> Result<usize> {
        let count = self.varint()?;
        if count > self.bytes.len() as u64 {
            bail!("a count of {count} is past the end of the bytes");
        }
        Ok(count as usize)
    }

    /// Runs `read` within one more array or object, and fails past `DEEPEST`, as such
    /// bytes would overflow the stack.
    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth == DEEPEST {
            bail!("values are nested more than {DEEPEST} deep");
        }
        self.depth += 1;
        let result = read(self);
        self.depth -= 1;
        result
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < count {
            bail!("the data ends early");
        }
        let (taken, rest) = self.bytes.split_at(count);
        self.bytes = rest;
        Ok(taken)
    }

    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    pub fn varint(&mut self) -> Result<u64> {
        let mut number = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            number |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(number);
            }
        }
        bail!("a number is too long")
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let count = self.varint()? as usize;
        self.take(count)
    }

    pub fn text(&mut self) -> Result<&'a str> {
        Ok(std::str::from_utf8(self.bytes()?)?)
    }

    /// The next value, whose text, if it is text, is borrowed from the bytes read.
    pub fn borrowed(&mut self) -> Result<Value<'a>> {
        match self.bytes.first() {
            Some(5) => {
                self.take(1)?;
                Ok(Value::Str(Cow::Borrowed(self.text()?)))
            }
            _ => self.value(),
        }
    }

    /// Passes over the next value.
    pub fn skip(&mut self) -> Result<()> {
        match self.byte()? {
            0..=2 => {}
            3 | 4 => {
                self.take(8)?;
            }
            5 => {
                self.bytes()?;
            }
            6 => self.nested(|reader| {
                for _ in 0..reader.count()? {
                    reader.skip()?;
                }
                Ok(())
            })?,
            7 => self.nested(|reader| {
                for _ in 0..reader.count()? {
                    reader.bytes()?;
                    reader.skip()?;
                }
                Ok(())
            })?,
            8 => {
                self.bytes()?;
            }
            tag => bail!("no value has the tag {tag}"),
        }
        Ok(())
    }

    /// The bytes not yet read.
    pub fn rest(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn value(&mut self) -> Result<Value<'static>> {
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::Int(i64::from_le_bytes(self.take(8)?.try_into()?)),
            4 => Value::Float(f64::from_le_bytes(self.take(8)?.try_into()?)),
            5 => Value::Str(Cow::Owned(self.text()?.to_string())),
            6 => self.nested(|reader| {
                let count = reader.count()?;
                let items = (0..count).map(|_| reader.value()).collect::<Result<Vec<_>>>()?;
                Ok(Value::Array(Cow::Owned(items)))
            })?,
            7 => self.nested(|reader| {
                let count = reader.count()?;
                let mut fields = Vec::with_capacity(count);
                for _ in 0..count {
                    let name = reader.text()?.to_string();
                    fields.push((name, reader.value()?));
                }
                Ok(Value::Object(Cow::Owned(fields)))
            })?,
            8 => {
                let mut bytes = self.bytes()?;
                let scalar = Scalar::read::<true>(&mut bytes, &Labels::default())
                    .filter(|_| bytes.is_empty())
                    .ok_or_else(|| anyhow!("the bytes of a scalar are damaged"))?;
                Value::Scalar(scalar)
            }
            tag => bail!("no value has the tag {tag}"),
        })
    }
}

/// The kind of value a key holds, which orders before its body, so that values of
/// different kinds never interleave. Null is `0` in the indexed form alone.
#[repr(u8)]
enum Tag {
    Bool = 1,
    Number = 2,
    Text = 4,
    Bytes = 5,
    Uuid = 6,
    Ip = 7,
    Timestamp = 8,
    DateTime = 9,
    Date = 10,
    Time = 11,
    Duration = 12,
    Money = 13,
    /// An enum by its label, which stays the same when the enum's labels change.
    Enum = 14,
}

/// The sign of a number's body, which orders before the rest of it.
const MINUS_INFINITY: u8 = 1;
const NEGATIVE: u8 = 2;
const ZERO: u8 = 3;
const POSITIVE: u8 = 4;
const INFINITY: u8 = 5;

/// Appends the key of `value`; see the glossary.
pub fn key(out: &mut Vec<u8>, value: &Value<'_>) -> Result<()> {
    match value {
        Value::Null => bail!("a key field is null"),
        Value::Bool(bool) => out.extend_from_slice(&[Tag::Bool as u8, *bool as u8]),
        Value::Int(int) => {
            out.push(Tag::Number as u8);
            integer(out, i128::from(*int));
        }
        Value::Float(float) => {
            out.push(Tag::Number as u8);
            self::float(out, *float)?;
        }
        Value::Str(text) | Value::Text(text) => {
            out.push(Tag::Text as u8);
            ended(out, text.as_bytes());
        }
        Value::Scalar(scalar) => self::scalar(out, scalar)?,
        Value::Array(_) | Value::Object(_) => bail!("a key field is a list or an object"),
    }
    Ok(())
}

fn scalar(out: &mut Vec<u8>, scalar: &Scalar) -> Result<()> {
    let ordered = |nanoseconds: i128| ((nanoseconds as u128) ^ (1 << 127)).to_be_bytes();
    let date = |out: &mut Vec<u8>, date: &jiff::civil::Date| {
        out.extend_from_slice(&((date.year() as u16) ^ (1 << 15)).to_be_bytes());
        out.extend_from_slice(&[date.month() as u8, date.day() as u8]);
    };
    let time = |out: &mut Vec<u8>, time: &jiff::civil::Time| {
        out.extend_from_slice(&[time.hour() as u8, time.minute() as u8, time.second() as u8]);
        out.extend_from_slice(&(time.subsec_nanosecond() as u32).to_be_bytes());
    };
    match scalar {
        Scalar::Int128(int) => {
            out.push(Tag::Number as u8);
            integer(out, *int);
        }
        Scalar::Decimal(decimal) => {
            out.push(Tag::Number as u8);
            self::decimal(out, decimal);
        }
        Scalar::Money(amount, currency, _) => {
            out.push(Tag::Money as u8);
            ended(out, currency.to_string().as_bytes());
            big(out, amount);
        }
        Scalar::Uuid(uuid) => {
            out.push(Tag::Uuid as u8);
            out.extend_from_slice(&uuid.to_be_bytes());
        }
        Scalar::Ip(ip) => {
            out.push(Tag::Ip as u8);
            match ip.addr() {
                std::net::IpAddr::V4(addr) => {
                    out.push(4);
                    out.extend_from_slice(&addr.octets());
                }
                std::net::IpAddr::V6(addr) => {
                    out.push(6);
                    out.extend_from_slice(&addr.octets());
                }
            }
            match ip.prefix() {
                None => out.push(0),
                Some(prefix) => out.extend_from_slice(&[1, prefix]),
            }
        }
        Scalar::Bytes(bytes) => {
            out.push(Tag::Bytes as u8);
            ended(out, bytes);
        }
        Scalar::Timestamp(timestamp) => {
            out.push(Tag::Timestamp as u8);
            out.extend_from_slice(&ordered(timestamp.as_nanosecond()));
        }
        Scalar::DateTime(datetime) => {
            out.push(Tag::DateTime as u8);
            date(out, &datetime.date());
            time(out, &datetime.time());
        }
        Scalar::Date(day) => {
            out.push(Tag::Date as u8);
            date(out, day);
        }
        Scalar::Time(clock) => {
            out.push(Tag::Time as u8);
            time(out, clock);
        }
        Scalar::Duration(duration) => {
            out.push(Tag::Duration as u8);
            out.extend_from_slice(&ordered(duration.as_nanos()));
        }
        Scalar::Enum(labels, at) => {
            out.push(Tag::Enum as u8);
            ended(out, labels[*at].as_bytes());
        }
    }
    Ok(())
}

/// Appends `bytes` so that they order as they do, before any bytes they start: each 0
/// is followed by 0xff, and they end with 0 then 1.
fn ended(out: &mut Vec<u8>, bytes: &[u8]) {
    for byte in bytes {
        out.push(*byte);
        if *byte == 0 {
            out.push(0xff);
        }
    }
    out.extend_from_slice(&[0, 1]);
}

/// Appends the number body of `int`; see `number` in the glossary.
fn integer(out: &mut Vec<u8>, int: i128) {
    let digits = int.unsigned_abs().to_string();
    let power = digits.len() as i64;
    number(out, int.signum() as i8, power, &digits);
}

fn decimal(out: &mut Vec<u8>, decimal: &crate::decimal::Decimal) {
    match decimal {
        crate::decimal::Decimal::Small(small) => {
            let (mantissa, scale) = small.parts();
            let digits = mantissa.unsigned_abs().to_string();
            number(
                out,
                mantissa.signum() as i8,
                digits.len() as i64 - i64::from(scale),
                &digits,
            );
        }
        crate::decimal::Decimal::Big(big) => self::big(out, big),
    }
}

fn big(out: &mut Vec<u8>, big: &bigdecimal::BigDecimal) {
    let (mantissa, scale) = big.as_bigint_and_exponent();
    let digits = mantissa.magnitude().to_string();
    let sign = match mantissa.sign() {
        bigdecimal::num_bigint::Sign::Minus => -1,
        bigdecimal::num_bigint::Sign::NoSign => 0,
        bigdecimal::num_bigint::Sign::Plus => 1,
    };
    number(out, sign, digits.len() as i64 - scale, &digits);
}

/// Appends the number body of `float`: its integer when it is whole and within 128
/// bits, and otherwise the shortest decimal that reads back as it. Either lies within
/// the floats that round to it, so floats keep their order among each other and with
/// exact numbers.
fn float(out: &mut Vec<u8>, float: f64) -> Result<()> {
    if float.is_nan() {
        bail!("a key field is NaN");
    }
    if float.is_infinite() {
        out.push(if float > 0.0 { INFINITY } else { MINUS_INFINITY });
        return Ok(());
    }
    if float.fract() == 0.0 && float.abs() < 1.0e38 {
        integer(out, float as i128);
        return Ok(());
    }
    // `{:e}` writes the shortest digits that read back, e.g. `1.25e-3`.
    let written = format!("{:e}", float.abs());
    let (mantissa, power) = written.split_once('e').expect("`{:e}` writes an exponent");
    let digits = mantissa.replace('.', "");
    let power: i64 = power.parse().expect("`{:e}` writes a whole exponent");
    number(out, if float < 0.0 { -1 } else { 1 }, power + 1, &digits);
    Ok(())
}

/// Appends a number body: `sign`, and the number `0.digits × 10^power`, where `digits`
/// are decimal digits that do not start with 0 unless the number is 0.
fn number(out: &mut Vec<u8>, sign: i8, power: i64, digits: &str) {
    let digits = digits.trim_end_matches('0').as_bytes();
    if sign == 0 || digits.is_empty() {
        out.push(ZERO);
        return;
    }
    // Clamping is never met: a float's power is within ±400, and a decimal's scale
    // within `decimal::BIG_SCALE`.
    let power = power.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let start = out.len() + 1;
    out.push(POSITIVE);
    out.extend_from_slice(&((power as u32) ^ (1 << 31)).to_be_bytes());
    for pair in digits.chunks(2) {
        let high = pair[0] - b'0';
        let low = pair.get(1).map_or(0, |digit| digit - b'0');
        out.push(high * 10 + low + 1);
    }
    out.push(0);
    if sign < 0 {
        out[start - 1] = NEGATIVE;
        for byte in &mut out[start..] {
            *byte = !*byte;
        }
    }
}

/// Appends the indexed form of `value`; see the glossary.
pub fn indexed(out: &mut Vec<u8>, value: &Value<'_>) -> Result<()> {
    match value {
        Value::Null => out.push(0),
        value => key(out, value)?,
    }
    Ok(())
}

/// The length of the key or indexed form that `bytes` starts with.
pub fn indexed_length(bytes: &[u8]) -> Result<usize> {
    // The length of what `ended()` wrote from `at` on.
    let ended = |at: usize| -> Result<usize> {
        let mut end = at;
        loop {
            match (bytes.get(end), bytes.get(end + 1)) {
                (Some(0), Some(1)) => break Ok(end + 2 - at),
                (Some(0), Some(255)) => end += 2,
                (Some(0), _) | (None, _) => bail!("a key's text is not ended"),
                _ => end += 1,
            }
        }
    };
    // The length of what `number()` wrote from `at` on.
    let number = |at: usize| -> Result<usize> {
        match bytes.get(at) {
            Some(&(MINUS_INFINITY | ZERO | INFINITY)) => Ok(1),
            Some(&sign @ (NEGATIVE | POSITIVE)) => {
                let end = if sign == POSITIVE { 0 } else { 255 };
                let digits = bytes
                    .get(at + 5..)
                    .ok_or_else(|| anyhow!("a key's number is cut short"))?;
                match digits.iter().position(|byte| *byte == end) {
                    Some(place) => Ok(5 + place + 1),
                    None => bail!("a key's number is not ended"),
                }
            }
            _ => bail!("a key's number has no sign"),
        }
    };
    let length = match bytes.first().copied() {
        Some(0) => 1,
        Some(tag) if tag == Tag::Bool as u8 => 2,
        Some(tag) if tag == Tag::Number as u8 => 1 + number(1)?,
        Some(tag) if tag == Tag::Text as u8 || tag == Tag::Bytes as u8 || tag == Tag::Enum as u8 => 1 + ended(1)?,
        Some(tag) if tag == Tag::Uuid as u8 || tag == Tag::Timestamp as u8 || tag == Tag::Duration as u8 => 17,
        Some(tag) if tag == Tag::Ip as u8 => {
            let addr = match bytes.get(1) {
                Some(4) => 4,
                Some(6) => 16,
                _ => bail!("a key's ip has no version"),
            };
            let prefix = match bytes.get(2 + addr) {
                Some(0) => 1,
                Some(1) => 2,
                _ => bail!("a key's ip has no prefix mark"),
            };
            2 + addr + prefix
        }
        Some(tag) if tag == Tag::DateTime as u8 => 12,
        Some(tag) if tag == Tag::Date as u8 => 5,
        Some(tag) if tag == Tag::Time as u8 => 8,
        Some(tag) if tag == Tag::Money as u8 => {
            let currency = 1 + ended(1)?;
            currency + number(currency)?
        }
        tag => bail!("no key starts with {tag:?}"),
    };
    match length <= bytes.len() {
        true => Ok(length),
        false => bail!("a key's value is cut short"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar;

    fn scalar(kind: scalar::Kind, text: &str) -> Value<'static> {
        scalar::convert(kind, &Value::Str(text.to_string().into())).unwrap()
    }

    fn encoded(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        indexed(&mut out, value).unwrap();
        out
    }

    #[test]
    fn numbers_of_every_kind_order_as_their_values() {
        use scalar::Kind::{Decimal, Int128};
        let numbers = [
            Value::Float(f64::NEG_INFINITY),
            scalar(Int128, "-170141183460469231731687303715884105728"),
            Value::Float(-9.3e18),
            Value::Int(i64::MIN),
            Value::Int(-(1 << 53) - 1),
            Value::Float(-(2f64.powi(53))),
            Value::Int(-7),
            Value::Float(-6.5),
            scalar(Decimal, "-6.49"),
            scalar(Decimal, "-0.000000000000000000000000000001"),
            Value::Int(0),
            Value::Float(1e-300),
            scalar(Decimal, "0.000000000000000000000000000001"),
            Value::Float(0.1),
            scalar(Decimal, "0.10000000000000001"),
            Value::Float(0.5),
            scalar(Decimal, "0.99"),
            Value::Int(1),
            scalar(Decimal, "1.000000000000000000000000000000001"),
            Value::Float(1.5),
            scalar(Decimal, "9.5"),
            scalar(Decimal, "10.5"),
            Value::Int(1 << 53),
            Value::Int((1 << 53) + 1),
            Value::Float(2f64.powi(53) + 2.0),
            Value::Int(i64::MAX - 1),
            Value::Int(i64::MAX),
            scalar(Int128, "9223372036854775808"),
            Value::Float(2f64.powi(63) * 3.0),
            scalar(Decimal, "1e40"),
            Value::Float(1e300),
            Value::Float(f64::INFINITY),
        ];
        for pair in numbers.windows(2) {
            assert!(encoded(&pair[0]) < encoded(&pair[1]), "{:?} {:?}", pair[0], pair[1]);
        }
        for (a, b) in [
            (Value::Int(1), Value::Float(1.0)),
            (Value::Float(0.0), Value::Float(-0.0)),
            (Value::Int(0), scalar(Decimal, "-0.00")),
            (Value::Int(1 << 60), Value::Float(2f64.powi(60))),
            (Value::Int(3), scalar(Decimal, "3.00")),
            (Value::Float(12.5), scalar(Decimal, "12.50")),
            (Value::Float(0.1), scalar(Decimal, "0.1")),
            (Value::Int(-5), scalar(Int128, "-5")),
        ] {
            assert_eq!(encoded(&a), encoded(&b), "{a:?} {b:?}");
        }
        assert_ne!(
            encoded(&Value::Int((1 << 60) + 1)),
            encoded(&Value::Float(2f64.powi(60)))
        );
    }

    #[test]
    fn random_numbers_order_as_their_values() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut numbers = Vec::new();
        for _ in 0..4000 {
            let bits = random();
            let value = match bits % 4 {
                0 => Value::Int((random() as i64) >> ((bits >> 8) % 64)),
                1 => Value::Float(f64::from_bits(random())),
                2 => Value::Float((random() as i64 >> 40) as f64 / 64.0),
                _ => {
                    let mantissa = (random() as i64) >> ((bits >> 8) % 64);
                    let scale = (bits >> 16) % 12;
                    scalar(scalar::Kind::Decimal, &format!("{mantissa}e-{scale}"))
                }
            };
            if !matches!(value, Value::Float(float) if float.is_nan()) {
                numbers.push(value);
            }
        }
        // Exact values: a float is exact in binary, and so is its text to 1100 places.
        let exact = |value: &Value| -> bigdecimal::BigDecimal {
            match value {
                Value::Int(int) => (*int).into(),
                Value::Float(float) => format!("{float:.1100e}").parse().unwrap(),
                Value::Scalar(Scalar::Decimal(decimal)) => decimal.to_string().parse().unwrap(),
                _ => unreachable!(),
            }
        };
        for pair in numbers.chunks(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let finite = |value: &Value| !matches!(value, Value::Float(float) if float.is_infinite());
            if !finite(a) || !finite(b) {
                continue;
            }
            assert_eq!(exact(a).cmp(&exact(b)), encoded(a).cmp(&encoded(b)), "{a:?} {b:?}");
        }
    }

    #[test]
    fn scalars_order_as_their_values() {
        use scalar::Kind::*;
        let ordered = [
            (
                Timestamp,
                [
                    "1969-12-31T23:59:59.5Z",
                    "1970-01-01T00:00:00Z",
                    "1970-01-01T00:00:00.25Z",
                ],
            ),
            (
                Timestamp,
                [
                    "2026-12-18T10:00:00.9Z",
                    "2026-12-18T10:00:01Z",
                    "2026-12-18T10:00:01.1Z",
                ],
            ),
            (
                DateTime,
                ["0099-01-01T00:00:00", "2026-12-18T09:59:59.999", "2026-12-18T10:00:00"],
            ),
            (Date, ["0001-01-01", "1999-12-31", "2026-12-18"]),
            (Time, ["00:00:00", "09:59:59.999999999", "10:00:00"]),
            (Duration, ["-PT1.5S", "PT0.25S", "PT1S"]),
            (Money, ["-1.50 EUR", "0.99 EUR", "10.00 EUR"]),
            (Ip, ["9.255.255.255", "10.0.0.0", "10.0.0.0/8"]),
            (Ip, ["10.0.0.1", "255.0.0.0", "::1"]),
            (
                Uuid,
                [
                    "00000000-0000-0000-0000-000000000009",
                    "00000000-0000-0000-0000-00000000000a",
                    "ff000000-0000-0000-0000-000000000000",
                ],
            ),
            (Bytes, ["", "00", "0001"]),
        ];
        for (kind, [a, b, c]) in ordered {
            let (a, b, c) = (scalar(kind, a), scalar(kind, b), scalar(kind, c));
            assert!(encoded(&a) < encoded(&b), "{a:?} {b:?}");
            assert!(encoded(&b) < encoded(&c), "{b:?} {c:?}");
        }
        assert_eq!(encoded(&scalar(Money, "1.5 EUR")), encoded(&scalar(Money, "1.50 EUR")));
        assert!(encoded(&scalar(Money, "9 EUR")) < encoded(&scalar(Money, "1 USD")));
    }

    #[test]
    fn the_length_of_a_key_is_where_it_ends() {
        use scalar::Kind::*;
        let mut values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(-3),
            Value::Int(0),
            Value::Float(-0.1),
            Value::Float(f64::INFINITY),
            Value::Str("a\0b".into()),
            Value::Str("".into()),
        ];
        for (kind, text) in [
            (Decimal, "-12.50"),
            (Int128, "170141183460469231731687303715884105727"),
            (Money, "-1.50 EUR"),
            (Uuid, "0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"),
            (Ip, "10.0.0.0/8"),
            (Ip, "::1"),
            (Bytes, "00ff00"),
            (Timestamp, "2026-12-18T10:00:00Z"),
            (DateTime, "2026-12-18T10:00:00"),
            (Date, "2026-12-18"),
            (Time, "10:00:00"),
            (Duration, "PT1S"),
        ] {
            values.push(scalar(kind, text));
        }
        for value in values {
            let mut out = encoded(&value);
            let length = out.len();
            out.extend_from_slice(b"rest");
            assert_eq!(indexed_length(&out).unwrap(), length, "{value:?}");
            assert!(indexed_length(&out[..length - 1]).is_err(), "{value:?}");
        }
    }

    #[test]
    fn a_count_past_the_bytes_is_an_error() {
        let mut bytes = vec![6];
        varint(&mut bytes, 1 << 50);
        assert!(Reader::new(&bytes).value().is_err());
        assert!(Reader::new(&bytes).skip().is_err());
    }

    #[test]
    fn values_nested_past_the_deepest_are_an_error() {
        let deep = |depth: usize| [[6u8, 1].repeat(depth), vec![0]].concat();
        assert!(Reader::new(&deep(DEEPEST)).value().is_ok());
        assert!(Reader::new(&deep(DEEPEST + 1)).value().is_err());
        assert!(Reader::new(&deep(100_000)).skip().is_err());
    }

    #[test]
    fn values_come_back_as_they_were_put() {
        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Int(-5),
            Value::Float(2.5),
            Value::Str("ann".into()),
            Value::Array(Cow::Owned(vec![Value::Int(1), Value::Null])),
            Value::Object(Cow::Owned(vec![("a".to_string(), Value::Str("x".into()))])),
            scalar::convert(scalar::Kind::Date, &Value::Str("2026-12-15".into())).unwrap(),
        ];
        let mut out = Vec::new();
        for value in &values {
            put(&mut out, value);
        }
        let mut reader = Reader::new(&out);
        for value in &values {
            assert_eq!(&reader.value().unwrap(), value);
        }
        assert!(reader.is_empty());
    }

    /// A scalar keeps all that it holds, and bytes cut short or changed fail or are some
    /// other scalar.
    #[test]
    fn scalars_of_every_kind_come_back() {
        use scalar::Kind::*;
        let long = "ab".repeat(300);
        let mut values: Vec<Value> = [
            (Int128, "-170141183460469231731687303715884105728"),
            (Decimal, "12.50"),
            (Decimal, "123456789012345678901234567890.123456789"),
            (Uuid, "6f2c3a0e-58d1-4a3b-9c1d-0123456789ab"),
            (Ip, "10.0.0.0/8"),
            (Ip, "2001:db8::1"),
            (Bytes, &long),
            (Timestamp, "1969-12-31T23:59:59.123456789Z"),
            (DateTime, "2024-02-29T12:30:00.5"),
            (Date, "2024-02-29"),
            (Time, "23:59:59.999999999"),
            (Duration, "-PT1H30M0.25S"),
        ]
        .into_iter()
        .map(|(kind, text)| scalar(kind, text))
        .collect();
        values.push(scalar::money(&Value::Str("9.995".into()), "EUR", Some(2), Some("half_even")).unwrap());
        for value in &values {
            let mut out = Vec::new();
            put(&mut out, value);
            let length = out.len();
            put(&mut out, &Value::Bool(true));
            let mut reader = Reader::new(&out);
            assert_eq!(&reader.value().unwrap(), value);
            assert_eq!(reader.rest().len(), 1);
            let mut reader = Reader::new(&out);
            reader.skip().unwrap();
            assert_eq!(reader.value().unwrap(), Value::Bool(true));
            for cut in 0..length {
                assert!(Reader::new(&out[..cut]).value().is_err(), "{value:?} cut at {cut}");
            }
            for at in 0..length.min(40) {
                for byte in [0, 1, 0x7f, 0xff] {
                    let mut changed = out[..length].to_vec();
                    changed[at] = byte;
                    let _ = Reader::new(&changed).value();
                }
            }
        }
    }

    #[test]
    fn keys_order_as_their_values() {
        let encoded = |value: Value| {
            let mut out = Vec::new();
            key(&mut out, &value).unwrap();
            out
        };
        assert!(encoded(Value::Int(-2)) < encoded(Value::Int(1)));
        assert!(encoded(Value::Int(1)) < encoded(Value::Int(300)));
        assert!(encoded(Value::Float(-1.5)) < encoded(Value::Float(-0.5)));
        assert!(encoded(Value::Float(-0.5)) < encoded(Value::Float(2.0)));
        assert!(encoded(Value::Str("ab".into())) < encoded(Value::Str("abc".into())));
        assert!(encoded(Value::Str("a\0z".into())) < encoded(Value::Str("ab".into())));
        let mut pair = encoded(Value::Str("a".into()));
        pair.extend(encoded(Value::Int(9)));
        let mut longer = encoded(Value::Str("ab".into()));
        longer.extend(encoded(Value::Int(1)));
        assert!(pair < longer);
    }
}

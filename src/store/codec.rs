//! The binary forms of values and keys, for pages and the log.
//!
//! Glossary:
//!   varint  an unsigned number in 7-bit groups, low first, with the top bit set on
//!           every group but the last
//!   key     the bytes of a row's key fields, which order as the values do: numbers by
//!           value, text by its bytes, and hawk's kinds by their text, so dates in
//!           order. E.g. `[0x02, ...8 bytes]` for an integer
//!   indexed the bytes of a field of an index, as `key()` writes them but for a null,
//!           which is `[0x00]`, and a number, which is written so that an integer and a
//!           float of the same value are the same bytes, e.g. `1` and `1.0`
//!
//! NOTE: the tags of `put()` and `key()` are written to files. Change one only with a
//! new store version.

use std::borrow::Cow;

use anyhow::{anyhow, bail, Result};

use crate::scalar::{self, Scalar};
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

/// Writes `value`. A hawk scalar is written as its kind and its text, and an enum as
/// its label, which the table's schema makes an enum again.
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
            out.push(7);
            varint(out, fields.len() as u64);
            for (name, value) in fields.iter() {
                text(out, name);
                put(out, value);
            }
        }
        Value::Scalar(Scalar::Enum(..)) => {
            out.push(5);
            text(out, &value.text());
        }
        Value::Scalar(scalar) => {
            out.push(8);
            text(out, scalar.kind().name());
            text(out, &value.text());
        }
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
                let name = self.text()?;
                let kind = scalar::Kind::ALL
                    .into_iter()
                    .find(|kind| kind.name() == name)
                    .ok_or_else(|| anyhow!("no kind is called {name}"))?;
                scalar::convert(kind, &Value::Str(Cow::Owned(self.text()?.to_string())))?
            }
            tag => bail!("no value has the tag {tag}"),
        })
    }
}

/// Appends the key form of `value`, a field of a key; see the glossary. Text is ended
/// by `00 01`, with each zero byte in it written `00 ff`, so that a shorter text sorts
/// first.
pub fn key(out: &mut Vec<u8>, value: &Value<'_>) -> Result<()> {
    let ended = |out: &mut Vec<u8>, bytes: &[u8]| {
        for byte in bytes {
            out.push(*byte);
            if *byte == 0 {
                out.push(0xff);
            }
        }
        out.extend_from_slice(&[0, 1]);
    };
    match value {
        Value::Null => bail!("a key field is null"),
        Value::Bool(bool) => out.extend_from_slice(&[1, *bool as u8]),
        Value::Int(int) => {
            out.push(2);
            out.extend_from_slice(&((*int as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Float(float) => {
            let bits = float.to_bits();
            let ordered = match *float < 0.0 {
                true => !bits,
                false => bits ^ (1 << 63),
            };
            out.push(3);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Str(text) | Value::Text(text) => {
            out.push(4);
            ended(out, text.as_bytes());
        }
        Value::Scalar(_) => {
            out.push(5);
            ended(out, value.text().as_bytes());
        }
        Value::Array(_) | Value::Object(_) => bail!("a key field is a list or an object"),
    }
    Ok(())
}

/// Appends the indexed form of `value`; see the glossary. A number is its nearest
/// float, ordered as `key()` orders floats, then how far the number is from that float,
/// as 2 bytes. Rounding to the nearest float keeps the order of numbers, and the
/// distance orders those that round to the same float, so the bytes order as the
/// numbers do.
pub fn indexed(out: &mut Vec<u8>, value: &Value<'_>) -> Result<()> {
    let number = |out: &mut Vec<u8>, float: f64, from: i32| {
        // -0.0 is 0, as Lua finds them equal.
        let bits = if float == 0.0 { 0 } else { float.to_bits() };
        let ordered = match float < 0.0 {
            true => !bits,
            false => bits ^ (1 << 63),
        };
        out.push(2);
        out.extend_from_slice(&ordered.to_be_bytes());
        out.extend_from_slice(&((from as i16 as u16) ^ (1 << 15)).to_be_bytes());
    };
    match value {
        Value::Null => out.push(0),
        Value::Int(int) => {
            let float = *int as f64;
            // An integer is at most 2^10 from its float, half of the gap between floats
            // near 2^63, so the distance fits in 2 bytes.
            number(out, float, (i128::from(*int) - float as i128) as i32);
        }
        Value::Float(float) => number(out, *float, 0),
        value => key(out, value)?,
    }
    Ok(())
}

/// The length of the indexed form that `bytes` starts with; see `indexed()`.
pub fn indexed_length(bytes: &[u8]) -> Result<usize> {
    let length = match bytes.first() {
        Some(0) => 1,
        Some(1) => 2,
        Some(2) => 11,
        Some(4 | 5) => {
            let mut at = 1;
            loop {
                match (bytes.get(at), bytes.get(at + 1)) {
                    (Some(0), Some(1)) => break at + 2,
                    (Some(0), Some(255)) => at += 2,
                    (Some(0), _) | (None, _) => bail!("an index's text is not ended"),
                    _ => at += 1,
                }
            }
        }
        _ => bail!("no indexed value starts with {:?}", bytes.first()),
    };
    match length <= bytes.len() {
        true => Ok(length),
        false => bail!("an index's value is cut short"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_numbers_order_as_their_values() {
        let numbers = [
            Value::Float(f64::NEG_INFINITY),
            Value::Float(-9.3e18),
            Value::Int(i64::MIN),
            Value::Int(-(1 << 53) - 1),
            Value::Float(-(2f64.powi(53))),
            Value::Int(-7),
            Value::Float(-6.5),
            Value::Int(0),
            Value::Float(0.5),
            Value::Int(1),
            Value::Float(1.5),
            Value::Int(1 << 53),
            Value::Int((1 << 53) + 1),
            Value::Float(2f64.powi(53) + 2.0),
            Value::Int(i64::MAX - 1),
            Value::Int(i64::MAX),
            Value::Float(2f64.powi(63)),
            Value::Float(f64::INFINITY),
        ];
        let bytes: Vec<Vec<u8>> = numbers
            .iter()
            .map(|number| {
                let mut out = Vec::new();
                indexed(&mut out, number).unwrap();
                out
            })
            .collect();
        for pair in bytes.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
        }
        let same = |a: Value, b: Value| {
            let (mut x, mut y) = (Vec::new(), Vec::new());
            indexed(&mut x, &a).unwrap();
            indexed(&mut y, &b).unwrap();
            x == y
        };
        assert!(same(Value::Int(1), Value::Float(1.0)));
        assert!(same(Value::Float(0.0), Value::Float(-0.0)));
        assert!(same(Value::Int(1 << 60), Value::Float(2f64.powi(60))));
        assert!(!same(Value::Int((1 << 60) + 1), Value::Float(2f64.powi(60))));
        for value in [
            Value::Null,
            Value::Bool(true),
            Value::Int(-3),
            Value::Str("a\0b".into()),
            Value::Str("".into()),
        ] {
            let mut out = Vec::new();
            indexed(&mut out, &value).unwrap();
            let length = out.len();
            out.extend_from_slice(b"rest");
            assert_eq!(indexed_length(&out).unwrap(), length, "{value:?}");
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

//! Rows that a stage holds until its input ends, as `sort`, `join`, the set steps and
//! `snapshot()` do, kept end to end in shared chunks of bytes.
//!
//! Glossary:
//!   chunk    `CHUNK` bytes that rows are written into one after another. A row larger
//!            than a chunk has one of its own
//!   place    where a row starts: its chunk in the top bits and its offset in the rest
//!   area     the part of a row that holds its fields' values, after its table of where
//!            each one starts
//!
//! A row is written as:
//!
//! ```text
//! count u32 | flags u8 | names u32, if named | line length u32 and line, if a line |
//! start of each field in the area, u32 each | area: each field's value, encoded
//! ```
//!
//! A value is a tag byte followed by what it holds; see `Tag`. Text that is part of
//! the row's line, as the fields of a text source are, is held as a span of the line.
//!
//! NOTE: a held row costs no allocation of its own, as a sort or a join holds millions
//! of them. A scalar is encoded by `Scalar::encode()`, and an array or object is decoded
//! into an owned value each time it is read.

use std::borrow::Cow;
use std::sync::Arc;

use crate::decimal::Decimal;
use crate::record::Record;
use crate::scalar::{Labels, Scalar};
use crate::value::Value;

/// The size of a chunk.
const CHUNK: usize = 1 << 20;

/// The bits of a place that hold the offset in its chunk.
const OFFSET_BITS: u32 = 40;

/// The flags of a row.
const NAMED: u8 = 1;
const LINED: u8 = 2;

/// The byte that tells the kind of an encoded value.
#[repr(u8)]
enum Tag {
    Null,
    False,
    True,
    Int,
    Float,
    Text,
    Str,
    Decimal,
    Array,
    Object,
    Scalar,
    /// Untyped text that is a span of the row's line: its start and length in it.
    Lined,
}

/// The first `N` bytes of `input`, which is moved past them.
pub fn take<const N: usize>(input: &mut &[u8]) -> [u8; N] {
    let (bytes, rest) = input.split_at(N);
    *input = rest;
    bytes.try_into().expect("split at N")
}

/// The first `length` bytes of `input`, which is moved past them.
pub fn take_slice<'a>(input: &mut &'a [u8], length: usize) -> &'a [u8] {
    let (bytes, rest) = input.split_at(length);
    *input = rest;
    bytes
}

fn take_u32(input: &mut &[u8]) -> u32 {
    u32::from_le_bytes(take(input))
}

fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

/// Text that `encode()` wrote.
fn text<'a>(input: &mut &'a [u8]) -> &'a str {
    let length = take_u32(input) as usize;
    let bytes = take_slice(input, length);
    // SAFETY: `encode()` writes the bytes of a `str` here, and nothing else writes them.
    unsafe { std::str::from_utf8_unchecked(bytes) }
}

/// Writes `value` to `out`. Untyped text that is a part of `line` is written as a span
/// of it.
///
/// NOTE: Parquet files that `ParquetSink` writes keep values in this encoding, so a
/// change to it needs a new `parquet::MARKS_VERSION`.
pub fn encode(value: &Value<'_>, out: &mut Vec<u8>, labels: &mut Labels, line: Option<&str>) {
    match value {
        Value::Null => out.push(Tag::Null as u8),
        Value::Bool(false) => out.push(Tag::False as u8),
        Value::Bool(true) => out.push(Tag::True as u8),
        Value::Int(value) => {
            out.push(Tag::Int as u8);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Float(value) => {
            out.push(Tag::Float as u8);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Text(text) => match line.and_then(|line| within(line, text)) {
            Some(start) => {
                out.push(Tag::Lined as u8);
                put_u32(out, start);
                put_u32(out, text.len());
            }
            None => {
                out.push(Tag::Text as u8);
                put_u32(out, text.len());
                out.extend_from_slice(text.as_bytes());
            }
        },
        Value::Str(text) => {
            out.push(Tag::Str as u8);
            put_u32(out, text.len());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
            out.push(Tag::Decimal as u8);
            out.extend_from_slice(&small.mantissa().to_le_bytes());
            out.push(small.scale());
        }
        Value::Array(items) => {
            out.push(Tag::Array as u8);
            put_u32(out, items.len());
            for item in items.iter() {
                encode(item, out, labels, None);
            }
        }
        Value::Object(fields) => {
            out.push(Tag::Object as u8);
            put_u32(out, fields.len());
            for (name, value) in fields.iter() {
                put_u32(out, name.len());
                out.extend_from_slice(name.as_bytes());
                encode(value, out, labels, None);
            }
        }
        Value::Scalar(scalar) => {
            out.push(Tag::Scalar as u8);
            scalar.encode(out, labels);
        }
    }
}

/// Where `text` starts in `line`, if it is a part of it.
fn within(line: &str, text: &str) -> Option<usize> {
    let (start, address) = (line.as_ptr() as usize, text.as_ptr() as usize);
    (start <= address && address + text.len() <= start + line.len()).then(|| address - start)
}

/// Reads a value that `encode()` wrote in this process at the start of `input`, and
/// moves `input` past it. `line` is the row's line, which a span is of.
pub fn decode<'a>(input: &mut &'a [u8], labels: &Labels, line: &'a str) -> Value<'a> {
    read::<false>(input, labels, line, 0).expect("bytes that encode() wrote")
}

/// The deepest arrays and objects nest in bytes that `decoded()` reads.
const DEEPEST: usize = 128;

/// The value that `encode()` wrote as `bytes` with `labels`, when the bytes come from
/// outside hawk, as a Parquet file's do: `None` if they are not such a value.
pub fn decoded(bytes: &[u8], labels: &Labels) -> Option<Value<'static>> {
    let mut input = bytes;
    let value = read::<true>(&mut input, labels, "", 0)?;
    input.is_empty().then(|| value.owned())
}

/// Reads a value at the start of `input`, at `depth` arrays and objects down, and moves
/// `input` past it. Bytes that are not a value `encode()` writes give `None`.
///
/// With `CHECKED`, the bytes come from outside hawk. Lengths are checked against what
/// `input` holds, text must be UTF-8, nesting stops at `DEEPEST`, and a span of a line
/// is refused, as no line comes with such bytes. Without it, the bytes are ones that
/// `encode()` wrote in this process, and a length past their end panics.
pub fn read<'a, const CHECKED: bool>(
    input: &mut &'a [u8],
    labels: &Labels,
    line: &'a str,
    depth: usize,
) -> Option<Value<'a>> {
    if CHECKED && depth > DEEPEST {
        return None;
    }
    let [tag] = next::<CHECKED, 1>(input)?;
    Some(match tag {
        tag if tag == Tag::Null as u8 => Value::Null,
        tag if tag == Tag::False as u8 => Value::Bool(false),
        tag if tag == Tag::True as u8 => Value::Bool(true),
        tag if tag == Tag::Int as u8 => Value::Int(i64::from_le_bytes(next::<CHECKED, 8>(input)?)),
        tag if tag == Tag::Float as u8 => Value::Float(f64::from_le_bytes(next::<CHECKED, 8>(input)?)),
        tag if tag == Tag::Text as u8 => Value::Text(Cow::Borrowed(next_text::<CHECKED>(input)?)),
        tag if tag == Tag::Str as u8 => Value::Str(Cow::Borrowed(next_text::<CHECKED>(input)?)),
        tag if tag == Tag::Lined as u8 && !CHECKED => {
            let start = take_u32(input) as usize;
            let length = take_u32(input) as usize;
            Value::Text(Cow::Borrowed(&line[start..start + length]))
        }
        tag if tag == Tag::Decimal as u8 => {
            let mantissa = i64::from_le_bytes(next::<CHECKED, 8>(input)?);
            let [scale] = next::<CHECKED, 1>(input)?;
            let small = crate::decimal::Small::new(mantissa, scale)?;
            Value::Scalar(Scalar::Decimal(Decimal::Small(small)))
        }
        tag if tag == Tag::Array as u8 => {
            let count = u32::from_le_bytes(next::<CHECKED, 4>(input)?);
            let items = (0..count)
                .map(|_| read::<CHECKED>(input, labels, "", depth + 1).map(|value| value.owned()))
                .collect::<Option<_>>()?;
            Value::Array(Cow::Owned(items))
        }
        tag if tag == Tag::Object as u8 => {
            let count = u32::from_le_bytes(next::<CHECKED, 4>(input)?);
            let fields = (0..count)
                .map(|_| {
                    let name = next_text::<CHECKED>(input)?.to_string();
                    Some((name, read::<CHECKED>(input, labels, "", depth + 1)?.owned()))
                })
                .collect::<Option<_>>()?;
            Value::Object(Cow::Owned(fields))
        }
        tag if tag == Tag::Scalar as u8 => Value::Scalar(Scalar::read::<CHECKED>(input, labels)?),
        _ => return None,
    })
}

/// The first `N` bytes of `input`, which is moved past them. With `CHECKED`, `None` if
/// it is shorter, and else it panics.
pub fn next<const CHECKED: bool, const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    match CHECKED {
        true => {
            let (bytes, rest) = input.split_at_checked(N)?;
            *input = rest;
            bytes.try_into().ok()
        }
        false => Some(take(input)),
    }
}

/// The first `length` bytes of `input`, as `next()` takes them.
pub fn next_slice<'a, const CHECKED: bool>(input: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    match CHECKED {
        true => {
            let (bytes, rest) = input.split_at_checked(length)?;
            *input = rest;
            Some(bytes)
        }
        false => Some(take_slice(input, length)),
    }
}

/// Text as `encode()` writes it. With `CHECKED`, `None` if it is not UTF-8.
fn next_text<'a, const CHECKED: bool>(input: &mut &'a [u8]) -> Option<&'a str> {
    match CHECKED {
        true => {
            let length = u32::from_le_bytes(next::<true, 4>(input)?) as usize;
            std::str::from_utf8(next_slice::<true>(input, length)?).ok()
        }
        false => Some(text(input)),
    }
}

/// Rows held end to end in chunks; see the module's documentation.
#[derive(Default)]
pub struct Rows {
    chunks: Vec<Vec<u8>>,
    places: Vec<u64>,
    /// The lists of names that rows which name their own fields have, which a row
    /// names by its place here.
    names: Vec<Arc<[String]>>,
    labels: Labels,
    /// The row being written, before it is copied into a chunk.
    scratch: Vec<u8>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.places.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum()
    }

    /// Adds a copy of `record`.
    pub fn push(&mut self, record: &dyn Record) {
        let mut row = std::mem::take(&mut self.scratch);
        row.clear();
        let count = record.len();
        let line = record.line();
        put_u32(&mut row, count);
        let flags = if record.named() { NAMED } else { 0 } | if line.is_some() { LINED } else { 0 };
        row.push(flags);
        if record.named() {
            let names = self.names_of(record);
            put_u32(&mut row, names);
        }
        if let Some(line) = line {
            put_u32(&mut row, line.len());
            row.extend_from_slice(line.as_bytes());
        }
        let starts = row.len();
        row.resize(starts + 4 * count, 0);
        let area = row.len();
        for position in 0..count {
            let start = (row.len() - area) as u32;
            row[starts + 4 * position..starts + 4 * position + 4].copy_from_slice(&start.to_le_bytes());
            encode(&record.get(position), &mut row, &mut self.labels, line);
        }
        if self
            .chunks
            .last()
            .is_none_or(|chunk| chunk.len() + row.len() > chunk.capacity())
        {
            self.chunks.push(Vec::with_capacity(CHUNK.max(row.len())));
        }
        let number = self.chunks.len() as u64 - 1;
        let chunk = self.chunks.last_mut().expect("pushed above");
        self.places.push((number << OFFSET_BITS) | chunk.len() as u64);
        chunk.extend_from_slice(&row);
        self.scratch = row;
    }

    /// The place in `names` of the names of `record`, which is the last list's when it
    /// has the same names, as most rows do.
    fn names_of(&mut self, record: &dyn Record) -> usize {
        let same = self.names.last().is_some_and(|names| {
            names.len() == record.len()
                && names
                    .iter()
                    .enumerate()
                    .all(|(position, name)| record.name(position) == Some(name))
        });
        if !same {
            let names: Vec<String> = (0..record.len())
                .map(|position| record.name(position).unwrap_or_default().to_string())
                .collect();
            self.names.push(names.into());
        }
        self.names.len() - 1
    }

    /// The row at `index`, in the order rows were added.
    pub fn get(&self, index: usize) -> Held<'_> {
        let place = self.places[index];
        let chunk = &self.chunks[(place >> OFFSET_BITS) as usize];
        let mut input = &chunk[(place & ((1 << OFFSET_BITS) - 1)) as usize..];
        let count = take_u32(&mut input) as usize;
        let [flags] = take(&mut input);
        let names = (flags & NAMED != 0).then(|| take_u32(&mut input) as usize);
        let line = (flags & LINED != 0).then(|| text(&mut input));
        let (starts, area) = input.split_at(4 * count);
        Held {
            rows: self,
            count,
            names,
            line,
            starts,
            area,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Held<'_>> {
        (0..self.len()).map(|index| self.get(index))
    }
}

/// A row of `Rows`, which reads its fields from the bytes they were written to.
pub struct Held<'a> {
    rows: &'a Rows,
    count: usize,
    /// The place of the row's names in `Rows::names`, if it names its own fields.
    names: Option<usize>,
    line: Option<&'a str>,
    starts: &'a [u8],
    area: &'a [u8],
}

impl<'a> Held<'a> {
    /// The value at `position`, as `Record::get()` gives it, for as long as the rows
    /// are held rather than this view of one of them.
    pub fn value(&self, position: usize) -> Value<'a> {
        if position >= self.count {
            return Value::Null;
        }
        let start = u32::from_le_bytes(
            self.starts[4 * position..4 * position + 4]
                .try_into()
                .expect("four bytes"),
        );
        let mut input = &self.area[start as usize..];
        decode(&mut input, &self.rows.labels, self.line.unwrap_or_default())
    }

    /// The names of the fields, if the row names its own.
    pub fn names(&self) -> Option<&'a [String]> {
        self.names.map(|names| &*self.rows.names[names])
    }

    /// A number for the row's list of names, which rows with the same list share.
    pub fn names_number(&self) -> Option<usize> {
        self.names
    }
}

impl Record for Held<'_> {
    fn len(&self) -> usize {
        self.count
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.value(position)
    }

    fn named(&self) -> bool {
        self.names.is_some()
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.names()?.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self.names()?.iter().position(|field| field == name)?;
        Some(self.get(position))
    }

    fn line(&self) -> Option<&str> {
        self.line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value of every kind, with an enum of the labels `low` and `high`.
    fn every_value() -> Vec<Value<'static>> {
        let labels = std::sync::Arc::new(vec!["low".to_string(), "high".to_string()]);
        let scalars = [
            "int128 170141183460469231731687303715884105727",
            "decimal 12.50",
            "decimal 123456789012345678901234567890.123",
            "money 12.345 EUR",
            "uuid 67e55044-10b1-426f-9247-bb680e5fe0c8",
            "ip 10.0.0.0/8",
            "ip ::1",
            "timestamp 2024-03-01T10:20:30.123456789Z",
            "datetime 2024-03-01T10:20:30",
            "date 2024-03-01",
            "time 10:20:30.5",
        ];
        let mut values: Vec<Value<'static>> = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(-7),
            Value::Float(2.5),
            Value::Text("007".into()),
            Value::Str("ann".into()),
            Value::Array(vec![Value::Int(1), Value::Str("x".into()), Value::Null].into()),
            Value::Object(vec![("a".to_string(), Value::Array(vec![Value::Bool(true)].into()))].into()),
            Value::Scalar(Scalar::Enum(labels, 1)),
            Value::Scalar(Scalar::Bytes(vec![0, 255, 7])),
            Value::Scalar(Scalar::Duration(jiff::SignedDuration::new(-90, 5))),
        ];
        for scalar in scalars {
            let (kind, text) = scalar.split_once(' ').unwrap();
            let kind = crate::scalar::Kind::ALL
                .iter()
                .find(|known| known.name() == kind)
                .unwrap();
            let value = match kind {
                crate::scalar::Kind::Money => {
                    crate::scalar::money(&Value::Str("12.345".into()), "EUR", Some(2), Some("half_even")).unwrap()
                }
                kind => crate::scalar::convert(*kind, &Value::Str(text.to_string().into())).unwrap(),
            };
            values.push(value);
        }
        values
    }

    /// Every kind of value reads back as it was written, and so does a row's line and
    /// names.
    #[test]
    fn rows_read_back_as_they_were_written() {
        let values = every_value();
        let mut rows = Rows::default();
        rows.push(&values);
        let named = Value::Object(vec![("x".to_string(), Value::Int(1)), ("y".to_string(), Value::Null)].into());
        rows.push(&named);
        rows.push(&named);
        let held = rows.get(0);
        assert_eq!(held.len(), values.len());
        for (position, value) in values.iter().enumerate() {
            assert_eq!(format!("{:?}", held.get(position)), format!("{value:?}"), "{position}");
        }
        assert!(!held.named());
        let (first, second) = (rows.get(1), rows.get(2));
        assert_eq!(first.names(), Some(&["x".to_string(), "y".to_string()][..]));
        assert_eq!(first.names_number(), second.names_number());
        assert_eq!(second.field("x"), Some(Value::Int(1)));
        assert_eq!(second.field("y"), Some(Value::Null));
    }

    /// Bytes from outside hawk decode to what was encoded, and bytes cut short or
    /// changed give `None` or a value, but never a panic.
    #[test]
    fn checked_decoding_takes_any_bytes() {
        let mut labels = Labels::default();
        for value in every_value() {
            let mut bytes = Vec::new();
            encode(&value, &mut bytes, &mut labels, None);
            let read = decoded(&bytes, &labels).unwrap();
            assert_eq!(format!("{read:?}"), format!("{value:?}"));
            for cut in 0..bytes.len() {
                assert!(decoded(&bytes[..cut], &labels).is_none());
            }
            for place in 0..bytes.len() {
                for change in [1u8, 0x80, 0xff] {
                    let mut changed = bytes.clone();
                    changed[place] ^= change;
                    // Writing the value reads every part of it, as a program would.
                    if let Some(value) = decoded(&changed, &labels) {
                        let _ = value.text();
                    }
                }
            }
        }
        // Lua reads a decimal's scale as a place in a table of 19 powers of ten.
        for (mantissa, scale) in [(1, crate::decimal::SCALE + 1), (crate::decimal::MANTISSA + 1, 2)] {
            let mut bytes = vec![Tag::Decimal as u8];
            bytes.extend_from_slice(&mantissa.to_le_bytes());
            bytes.push(scale);
            assert!(decoded(&bytes, &labels).is_none(), "{mantissa} {scale}");
            let mut bytes = vec![Tag::Scalar as u8, 1];
            bytes.extend_from_slice(&mantissa.to_le_bytes());
            bytes.push(scale);
            assert!(decoded(&bytes, &labels).is_none(), "scalar {mantissa} {scale}");
        }
        let mut bytes = vec![Tag::Scalar as u8, 2];
        bytes.extend_from_slice(&(crate::decimal::BIG_SCALE + 1).to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.push(1);
        assert!(decoded(&bytes, &labels).is_none());
        // No list of labels has the number 0 here.
        let mut bytes = Vec::new();
        let labels_of_enum = std::sync::Arc::new(vec!["a".to_string()]);
        encode(
            &Value::Scalar(Scalar::Enum(labels_of_enum, 0)),
            &mut bytes,
            &mut Labels::default(),
            None,
        );
        assert!(decoded(&bytes, &Labels::default()).is_none());
    }

    /// A row larger than a chunk gets a chunk of its own, and the rows around it still
    /// read back.
    #[test]
    fn a_row_larger_than_a_chunk_has_its_own() {
        let mut rows = Rows::default();
        let large = "x".repeat(CHUNK + 10);
        for text in ["a", large.as_str(), "b"] {
            rows.push(&vec![Value::Str(text.to_string().into())]);
        }
        let texts: Vec<String> = rows.iter().map(|row| row.get(0).text().into_owned()).collect();
        assert_eq!(texts, ["a".to_string(), large, "b".to_string()]);
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// A scalar, built from its parts so that any of them can come up.
        fn scalar() -> impl Strategy<Value = Scalar> {
            prop_oneof![
                any::<i128>().prop_map(Scalar::Int128),
                (any::<i128>(), -30i64..30)
                    .prop_map(|(mantissa, scale)| Scalar::Decimal(Decimal::fit(mantissa, scale))),
                any::<u128>().prop_map(Scalar::Uuid),
                prop::collection::vec(any::<u8>(), 0..20).prop_map(Scalar::Bytes),
                (any::<i64>(), -999_999_999i32..1_000_000_000)
                    .prop_map(|(seconds, nanos)| Scalar::Duration(jiff::SignedDuration::new(seconds / 4, nanos))),
                (-9999i16..=9999, 1i8..=12, 1i8..=28)
                    .prop_map(|(year, month, day)| Scalar::Date(jiff::civil::date(year, month, day))),
            ]
        }

        /// A value of any kind `encode()` writes, nested a few levels down.
        fn value() -> impl Strategy<Value = Value<'static>> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(Value::Int),
                any::<f64>().prop_map(Value::Float),
                ".{0,12}".prop_map(|text| Value::Str(text.into())),
                ".{0,12}".prop_map(|text| Value::Text(text.into())),
                scalar().prop_map(Value::Scalar),
            ];
            leaf.prop_recursive(4, 32, 6, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..6).prop_map(|items| Value::Array(items.into())),
                    prop::collection::vec((".{0,6}", inner), 0..6).prop_map(|fields| Value::Object(fields.into())),
                ]
            })
        }

        proptest! {
            /// A value reads back as it was written, by either decoder.
            #[test]
            fn a_value_reads_back_as_it_was_written(value in value()) {
                let (mut labels, mut bytes) = (Labels::default(), Vec::new());
                encode(&value, &mut bytes, &mut labels, None);
                let mut input = bytes.as_slice();
                prop_assert_eq!(format!("{:?}", decode(&mut input, &labels, "")), format!("{value:?}"));
                prop_assert!(input.is_empty());
                let checked = decoded(&bytes, &labels);
                prop_assert_eq!(format!("{checked:?}"), format!("{:?}", Some(&value)));
            }

            /// Any bytes give a value or `None`, and never a panic, and a value they give
            /// is written and read back as itself.
            #[test]
            fn any_bytes_decode_to_a_value_or_none(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
                let labels = Labels::default();
                if let Some(value) = decoded(&bytes, &labels) {
                    let _ = value.text();
                    let (mut labels, mut again) = (Labels::default(), Vec::new());
                    encode(&value, &mut again, &mut labels, None);
                    let read = decoded(&again, &labels);
                    prop_assert_eq!(format!("{read:?}"), format!("{:?}", Some(&value)));
                }
            }
        }
    }
}
